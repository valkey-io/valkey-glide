//! Dedicated timeout watchdog thread that fires timeouts independently of the
//! Tokio runtime and provides structured diagnostics about timeout causes.
//!
//! Design: The hot path (`register()`) sends deadlines through a lock-free MPSC
//! channel. The watchdog thread owns the deadline queue exclusively — no shared
//! Mutex on the command path.
//!
//! The watchdog is a pure timer — it just signals "timeout fired" with `()`.
//! All diagnostic event construction moves to the consumer side (`client/mod.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

// ─── Public Types ────────────────────────────────────────────────────────────

/// Instance-local snapshot capabilities. Only the worker owns the writer;
/// handles may clone readers without gaining publication authority.
mod pending_snapshot {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// One count: the registrations made, less the ones the worker no longer
    /// counts. A handle adds each registration as it makes it and only the
    /// worker takes them away, so a single load is always a count the
    /// instance really had, whether or not the worker has taken them from the
    /// channel yet.
    #[derive(Clone)]
    pub(super) struct Reader(Arc<AtomicUsize>);

    pub(super) struct Writer {
        count: Arc<AtomicUsize>,
        retired: usize,
    }

    pub(super) fn new() -> (Reader, Writer) {
        let count = Arc::new(AtomicUsize::new(0));
        (Reader(Arc::clone(&count)), Writer { count, retired: 0 })
    }

    impl Reader {
        pub(super) fn load(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }

        pub(super) fn note_registered(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Writer {
        /// `retired` is how many registrations the worker has stopped counting.
        /// Each was added before `register` sent it, and the worker received it
        /// after that, so this never takes the count below zero.
        pub(super) fn publish(&mut self, retired: usize) {
            if retired != self.retired {
                self.count
                    .fetch_sub(retired - self.retired, Ordering::Relaxed);
                self.retired = retired;
            }
        }
    }
}

/// Returns the elected watchdog's latest pending-entry snapshot, or zero
/// before initialization. Reading diagnostics does not start a worker.
pub fn pending_count() -> usize {
    let slot = GLOBAL_SLOT.load(Ordering::Acquire);
    if slot.is_null() {
        return 0;
    }
    // Safety: published slots and elected watchdogs are never freed.
    let watchdog = unsafe { &*slot }.load(Ordering::Acquire);
    if watchdog.is_null() {
        0
    } else {
        unsafe { &*watchdog }.pending.load()
    }
}

/// Resolve a command name from raw bytes to a &'static str without allocation.
/// Exhaustive coverage of all commands in the RequestType enum.
/// Falls back to "UNKNOWN" for unrecognized commands.
pub fn cmd_name_from_bytes(bytes: &[u8]) -> &'static str {
    match bytes.len() {
        3 => match_upper(
            bytes,
            &[
                (b"ACL", "ACL"),
                (b"DEL", "DEL"),
                (b"GET", "GET"),
                (b"LCS", "LCS"),
                (b"SET", "SET"),
                (b"TTL", "TTL"),
            ],
        ),
        4 => match_upper(
            bytes,
            &[
                (b"AUTH", "AUTH"),
                (b"COPY", "COPY"),
                (b"DECR", "DECR"),
                (b"DUMP", "DUMP"),
                (b"ECHO", "ECHO"),
                (b"EVAL", "EVAL"),
                (b"EXEC", "EXEC"),
                (b"HDEL", "HDEL"),
                (b"HGET", "HGET"),
                (b"HLEN", "HLEN"),
                (b"HSET", "HSET"),
                (b"HTTL", "HTTL"),
                (b"INCR", "INCR"),
                (b"INFO", "INFO"),
                (b"KEYS", "KEYS"),
                (b"LLEN", "LLEN"),
                (b"LPOP", "LPOP"),
                (b"LPOS", "LPOS"),
                (b"LREM", "LREM"),
                (b"LSET", "LSET"),
                (b"MGET", "MGET"),
                (b"MOVE", "MOVE"),
                (b"MSET", "MSET"),
                (b"PING", "PING"),
                (b"PTTL", "PTTL"),
                (b"QUIT", "QUIT"),
                (b"ROLE", "ROLE"),
                (b"RPOP", "RPOP"),
                (b"SADD", "SADD"),
                (b"SAVE", "SAVE"),
                (b"SCAN", "SCAN"),
                (b"SORT", "SORT"),
                (b"SPOP", "SPOP"),
                (b"SREM", "SREM"),
                (b"SYNC", "SYNC"),
                (b"TIME", "TIME"),
                (b"TYPE", "TYPE"),
                (b"WAIT", "WAIT"),
                (b"XACK", "XACK"),
                (b"XADD", "XADD"),
                (b"XDEL", "XDEL"),
                (b"XLEN", "XLEN"),
                (b"ZADD", "ZADD"),
                (b"ZREM", "ZREM"),
            ],
        ),
        5 => match_upper(
            bytes,
            &[
                (b"BITOP", "BITOP"),
                (b"BLPOP", "BLPOP"),
                (b"BRPOP", "BRPOP"),
                (b"DELEX", "DELEX"),
                (b"FCALL", "FCALL"),
                (b"GETEX", "GETEX"),
                (b"HELLO", "HELLO"),
                (b"HKEYS", "HKEYS"),
                (b"HMGET", "HMGET"),
                (b"HMSET", "HMSET"),
                (b"HPTTL", "HPTTL"),
                (b"HSCAN", "HSCAN"),
                (b"HVALS", "HVALS"),
                (b"LMOVE", "LMOVE"),
                (b"LMPOP", "LMPOP"),
                (b"LPUSH", "LPUSH"),
                (b"LTRIM", "LTRIM"),
                (b"MULTI", "MULTI"),
                (b"PFADD", "PFADD"),
                (b"PSYNC", "PSYNC"),
                (b"RESET", "RESET"),
                (b"RPUSH", "RPUSH"),
                (b"SCARD", "SCARD"),
                (b"SDIFF", "SDIFF"),
                (b"SETNX", "SETNX"),
                (b"SMOVE", "SMOVE"),
                (b"SSCAN", "SSCAN"),
                (b"TOUCH", "TOUCH"),
                (b"WATCH", "WATCH"),
                (b"XINFO", "XINFO"),
                (b"XREAD", "XREAD"),
                (b"XTRIM", "XTRIM"),
                (b"ZCARD", "ZCARD"),
                (b"ZDIFF", "ZDIFF"),
                (b"ZMPOP", "ZMPOP"),
                (b"ZRANK", "ZRANK"),
                (b"ZSCAN", "ZSCAN"),
            ],
        ),
        6 => match_upper(
            bytes,
            &[
                (b"APPEND", "APPEND"),
                (b"ASKING", "ASKING"),
                (b"BGSAVE", "BGSAVE"),
                (b"BITPOS", "BITPOS"),
                (b"BLMOVE", "BLMOVE"),
                (b"BLMPOP", "BLMPOP"),
                (b"BZMPOP", "BZMPOP"),
                (b"CLIENT", "CLIENT"),
                (b"CONFIG", "CONFIG"),
                (b"DBSIZE", "DBSIZE"),
                (b"DECRBY", "DECRBY"),
                (b"EXISTS", "EXISTS"),
                (b"EXPIRE", "EXPIRE"),
                (b"GEOADD", "GEOADD"),
                (b"GEOPOS", "GEOPOS"),
                (b"GETBIT", "GETBIT"),
                (b"GETDEL", "GETDEL"),
                (b"GETSET", "GETSET"),
                (b"HGETEX", "HGETEX"),
                (b"HSETEX", "HSETEX"),
                (b"HSETNX", "HSETNX"),
                (b"INCRBY", "INCRBY"),
                (b"LINDEX", "LINDEX"),
                (b"LOLWUT", "LOLWUT"),
                (b"LPUSHX", "LPUSHX"),
                (b"LRANGE", "LRANGE"),
                (b"MEMORY", "MEMORY"),
                (b"MODULE", "MODULE"),
                (b"MSETNX", "MSETNX"),
                (b"OBJECT", "OBJECT"),
                (b"PSETEX", "PSETEX"),
                (b"PUBSUB", "PUBSUB"),
                (b"RENAME", "RENAME"),
                (b"RPUSHX", "RPUSHX"),
                (b"SCRIPT", "SCRIPT"),
                (b"SELECT", "SELECT"),
                (b"SETBIT", "SETBIT"),
                (b"SINTER", "SINTER"),
                (b"STRLEN", "STRLEN"),
                (b"SUBSTR", "SUBSTR"),
                (b"SUNION", "SUNION"),
                (b"SWAPDB", "SWAPDB"),
                (b"UNLINK", "UNLINK"),
                (b"XCLAIM", "XCLAIM"),
                (b"XGROUP", "XGROUP"),
                (b"XRANGE", "XRANGE"),
                (b"ZCOUNT", "ZCOUNT"),
                (b"ZINTER", "ZINTER"),
                (b"ZRANGE", "ZRANGE"),
                (b"ZSCORE", "ZSCORE"),
                (b"ZUNION", "ZUNION"),
            ],
        ),
        7 => match_upper(
            bytes,
            &[
                (b"CLUSTER", "CLUSTER"),
                (b"COMMAND", "COMMAND"),
                (b"DELIFEQ", "DELIFEQ"),
                (b"DISCARD", "DISCARD"),
                (b"EVALSHA", "EVALSHA"),
                (b"FLUSHDB", "FLUSHDB"),
                (b"GEODIST", "GEODIST"),
                (b"GEOHASH", "GEOHASH"),
                (b"HEXISTS", "HEXISTS"),
                (b"HEXPIRE", "HEXPIRE"),
                (b"HGETALL", "HGETALL"),
                (b"HGETDEL", "HGETDEL"),
                (b"HINCRBY", "HINCRBY"),
                (b"HSTRLEN", "HSTRLEN"),
                (b"LATENCY", "LATENCY"),
                (b"LINSERT", "LINSERT"),
                (b"MIGRATE", "MIGRATE"),
                (b"MONITOR", "MONITOR"),
                (b"PERSIST", "PERSIST"),
                (b"PEXPIRE", "PEXPIRE"),
                (b"PFCOUNT", "PFCOUNT"),
                (b"PFMERGE", "PFMERGE"),
                (b"PUBLISH", "PUBLISH"),
                (b"RESTORE", "RESTORE"),
                (b"SLAVEOF", "SLAVEOF"),
                (b"SLOWLOG", "SLOWLOG"),
                (b"UNWATCH", "UNWATCH"),
                (b"WAITAOF", "WAITAOF"),
                (b"ZINCRBY", "ZINCRBY"),
                (b"ZMSCORE", "ZMSCORE"),
                (b"ZPOPMAX", "ZPOPMAX"),
                (b"ZPOPMIN", "ZPOPMIN"),
            ],
        ),
        8 => match_upper(
            bytes,
            &[
                (b"BITCOUNT", "BITCOUNT"),
                (b"BITFIELD", "BITFIELD"),
                (b"BZPOPMAX", "BZPOPMAX"),
                (b"BZPOPMIN", "BZPOPMIN"),
                (b"EXPIREAT", "EXPIREAT"),
                (b"FAILOVER", "FAILOVER"),
                (b"FLUSHALL", "FLUSHALL"),
                (b"FUNCTION", "FUNCTION"),
                (b"GETRANGE", "GETRANGE"),
                (b"HPERSIST", "HPERSIST"),
                (b"HPEXPIRE", "HPEXPIRE"),
                (b"LASTSAVE", "LASTSAVE"),
                (b"READONLY", "READONLY"),
                (b"RENAMENX", "RENAMENX"),
                (b"REPLCONF", "REPLCONF"),
                (b"SETRANGE", "SETRANGE"),
                (b"SHUTDOWN", "SHUTDOWN"),
                (b"SMEMBERS", "SMEMBERS"),
                (b"SPUBLISH", "SPUBLISH"),
                (b"XPENDING", "XPENDING"),
                (b"ZREVRANK", "ZREVRANK"),
            ],
        ),
        9 => match_upper(
            bytes,
            &[
                (b"FT.CURSOR", "FT.CURSOR"),
                (b"FT.HYBRID", "FT.HYBRID"),
                (b"GEOSEARCH", "GEOSEARCH"),
                (b"HEXPIREAT", "HEXPIREAT"),
                (b"PEXPIREAT", "PEXPIREAT"),
                (b"RANDOMKEY", "RANDOMKEY"),
                (b"READWRITE", "READWRITE"),
                (b"REPLICAOF", "REPLICAOF"),
                (b"SISMEMBER", "SISMEMBER"),
                (b"SUBSCRIBE", "SUBSCRIBE"),
                (b"XREVRANGE", "XREVRANGE"),
                (b"ZLEXCOUNT", "ZLEXCOUNT"),
                (b"ZREVRANGE", "ZREVRANGE"),
            ],
        ),
        10 => match_upper(
            bytes,
            &[
                (b"EXPIRETIME", "EXPIRETIME"),
                (b"HPEXPIREAT", "HPEXPIREAT"),
                (b"HRANDFIELD", "HRANDFIELD"),
                (b"PSUBSCRIBE", "PSUBSCRIBE"),
                (b"SDIFFSTORE", "SDIFFSTORE"),
                (b"SINTERCARD", "SINTERCARD"),
                (b"SMISMEMBER", "SMISMEMBER"),
                (b"SSUBSCRIBE", "SSUBSCRIBE"),
                (b"XAUTOCLAIM", "XAUTOCLAIM"),
                (b"XREADGROUP", "XREADGROUP"),
                (b"ZDIFFSTORE", "ZDIFFSTORE"),
                (b"ZINTERCARD", "ZINTERCARD"),
            ],
        ),
        11 => match_upper(
            bytes,
            &[
                (b"HEXPIRETIME", "HEXPIRETIME"),
                (b"INCRBYFLOAT", "INCRBYFLOAT"),
                (b"PEXPIRETIME", "PEXPIRETIME"),
                (b"SINTERSTORE", "SINTERSTORE"),
                (b"SRANDMEMBER", "SRANDMEMBER"),
                (b"SUNIONSTORE", "SUNIONSTORE"),
                (b"UNSUBSCRIBE", "UNSUBSCRIBE"),
                (b"ZINTERSTORE", "ZINTERSTORE"),
                (b"ZRANDMEMBER", "ZRANDMEMBER"),
                (b"ZRANGEBYLEX", "ZRANGEBYLEX"),
                (b"ZRANGESTORE", "ZRANGESTORE"),
                (b"ZUNIONSTORE", "ZUNIONSTORE"),
            ],
        ),
        12 => match_upper(
            bytes,
            &[
                (b"BGREWRITEAOF", "BGREWRITEAOF"),
                (b"HINCRBYFLOAT", "HINCRBYFLOAT"),
                (b"HPEXPIRETIME", "HPEXPIRETIME"),
                (b"PUNSUBSCRIBE", "PUNSUBSCRIBE"),
                (b"SUNSUBSCRIBE", "SUNSUBSCRIBE"),
            ],
        ),
        13 => match_upper(bytes, &[(b"ZRANGEBYSCORE", "ZRANGEBYSCORE")]),
        14 => match_upper(
            bytes,
            &[
                (b"GEOSEARCHSTORE", "GEOSEARCHSTORE"),
                (b"ZREMRANGEBYLEX", "ZREMRANGEBYLEX"),
                (b"ZREVRANGEBYLEX", "ZREVRANGEBYLEX"),
            ],
        ),
        15 => match_upper(bytes, &[(b"ZREMRANGEBYRANK", "ZREMRANGEBYRANK")]),
        16 => match_upper(
            bytes,
            &[
                (b"ZREMRANGEBYSCORE", "ZREMRANGEBYSCORE"),
                (b"ZREVRANGEBYSCORE", "ZREVRANGEBYSCORE"),
            ],
        ),
        _ => None,
    }
    .unwrap_or("UNKNOWN")
}
fn match_upper(input: &[u8], table: &[(&[u8], &'static str)]) -> Option<&'static str> {
    debug_assert!(
        table.windows(2).all(|w| w[0].0 <= w[1].0),
        "cmd_name_from_bytes table must be sorted alphabetically"
    );
    // Tables are sorted alphabetically (uppercase), so use binary search.
    table
        .binary_search_by(|(pattern, _)| {
            pattern
                .iter()
                .zip(input.iter())
                .map(|(&p, &i)| p.cmp(&i.to_ascii_uppercase()))
                .find(|&ord| ord != std::cmp::Ordering::Equal)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .ok()
        .map(|idx| table[idx].1)
}

/// The phase a command was in when the timeout fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandPhase {
    /// Command was not sent to the server: queued in the client, or, after a
    /// failed attempt (`retry_count > 0`), waiting for its retry.
    Queued,
    /// Command was sent to the server, awaiting response.
    Sent,
}

/// Classified root cause of the timeout.
#[derive(Debug, Clone, PartialEq)]
pub enum TimeoutCause {
    /// Command was sent but the server didn't respond in time.
    ServerUnresponsive { node: String },
    /// Command never left the client — Tokio or connection pool bottleneck.
    ClientBackpressure {
        queue_depth: usize,
        scheduling_delay: Duration,
    },
    /// Broad timeout storm across multiple nodes — likely local resource exhaustion.
    SystemOverload { pending_total: usize },
}

/// Structured timeout event returned to the caller when a deadline fires.
#[derive(Debug, Clone)]
pub struct TimeoutEvent {
    /// Classified cause of the timeout. A command still `Queued` after a failed
    /// attempt (`retry_count > 0`) holds `ClientBackpressure` here, but the log
    /// line and the circuit breaker's error counts report it as `WaitingToRetry`.
    pub cause: TimeoutCause,
    /// The command that timed out (e.g. "GET", "SET").
    pub command: &'static str,
    /// Target node address.
    pub node: String,
    /// What phase the command was in when the timeout fired.
    pub phase: CommandPhase,
    /// The timeout duration that was configured.
    pub configured_timeout: Duration,
    /// Actual wall-clock time elapsed since the command was submitted.
    pub actual_elapsed: Duration,
    /// Total commands pending across all nodes at fire time.
    pub pending_commands: usize,
    /// Recent p99 latency for the target node (if available).
    pub recent_p99_latency: Option<Duration>,
    /// Process RSS in bytes at fire time (Linux/macOS).
    pub rss_bytes: Option<u64>,
    /// Suggested timeout based on recent latency observations.
    pub suggested_timeout: Option<Duration>,
    /// Number of inflight requests when the command was submitted.
    pub inflight_at_register: Option<usize>,
    /// Number of inflight requests when the timeout fired.
    pub inflight_at_timeout: Option<usize>,
    /// Number of failed attempts before this timeout.
    pub retry_count: u8,
}

/// Returns the process RSS in bytes. Cached for 1 second to avoid redundant
/// syscalls during timeout storms (many timeouts fire within milliseconds).
/// - Linux: reads /proc/self/statm (single read, no alloc beyond stack buffer)
/// - macOS: mach_task_basic_info syscall (~200ns, no fork)
/// - Other: None
pub fn get_rss() -> Option<u64> {
    use std::sync::atomic::{AtomicU64, Ordering as AOrdering};

    static CACHED_RSS: AtomicU64 = AtomicU64::new(0);
    static CACHED_AT: std::sync::OnceLock<std::sync::Mutex<Instant>> = std::sync::OnceLock::new();

    let mutex =
        CACHED_AT.get_or_init(|| std::sync::Mutex::new(Instant::now() - Duration::from_secs(10)));
    // Fast path: check if cache is fresh
    if let Ok(last) = mutex.try_lock()
        && last.elapsed() < Duration::from_secs(1)
    {
        let val = CACHED_RSS.load(AOrdering::Relaxed);
        return if val == 0 { None } else { Some(val) };
    }

    let rss = get_rss_inner();
    CACHED_RSS.store(rss.unwrap_or(0), AOrdering::Relaxed);
    if let Ok(mut last) = mutex.try_lock() {
        *last = Instant::now();
    }
    rss
}

fn get_rss_inner() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        Some(resident_pages * page_size)
    }
    #[cfg(target_os = "macos")]
    {
        use std::mem::MaybeUninit;
        #[allow(deprecated)]
        let task = unsafe { libc::mach_task_self_ };
        let mut info = MaybeUninit::<libc::mach_task_basic_info_data_t>::uninit();
        let mut count = (std::mem::size_of::<libc::mach_task_basic_info_data_t>()
            / std::mem::size_of::<libc::natural_t>())
            as libc::mach_msg_type_number_t;
        #[allow(deprecated)]
        let kr = unsafe {
            libc::task_info(
                task,
                libc::MACH_TASK_BASIC_INFO,
                info.as_mut_ptr() as libc::task_info_t,
                &mut count,
            )
        };
        if kr == libc::KERN_SUCCESS {
            Some(unsafe { info.assume_init() }.resident_size)
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

impl TimeoutEvent {
    /// The command failed an attempt and had not been sent again: it timed out
    /// waiting to retry (the wait before the retry, or the retry's routing), not
    /// queued behind client backpressure.
    fn is_waiting_to_retry(&self) -> bool {
        self.phase == CommandPhase::Queued && self.retry_count > 0
    }

    /// The diagnosis as the circuit breaker counts it.
    pub(crate) fn kind(&self) -> &'static str {
        if self.is_waiting_to_retry() {
            return "TimeoutWaitingToRetry";
        }
        match self.cause {
            TimeoutCause::ServerUnresponsive { .. } => "TimeoutServerUnresponsive",
            TimeoutCause::ClientBackpressure { .. } => "TimeoutClientBackpressure",
            TimeoutCause::SystemOverload { .. } => "TimeoutSystemOverload",
        }
    }
}

impl std::fmt::Display for TimeoutEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Timeout: cmd={} node={} cause=", self.command, self.node)?;
        if self.is_waiting_to_retry() {
            f.write_str("WaitingToRetry")?;
        } else {
            write!(f, "{:?}", self.cause)?;
        }
        write!(
            f,
            " phase={:?} elapsed={:?} configured={:?}",
            self.phase, self.actual_elapsed, self.configured_timeout,
        )?;
        write!(f, " pending={}", self.pending_commands)?;
        if let (Some(at_reg), Some(at_fire)) = (self.inflight_at_register, self.inflight_at_timeout)
        {
            let trend = if at_fire > at_reg + 10 {
                "BUILDING (backpressure increasing during timeout window)"
            } else if at_reg > at_fire + 10 {
                "DRAINING (backpressure decreasing, system recovering)"
            } else {
                "STABLE (system was already saturated at submission)"
            };
            write!(f, " inflight={}→{} {}", at_reg, at_fire, trend)?;
        }
        if let Some(p99) = self.recent_p99_latency {
            write!(f, " p99={:?}", p99)?;
        }
        if let Some(suggested) = self.suggested_timeout {
            write!(f, " suggested_timeout={:?}", suggested)?;
        }
        if self.retry_count > 0 {
            write!(f, " retries={}", self.retry_count)?;
        }
        if let Some(rss) = self.rss_bytes {
            write!(f, " rss={}MB", rss / (1024 * 1024))?;
        }
        Ok(())
    }
}

// ─── Latency Tracker ─────────────────────────────────────────────────────────

/// Per-node latency ring buffer. Lock-free writes via atomic index.
/// Shared between the command completion path and the watchdog fire path.
#[derive(Debug)]
pub struct LatencyTracker {
    /// Ring buffer of latency samples in microseconds.
    samples: Box<[AtomicU64]>,
    /// Write index (wraps around).
    write_idx: AtomicUsize,
    /// Number of samples written (saturates at capacity).
    count: AtomicUsize,
    /// Bitmask for wrapping (capacity - 1). Capacity must be a power of 2.
    mask: usize,
    capacity: usize,
}

/// Sentinel value indicating an unwritten slot.
const LATENCY_UNWRITTEN: u64 = u64::MAX;

impl LatencyTracker {
    pub fn new(capacity: usize) -> Self {
        assert!(
            capacity.is_power_of_two(),
            "LatencyTracker capacity must be a power of 2, got {capacity}"
        );
        let samples: Vec<AtomicU64> = (0..capacity)
            .map(|_| AtomicU64::new(LATENCY_UNWRITTEN))
            .collect();
        Self {
            samples: samples.into_boxed_slice(),
            write_idx: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
            mask: capacity - 1,
            capacity,
        }
    }

    /// Record a completed command latency. Called on the success path.
    pub fn record(&self, latency: Duration) {
        let micros = latency.as_micros() as u64;
        let idx = self.write_idx.fetch_add(1, Ordering::Relaxed) & self.mask;
        self.samples[idx].store(micros, Ordering::Release);
        // Only update count while the ring is filling. Once full, count == capacity
        // and never changes again — skip the atomic RMW entirely.
        if self.count.load(Ordering::Relaxed) < self.capacity {
            //TODO: (#7175) `fetch_update` is deprecated for `try_update` since Rust 1.99, but `try_update`
            // needs 1.95 and the MSRV is 1.94.1.
            #[allow(deprecated)]
            let _ = self
                .count
                .fetch_update(Ordering::Release, Ordering::Relaxed, |c| {
                    if c < self.capacity { Some(c + 1) } else { None }
                });
        }
    }

    /// Compute p99 from the ring buffer. Called only at fire time (rare).
    pub fn p99(&self) -> Option<Duration> {
        let n = self.count.load(Ordering::Acquire).min(self.capacity);
        if n < 10 {
            return None; // Not enough data
        }
        let mut buf: Vec<u64> = (0..n)
            .map(|i| self.samples[i].load(Ordering::Acquire))
            .filter(|&v| v != LATENCY_UNWRITTEN)
            .collect();
        if buf.len() < 10 {
            return None;
        }
        buf.sort_unstable();
        let idx = (buf.len() as f64 * 0.99) as usize;
        Some(Duration::from_micros(buf[idx.min(buf.len() - 1)]))
    }
}

// ─── Deadline Entry ──────────────────────────────────────────────────────────

/// Internal entry sent from callers to the watchdog thread.
/// Minimal struct: the watchdog is a pure timer.
struct DeadlineEntry {
    deadline: Instant,
    sender: oneshot::Sender<()>,
}

// ─── Timeout Watchdog ────────────────────────────────────────────────────────

/// Handle to the watchdog thread. Register deadlines and receive a signal
/// when the timeout fires.
#[derive(Clone)]
pub struct TimeoutWatchdog {
    tx: mpsc::Sender<DeadlineEntry>,
    pending: pending_snapshot::Reader,
    wake: std::sync::Arc<WakeState>,
    // Last, so the channel's sender is gone when the last handle wakes the
    // thread to see the disconnect.
    _unparker: std::sync::Arc<Unparker>,
}

/// Wakes the watchdog thread when the last handle drops, so it sees the
/// channel disconnect and exits.
struct Unparker(std::sync::Arc<WakeState>);

impl Drop for Unparker {
    fn drop(&mut self) {
        if let Some(thread) = self.0.thread.get() {
            thread.unpark();
        }
    }
}

/// When the watchdog thread will next look at the channel, so `register` wakes
/// it only for a deadline earlier than that.
struct WakeState {
    /// Nanoseconds after `base` at which the thread wakes by itself; `AWAKE`
    /// while it is running, `u64::MAX` while it sleeps with no deadline.
    next_wake: AtomicU64,
    thread: std::sync::OnceLock<std::thread::Thread>,
    /// Set when the watchdog is made. Per instance, not process-wide, so a
    /// forked child's new watchdog never depends on state copied mid-update.
    base: Instant,
    /// How many times `register` has woken the thread.
    #[cfg(test)]
    unparks: AtomicUsize,
    /// Runs once on the thread after it finds the channel empty, before it
    /// publishes when it will next wake.
    #[cfg(test)]
    before_sleep: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl WakeState {
    fn nanos(&self, t: Instant) -> u64 {
        // At least 1, so a deadline never reads as `AWAKE`.
        (t.saturating_duration_since(self.base).as_nanos() as u64).max(1)
    }
}

const AWAKE: u64 = 0;

/// How often the watchdog thread drops the entries of completed commands. It
/// also wakes at least this often, so the channel holds at most about this
/// long of registrations.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(1);

/// Points to the slot that holds the global watchdog pointer. Read it
/// through [`global_slot`]. Both are atomic pointers, so reads take no lock
/// and a forked child can replace the watchdog.
static GLOBAL_SLOT: AtomicPtr<AtomicPtr<TimeoutWatchdog>> = AtomicPtr::new(ptr::null_mut());

/// The slot that holds the global watchdog pointer.
///
/// On Linux the slot has a page of its own, marked `MADV_WIPEONFORK`, so the
/// kernel zeroes it in every forked child. The `pthread_atfork` handler is not
/// enough there. glibc 2.36 and later drop their atfork lock while prepare
/// handlers run, and a child skips any handler registered after its fork
/// began. A first `global()` that runs during that window registers the
/// handler too late for that child, yet still publishes the watchdog.
/// Elsewhere, and wherever `mmap` or `madvise` fails (kernels older than
/// 4.14, a sandbox that denies it), the slot is plain memory and only the
/// handler clears it.
#[inline]
fn global_slot() -> &'static AtomicPtr<TimeoutWatchdog> {
    let slot = GLOBAL_SLOT.load(Ordering::Acquire);
    if !slot.is_null() {
        // Safety: a published slot is never freed.
        return unsafe { &*slot };
    }
    init_global_slot()
}

#[cold]
fn init_global_slot() -> &'static AtomicPtr<TimeoutWatchdog> {
    let slot = new_global_slot();
    match GLOBAL_SLOT.compare_exchange(ptr::null_mut(), slot, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => unsafe { &*slot },
        // Another thread published first. Ours is leaked, at most once per
        // thread that races the first call.
        Err(existing) => unsafe { &*existing },
    }
}

fn new_global_slot() -> *mut AtomicPtr<TimeoutWatchdog> {
    #[cfg(target_os = "linux")]
    unsafe {
        let len = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let page = libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        if page != libc::MAP_FAILED {
            // If madvise fails the page is plain memory, and the atfork
            // handler still clears it. A new anonymous page is
            // all zeros, so the slot starts null.
            libc::madvise(page, len, libc::MADV_WIPEONFORK);
            return page.cast();
        }
    }
    Box::into_raw(Box::new(AtomicPtr::new(ptr::null_mut())))
}

/// Unset the global watchdog so the next `global()` call starts a fresh one.
///
/// The old instance is leaked, never dropped. In a forked child the parent's
/// watchdog thread does not exist, and the instance's channel and lock state
/// were copied mid-use, so dropping it could deadlock or misbehave. Leaking
/// one inherited instance per fork is the safe choice.
///
/// Only atomic loads and stores, so it is safe to run in a `pthread_atfork`
/// child handler.
#[cfg(unix)]
fn reinit_global() {
    let slot = GLOBAL_SLOT.load(Ordering::Acquire);
    if !slot.is_null() {
        unsafe { &*slot }.store(ptr::null_mut(), Ordering::Release);
    }
}

/// Make sure forked children reinitialize the global watchdog.
///
/// fork() copies only the calling thread, so a child would otherwise inherit a
/// global whose watchdog thread does not exist: its deadlines would never fire,
/// and on macOS sending to it crashes the child with SIGTRAP.
///
/// Every caller runs this before it can publish a global, so a published global
/// always has the handler registered. A fork that had already begun can still
/// skip it, which [`global_slot`] covers on Linux. It never blocks: a child
/// forked while another thread was registering just registers again. Registering more than
/// once is harmless because reinit is idempotent. Panics if registration
/// fails, so no global is published without the handler.
#[cfg(unix)]
fn ensure_reinit_in_forked_child() {
    extern "C" fn reinit_global_in_child() {
        reinit_global();
    }
    static REGISTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !REGISTERED.load(Ordering::Acquire) {
        let rc = unsafe { libc::pthread_atfork(None, None, Some(reinit_global_in_child)) };
        assert_eq!(
            rc, 0,
            "Failed to register the timeout watchdog fork handler"
        );
        REGISTERED.store(true, Ordering::Release);
    }
}

impl TimeoutWatchdog {
    /// Get or initialize the global shared watchdog instance.
    pub fn global() -> &'static Self {
        let ptr = global_slot().load(Ordering::Acquire);
        if !ptr.is_null() {
            // Safety: once installed as non-null, the pointer is never freed
            // until process exit (reinit_global intentionally leaks the prior
            // instance rather than dropping it).
            return unsafe { &*ptr };
        }
        Self::init_global()
    }

    /// Initialize the global watchdog (first call or after reinit).
    /// Uses compare_exchange so only one caller wins the race.
    fn init_global() -> &'static Self {
        #[cfg(unix)]
        ensure_reinit_in_forked_child();
        let ptr = Box::into_raw(Box::new(Self::start()));
        match global_slot().compare_exchange(
            ptr::null_mut(),
            ptr,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => unsafe { &*ptr },
            Err(existing) => {
                // Another thread won the race — drop ours (the Sender drop
                // causes the spawned thread to exit via Disconnected).
                unsafe {
                    drop(Box::from_raw(ptr));
                    &*existing
                }
            }
        }
    }

    /// Construct matching registration and snapshot capabilities before spawning.
    fn prepare() -> (
        Self,
        mpsc::Receiver<DeadlineEntry>,
        pending_snapshot::Writer,
    ) {
        let (tx, rx) = mpsc::channel();
        let (pending, writer) = pending_snapshot::new();
        let wake = std::sync::Arc::new(WakeState {
            next_wake: AtomicU64::new(AWAKE),
            thread: std::sync::OnceLock::new(),
            base: Instant::now(),
            #[cfg(test)]
            unparks: AtomicUsize::new(0),
            #[cfg(test)]
            before_sleep: std::sync::Mutex::new(None),
        });
        let _unparker = std::sync::Arc::new(Unparker(wake.clone()));
        (
            Self {
                tx,
                pending,
                wake,
                _unparker,
            },
            rx,
            writer,
        )
    }

    /// Start an independent watchdog with its own pending-entry snapshot.
    pub fn start() -> Self {
        let (watchdog, rx, pending) = Self::prepare();
        let wake = watchdog.wake.clone();
        std::thread::Builder::new()
            .name("glide-timeout-watchdog".into())
            .spawn(move || Self::run(rx, pending, wake, CLEANUP_INTERVAL))
            .expect("Failed to spawn timeout watchdog thread");
        watchdog
    }

    /// Register a timeout. Returns a `oneshot::Receiver<()>` that resolves
    /// when the deadline fires.
    ///
    /// `submitted_at` should be the caller's `Instant::now()` — shared with
    /// the latency tracking timer to avoid a redundant clock read.
    #[inline]
    pub fn register(&self, timeout: Duration, submitted_at: Instant) -> oneshot::Receiver<()> {
        let (sender, rx) = oneshot::channel();
        let deadline = submitted_at + timeout;
        self.pending.note_registered();
        let _ = self.tx.send(DeadlineEntry { deadline, sender });
        // Pairs with the fence in `run` before it rechecks the channel: either it
        // sees this entry, or this load sees when it will next wake.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.wake.nanos(deadline) < self.wake.next_wake.load(Ordering::SeqCst)
            && let Some(thread) = self.wake.thread.get()
        {
            #[cfg(test)]
            self.wake.unparks.fetch_add(1, Ordering::Relaxed);
            thread.unpark();
        }
        rx
    }

    /// Watchdog thread main loop.
    fn run(
        rx: mpsc::Receiver<DeadlineEntry>,
        mut pending: pending_snapshot::Writer,
        wake: std::sync::Arc<WakeState>,
        cleanup_interval: Duration,
    ) {
        // Before the first drain, so a registration made earlier is still seen.
        let _ = wake.thread.set(std::thread::current());
        let mut deadlines: BTreeMap<Instant, Vec<DeadlineEntry>> = BTreeMap::new();
        // Registrations whose command had completed before the thread took them
        // from the channel, by deadline and then the order taken. They still
        // count, as they would have if the thread had taken them at once, until
        // the thread's first wake after that deadline or the next cleanup.
        // Nothing wakes it at their deadline, so a read between wakes can count
        // more than main did. Every timeout that fires is a wake, so its
        // diagnostic reads what main's would, apart from completed registrations
        // still in the channel whose deadline passed while the thread was waking.
        let mut completed: BTreeSet<(Instant, u64)> = BTreeSet::new();
        let mut taken: u64 = 0;
        let mut last_cleanup = Instant::now();
        // Registrations no longer counted: fired, cleaned up, or completed and
        // past their deadline.
        let mut retired: usize = 0;

        loop {
            wake.next_wake.store(AWAKE, Ordering::SeqCst);
            let now = Instant::now();

            // The due ones in one split, not one by one, so that a timeout's
            // signal never waits on them. `taken` never reaches `u64::MAX`.
            let later = completed.split_off(&(now, u64::MAX));
            let due = std::mem::replace(&mut completed, later);
            retired += due.len();
            // Before any timeout fires, so its diagnostic reads the count as of now.
            pending.publish(retired);

            // Fire all expired deadlines
            while let Some(entry) = deadlines.first_entry() {
                if *entry.key() > now {
                    break;
                }
                let (_, entries) = entry.remove_entry();
                retired += entries.len();
                for e in entries {
                    if e.sender.is_closed() {
                        continue; // Command completed before timeout
                    }
                    let _ = e.sender.send(());
                }
            }
            drop(due);

            // Drain new registrations (bounded to prevent starvation of deadline firing)
            const MAX_DRAIN_BATCH: usize = 256;
            let mut drained_all = false;
            for _ in 0..MAX_DRAIN_BATCH {
                match rx.try_recv() {
                    Ok(entry) => {
                        if entry.sender.is_closed() {
                            completed.insert((entry.deadline, taken));
                            taken += 1;
                        } else {
                            deadlines.entry(entry.deadline).or_default().push(entry);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        drained_all = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
                // If a deadline is now due, stop draining and go fire it
                if deadlines.keys().next().is_some_and(|d| *d <= now) {
                    break;
                }
            }

            // Periodic cleanup of entries whose receivers were dropped (command completed).
            // Run at most once per interval to amortize cost, and only with the
            // channel empty, so it covers every registration made before it.
            if drained_all && now.duration_since(last_cleanup) >= cleanup_interval {
                deadlines.retain(|_, entries| {
                    let before = entries.len();
                    entries.retain(|e| !e.sender.is_closed());
                    retired += before - entries.len();
                    !entries.is_empty()
                });
                retired += completed.len();
                completed.clear();
                last_cleanup = now;
            }

            // Only this worker can publish to this instance's snapshot.
            pending.publish(retired);
            if !drained_all {
                continue;
            }
            #[cfg(test)]
            if let Some(hook) = wake.before_sleep.lock().unwrap().take() {
                hook();
            }

            // Sleep until the next deadline, or the next cleanup if that is
            // sooner. `register` wakes the thread only for an earlier deadline;
            // later ones wait in the channel until then.
            let next_cleanup = last_cleanup + cleanup_interval;
            let next = match deadlines.keys().next() {
                Some(d) => Some((*d).min(next_cleanup)),
                None => (!completed.is_empty()).then_some(next_cleanup),
            };
            wake.next_wake
                .store(next.map_or(u64::MAX, |d| wake.nanos(d)), Ordering::SeqCst);
            std::sync::atomic::fence(Ordering::SeqCst);
            match rx.try_recv() {
                Ok(entry) => {
                    if entry.sender.is_closed() {
                        completed.insert((entry.deadline, taken));
                        taken += 1;
                    } else {
                        deadlines.entry(entry.deadline).or_default().push(entry);
                    }
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match next {
                Some(d) => std::thread::park_timeout(d.saturating_duration_since(Instant::now())),
                None => std::thread::park(),
            }
        }
    }
}

// ─── Unit Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::sync::Arc;

    // ── Basic Firing Behavior ────────────────────────────────────────────

    #[tokio::test]
    async fn fires_on_deadline() {
        let watchdog = TimeoutWatchdog::start();
        let rx = watchdog.register(Duration::from_millis(50), Instant::now());
        let result = rx.await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn does_not_fire_before_deadline() {
        let watchdog = TimeoutWatchdog::start();
        let mut rx = watchdog.register(Duration::from_millis(200), Instant::now());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn earlier_deadline_has_fired_when_later_resolves() {
        let watchdog = TimeoutWatchdog::start();
        let start = Instant::now();
        let mut rx1 = watchdog.register(Duration::from_millis(30), start);
        let rx2 = watchdog.register(Duration::from_millis(60), start);

        // Checks that an earlier deadline is neither lost nor held behind a
        // later one. Firing order between the two is not observable from
        // here: when both are due in one pass, the watchdog sends both before
        // this task wakes.
        rx2.await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(60));
        assert!(rx1.try_recv().is_ok());
    }

    #[tokio::test]
    async fn cancelled_before_deadline_does_not_fire() {
        let watchdog = TimeoutWatchdog::start();
        let rx = watchdog.register(Duration::from_millis(200), Instant::now());
        drop(rx);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // ── Pending Count ────────────────────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn pending_count_reflects_registered_entries() {
        // Exercise the public accessor. Serial tests may replace the global
        // slot, but retired workers cannot overwrite this instance's snapshot.
        let watchdog = TimeoutWatchdog::global();

        // The watchdog publishes 0 as soon as these entries fire, so the deadline
        // must outlast the whole poll bound below or a slow scheduler reads 0.
        let timeout = Duration::from_secs(10);
        let rx1 = watchdog.register(timeout, Instant::now());
        let rx2 = watchdog.register(timeout, Instant::now());

        // Poll until the watchdog thread drains the channel and publishes our
        // two entries, or until a deadline expires. A fixed sleep is not
        // reliable under concurrent test load.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let count = pending_count();
            if count >= 2 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("pending count must reflect registered entries within 2s: got {count}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Cancel rather than wait for them to fire.
        drop(rx1);
        drop(rx2);
    }

    #[tokio::test]
    async fn pending_count_decrements_on_cancel() {
        // Verify that cancelled entries (dropped receivers) are cleaned up and
        // don't prevent subsequent timeouts from firing.
        let watchdog = TimeoutWatchdog::start();

        // Register 1000 entries and immediately cancel them
        for _ in 0..1000 {
            let rx = watchdog.register(Duration::from_secs(60), Instant::now());
            drop(rx);
        }

        // A subsequent entry must still fire promptly — proves the watchdog
        // thread isn't stuck processing cancelled entries indefinitely.
        let rx = watchdog.register(Duration::from_millis(50), Instant::now());
        let result = tokio::time::timeout(Duration::from_millis(500), rx).await;
        assert!(
            result.is_ok(),
            "watchdog must still fire after mass cancellation"
        );
    }

    fn wait_for_pending(watchdog: &TimeoutWatchdog, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while watchdog.pending.load() != expected {
            assert!(
                Instant::now() < deadline,
                "pending snapshot did not reach {expected}"
            );
            std::thread::yield_now();
        }
    }

    fn wait_for_signal(mut signal: oneshot::Receiver<()>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match signal.try_recv() {
                Ok(()) => return,
                Err(oneshot::error::TryRecvError::Closed) => {
                    panic!("worker dropped timeout signal")
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            assert!(Instant::now() < deadline, "worker did not fire timeout");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn join_worker(worker: std::thread::JoinHandle<()>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() {
            assert!(
                Instant::now() < deadline,
                "worker did not exit after disconnect"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        worker.join().unwrap();
    }

    #[test]
    fn retired_worker_cannot_overwrite_replacement_snapshot() {
        let (retired, rx, writer) = TimeoutWatchdog::prepare();
        let wake = retired.wake.clone();
        // No cleanup wake, so once asleep the worker wakes only when asked.
        let worker = std::thread::spawn(move || {
            TimeoutWatchdog::run(rx, writer, wake, Duration::from_secs(3600))
        });
        // Establish that the old worker is running before creating its replacement.
        let first = retired.register(Duration::ZERO, Instant::now());
        wait_for_signal(first);

        let replacement = TimeoutWatchdog::start();
        let mut first = replacement.register(Duration::from_secs(60), Instant::now());
        let mut second = replacement.register(Duration::from_secs(60), Instant::now());
        wait_for_pending(&replacement, 2);

        // Force a publication by the retired worker AFTER the replacement's 2,
        // and leave it a pending registration of its own, which must not show
        // in the replacement's count. With the worker asleep on that 60 s
        // deadline, only the last handle's drop can wake it to exit, and
        // joining ensures its final publication has completed before asserting.
        let wake = retired.register(Duration::ZERO, Instant::now());
        wait_for_signal(wake);
        let _stray = retired.register(Duration::from_secs(60), Instant::now());
        wait_for_sleep(&retired);
        drop(retired);
        join_worker(worker);
        assert_eq!(replacement.pending.load(), 2);
        assert_eq!(first.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(second.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    }

    #[test]
    fn losing_candidate_cannot_overwrite_elected_snapshot() {
        let elected = TimeoutWatchdog::start();
        let mut first = elected.register(Duration::from_secs(60), Instant::now());
        let mut second = elected.register(Duration::from_secs(60), Instant::now());
        wait_for_pending(&elected, 2);

        // Model a candidate losing the CAS and being dropped before its spawned
        // worker is first scheduled. The real worker loop publishes before
        // observing Disconnected; that publication, and the loser's own
        // pending registration, must belong only to the loser.
        let (loser, rx, writer) = TimeoutWatchdog::prepare();
        let wake = loser.wake.clone();
        let _stray = loser.register(Duration::from_secs(60), Instant::now());
        drop(loser);
        join_worker(std::thread::spawn(move || {
            TimeoutWatchdog::run(rx, writer, wake, CLEANUP_INTERVAL)
        }));
        assert_eq!(elected.pending.load(), 2);
        assert_eq!(first.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(second.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    }

    /// A watchdog whose thread is driven by hand, cleaning up every
    /// `cleanup_interval`.
    fn start_with_cleanup(cleanup_interval: Duration) -> TimeoutWatchdog {
        let (watchdog, rx, writer) = TimeoutWatchdog::prepare();
        let wake = watchdog.wake.clone();
        std::thread::spawn(move || TimeoutWatchdog::run(rx, writer, wake, cleanup_interval));
        watchdog
    }

    /// Waits until the thread has drained the channel and published when it
    /// will next wake. Callers hold a deadline, so `u64::MAX` (asleep with no
    /// deadline) means the thread has not taken it yet.
    fn wait_for_sleep(watchdog: &TimeoutWatchdog) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(
            watchdog.wake.next_wake.load(Ordering::SeqCst),
            AWAKE | u64::MAX
        ) {
            assert!(Instant::now() < deadline, "worker did not go to sleep");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// With its thread asleep until a 60 s deadline, the watchdog does not
    /// wake it for later deadlines, and does wake it for an earlier one.
    /// `pending_count` counts them all from the moment they are made.
    #[test]
    fn register_wakes_the_thread_only_for_an_earlier_deadline() {
        let watchdog = start_with_cleanup(Duration::from_secs(3600));
        let start = Instant::now();
        let mut held = vec![watchdog.register(Duration::from_secs(60), start)];
        wait_for_sleep(&watchdog);
        let unparks = watchdog.wake.unparks.load(Ordering::Relaxed);
        for i in 1..=100 {
            held.push(watchdog.register(Duration::from_secs(60 + i), start));
        }
        assert_eq!(watchdog.wake.unparks.load(Ordering::Relaxed), unparks);
        assert_eq!(watchdog.pending.load(), 101);

        wait_for_signal(watchdog.register(Duration::ZERO, Instant::now()));
        drop(held);
    }

    /// A registration made after the thread found the channel empty, but
    /// before it published when it will next wake, does not wake it, so the
    /// thread's last look at the channel before it sleeps must take it.
    #[test]
    fn thread_checks_the_channel_once_more_before_it_sleeps() {
        let (watchdog, rx, writer) = TimeoutWatchdog::prepare();
        let (signal_tx, signal_rx) = std::sync::mpsc::channel();
        let handle = watchdog.clone();
        *watchdog.wake.before_sleep.lock().unwrap() = Some(Box::new(move || {
            // `next_wake` is still `AWAKE` here, so this does not unpark the thread.
            signal_tx
                .send(handle.register(Duration::ZERO, Instant::now()))
                .unwrap();
        }));
        let wake = watchdog.wake.clone();
        std::thread::spawn(move || TimeoutWatchdog::run(rx, writer, wake, CLEANUP_INTERVAL));
        wait_for_signal(signal_rx.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    /// The thread takes registrations from the channel and cleans up at least
    /// once per cleanup interval, even while its next deadline is later.
    #[test]
    fn thread_drains_and_cleans_up_at_least_once_per_cleanup_interval() {
        let watchdog = start_with_cleanup(Duration::from_millis(20));
        let start = Instant::now();
        let _first = watchdog.register(Duration::from_secs(60), start);
        wait_for_sleep(&watchdog);
        // Completed at once, so it stops counting at the cleanup after its drain.
        drop(watchdog.register(Duration::from_secs(61), start));
        wait_for_pending(&watchdog, 1);
    }

    /// A registration whose command completed before the thread took it from
    /// the channel still counts, as if the thread had taken it at once, and
    /// stops counting at the thread's first wake after its deadline.
    #[test]
    fn completed_registration_counts_until_its_deadline() {
        let watchdog = start_with_cleanup(Duration::from_secs(3600));
        let start = Instant::now();
        let _held = watchdog.register(Duration::from_secs(60), start);
        wait_for_sleep(&watchdog);
        let timeout = Duration::from_millis(500);
        drop(watchdog.register(timeout, start));
        // An earlier deadline wakes the thread, which takes both from the channel.
        // Once it is asleep again, it has published the count after firing that one.
        wait_for_signal(watchdog.register(Duration::ZERO, Instant::now()));
        wait_for_sleep(&watchdog);
        assert_eq!(watchdog.pending.load(), 2);

        let past = start + timeout + Duration::from_millis(5);
        std::thread::sleep(past.saturating_duration_since(Instant::now()));
        wait_for_signal(watchdog.register(Duration::ZERO, Instant::now()));
        wait_for_sleep(&watchdog);
        assert_eq!(watchdog.pending.load(), 1);
    }

    // ── Diagnosis ────────────────────────────────────────────────────────

    /// A command still queued after a failed attempt timed out waiting to retry;
    /// with no attempt yet it is client backpressure, and once its retry is sent
    /// it is the server's. The log and the circuit breaker's count say the same.
    #[rstest::rstest]
    #[case::no_attempt_yet(
        CommandPhase::Queued,
        0,
        "cause=ClientBackpressure {",
        "TimeoutClientBackpressure"
    )]
    #[case::after_a_failed_attempt(
        CommandPhase::Queued,
        1,
        "cause=WaitingToRetry phase=Queued",
        "TimeoutWaitingToRetry"
    )]
    #[case::retry_sent(
        CommandPhase::Sent,
        1,
        "cause=ServerUnresponsive {",
        "TimeoutServerUnresponsive"
    )]
    fn command_diagnosis(
        #[case] phase: CommandPhase,
        #[case] retry_count: u8,
        #[case] logged: &str,
        #[case] counted: &str,
    ) {
        // The cause the timeout arm gives each phase when few commands are pending.
        let cause = match phase {
            CommandPhase::Queued => TimeoutCause::ClientBackpressure {
                queue_depth: 0,
                scheduling_delay: Duration::from_millis(500),
            },
            CommandPhase::Sent => TimeoutCause::ServerUnresponsive {
                node: "unknown".to_owned(),
            },
        };
        let event = TimeoutEvent {
            cause,
            command: "MGET",
            node: "unknown".to_owned(),
            phase,
            configured_timeout: Duration::from_millis(500),
            actual_elapsed: Duration::from_millis(500),
            pending_commands: 0,
            recent_p99_latency: None,
            rss_bytes: None,
            suggested_timeout: None,
            inflight_at_register: None,
            inflight_at_timeout: None,
            retry_count,
        };
        let line = event.to_string();
        assert!(line.contains(logged), "{line}");
        assert_eq!(event.kind(), counted);
    }

    // ── Latency Tracker ──────────────────────────────────────────────────

    #[tokio::test]
    async fn latency_tracker_reports_p99() {
        let tracker = Arc::new(LatencyTracker::new(128));
        for i in 1..=100 {
            tracker.record(Duration::from_millis(i));
        }
        let p99 = tracker.p99().unwrap();
        assert!(p99 >= Duration::from_millis(95));
        assert!(p99 <= Duration::from_millis(100));
    }

    #[tokio::test]
    async fn latency_tracker_returns_none_with_few_samples() {
        let tracker = Arc::new(LatencyTracker::new(128));
        for i in 1..=5 {
            tracker.record(Duration::from_millis(i));
        }
        assert!(tracker.p99().is_none());
    }

    #[tokio::test]
    async fn latency_tracker_wraps_around() {
        let tracker = Arc::new(LatencyTracker::new(16));
        for i in 1..=20 {
            tracker.record(Duration::from_millis(i));
        }
        let p99 = tracker.p99().unwrap();
        assert!(p99 >= Duration::from_millis(19));
        assert!(p99 <= Duration::from_millis(20));
    }

    // ── Concurrency & Throughput ─────────────────────────────────────────

    #[tokio::test]
    async fn high_throughput_register() {
        let watchdog = TimeoutWatchdog::start();
        let start = Instant::now();
        let mut receivers = Vec::with_capacity(10_000);
        for _ in 0..10_000 {
            let rx = watchdog.register(Duration::from_secs(60), Instant::now());
            receivers.push(rx);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "10K registrations took {:?} — possible contention",
            elapsed
        );
        drop(receivers);
    }

    #[tokio::test]
    async fn completed_commands_dont_accumulate() {
        let watchdog = TimeoutWatchdog::start();
        for _ in 0..1000 {
            let _rx = watchdog.register(Duration::from_secs(1), Instant::now());
            // rx is immediately dropped — simulates command completing
        }

        tokio::time::sleep(Duration::from_millis(50)).await;

        let rx = watchdog.register(Duration::from_millis(30), Instant::now());
        let result = tokio::time::timeout(Duration::from_millis(200), rx).await;
        assert!(
            result.is_ok(),
            "Watchdog should still function after cleanup"
        );
    }

    #[tokio::test]
    async fn concurrent_register_from_multiple_tasks() {
        let watchdog = TimeoutWatchdog::start();
        let mut handles = Vec::new();
        for _ in 0..10 {
            let w = watchdog.clone();
            handles.push(tokio::spawn(async move {
                let mut rxs = Vec::new();
                for _ in 0..100 {
                    let rx = w.register(Duration::from_millis(50), Instant::now());
                    rxs.push(rx);
                }
                for rx in rxs {
                    let _ = rx.await;
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    }

    // ── Tokio Starvation ─────────────────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn watchdog_fires_under_tokio_starvation() {
        let watchdog = TimeoutWatchdog::start();
        let rx = watchdog.register(Duration::from_millis(100), Instant::now());

        let blocker = tokio::spawn(async {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let result = tokio::time::timeout(Duration::from_secs(1), rx).await;
        assert!(
            result.is_ok(),
            "Watchdog should fire despite Tokio starvation"
        );
        blocker.abort();
    }

    // ── cmd_name_from_bytes ──────────────────────────────────────────────

    #[tokio::test]
    async fn cmd_name_from_bytes_resolves_common_commands() {
        assert_eq!(cmd_name_from_bytes(b"GET"), "GET");
        assert_eq!(cmd_name_from_bytes(b"get"), "GET");
        assert_eq!(cmd_name_from_bytes(b"Set"), "SET");
        assert_eq!(cmd_name_from_bytes(b"HGETALL"), "HGETALL");
        assert_eq!(cmd_name_from_bytes(b"ping"), "PING");
        assert_eq!(cmd_name_from_bytes(b"ZADD"), "ZADD");
        assert_eq!(cmd_name_from_bytes(b"LPUSH"), "LPUSH");
        assert_eq!(cmd_name_from_bytes(b"EXPIRE"), "EXPIRE");
        assert_eq!(cmd_name_from_bytes(b"CLUSTER"), "CLUSTER");
        assert_eq!(cmd_name_from_bytes(b"SUBSCRIBE"), "SUBSCRIBE");
        assert_eq!(cmd_name_from_bytes(b"PTTL"), "PTTL");
        assert_eq!(cmd_name_from_bytes(b"HMGET"), "HMGET");
        assert_eq!(cmd_name_from_bytes(b"HMSET"), "HMSET");
        assert_eq!(cmd_name_from_bytes(b"BITCOUNT"), "BITCOUNT");
        assert_eq!(cmd_name_from_bytes(b"EXPIREAT"), "EXPIREAT");
        assert_eq!(cmd_name_from_bytes(b"PEXPIREAT"), "PEXPIREAT");
        assert_eq!(cmd_name_from_bytes(b"INCRBYFLOAT"), "INCRBYFLOAT");
        assert_eq!(cmd_name_from_bytes(b"unknowncmd"), "UNKNOWN");
    }

    // ── Global Instance ──────────────────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn repeated_calls_reuse_the_same_instance() {
        let before = TimeoutWatchdog::global();
        let after = TimeoutWatchdog::global();
        assert!(
            std::ptr::eq(before, after),
            "global() must not replace a live instance"
        );

        let rx = after.register(Duration::from_millis(50), Instant::now());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), rx)
                .await
                .is_ok(),
            "watchdog must still fire"
        );
    }

    #[tokio::test]
    #[serial]
    async fn concurrent_global_calls_converge_on_one_instance() {
        const THREADS: usize = 8;

        // Clear the slot so every thread races to start the global. The old
        // instance is leaked, as in a forked child.
        TimeoutWatchdog::global();
        let previous = global_slot().swap(ptr::null_mut(), Ordering::AcqRel);

        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        // Addresses, because `*const T` is not `Send`.
        let handed_out: Vec<usize> = (0..THREADS)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    TimeoutWatchdog::global() as *const TimeoutWatchdog as usize
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|worker| worker.join().expect("worker panicked"))
            .collect();

        let elected = handed_out[0];
        assert!(
            handed_out.iter().all(|got| *got == elected),
            "concurrent global() calls handed out more than one instance"
        );
        assert_ne!(
            elected, previous as usize,
            "global() must start a new instance after the slot is cleared"
        );

        let elected = unsafe { &*(elected as *const TimeoutWatchdog) };
        let rx = elected.register(Duration::from_millis(50), Instant::now());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), rx)
                .await
                .is_ok(),
            "the elected watchdog must fire"
        );
    }

    // ── Fork Safety (reinit) ─────────────────────────────────────────────

    /// Run `child` in a forked child and assert it returned true. The child
    /// never returns into the test harness, and a child that does not exit
    /// within the deadline is killed so the test fails instead of hanging.
    #[cfg(unix)]
    fn assert_in_forked_child(child: impl FnOnce() -> bool + std::panic::UnwindSafe) {
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let ok = std::panic::catch_unwind(child);
            unsafe { libc::_exit(if matches!(ok, Ok(true)) { 0 } else { 1 }) };
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut status = 0;
        loop {
            let reaped = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            assert!(reaped >= 0, "waitpid failed");
            if reaped == pid {
                break;
            }
            if Instant::now() >= deadline {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &mut status, 0);
                }
                panic!("forked child did not exit within 30 s and was killed");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "forked child failed (raw wait status {status})"
        );
    }

    /// Wait for a deadline registered on the global watchdog to fire.
    #[cfg(unix)]
    fn global_deadline_fires() -> bool {
        let rx = TimeoutWatchdog::global().register(Duration::from_millis(10), Instant::now());
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), rx).await })
            .is_ok_and(|r| r.is_ok())
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn forked_child_gets_working_watchdog() {
        // Start the global watchdog in the parent and let it fire once.
        assert!(
            global_deadline_fires(),
            "parent watchdog must fire before the fork"
        );

        // The parent's watchdog thread is not copied into the child, so a
        // deadline registered there only fires if the child got a fresh one.
        assert_in_forked_child(global_deadline_fires);
    }

    /// glibc 2.36 and later drop their atfork lock while prepare handlers run,
    /// and the child skips any handler registered after its fork began. If
    /// one thread forks while another runs the first `global()`, the child
    /// misses the reinit handler and inherits a watchdog without its thread.
    ///
    /// A prepare handler holds the fork in that window until the first
    /// `global()` returns. Where the lock stays held (macOS, musl, older
    /// glibc), that `global()` waits for the fork instead, the handler gives
    /// up after 5 s, and the child starts its own watchdog.
    #[cfg(unix)]
    #[test]
    fn child_forked_during_first_global_gets_working_watchdog() {
        use std::sync::atomic::AtomicBool;

        // The window only exists while the global has never been created,
        // so run the scenario alone in a fresh copy of this test binary.
        const IN_FRESH_PROCESS: &str = "GLIDE_TEST_FRESH_PROCESS";
        const FRESH_PROCESS_PASSED: i32 = 73;
        if std::env::var_os(IN_FRESH_PROCESS).is_none() {
            let name = concat!(
                module_path!(),
                "::child_forked_during_first_global_gets_working_watchdog"
            );
            let name = name.split_once("::").unwrap().1;
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--test-threads=1", "--nocapture"])
                .env(IN_FRESH_PROCESS, "1")
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    panic!("fresh test process did not exit within 60 s and was killed");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            // A distinct code proves the scenario ran; a stale test name
            // would make libtest run nothing and exit 0.
            assert_eq!(
                status.code(),
                Some(FRESH_PROCESS_PASSED),
                "fresh test process failed: {status}"
            );
            return;
        }

        static ARMED: AtomicBool = AtomicBool::new(false);
        static FORK_IN_PREPARE: AtomicBool = AtomicBool::new(false);
        static FIRST_GLOBAL_DONE: AtomicBool = AtomicBool::new(false);
        extern "C" fn hold_fork_in_prepare() {
            if !ARMED.swap(false, Ordering::AcqRel) {
                return;
            }
            FORK_IN_PREPARE.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !FIRST_GLOBAL_DONE.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        assert!(GLOBAL_SLOT.load(Ordering::Acquire).is_null());
        // Registered before the fork starts, so it runs. The watchdog's
        // handler is registered inside the window, after the fork took its
        // snapshot, so glibc skips it in the child.
        let rc = unsafe { libc::pthread_atfork(Some(hold_fork_in_prepare), None, None) };
        assert_eq!(rc, 0);
        ARMED.store(true, Ordering::Release);

        let first_global = std::thread::spawn(|| {
            while !FORK_IN_PREPARE.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            TimeoutWatchdog::global();
            FIRST_GLOBAL_DONE.store(true, Ordering::Release);
        });
        assert_in_forked_child(global_deadline_fires);
        first_global.join().unwrap();
        std::process::exit(FRESH_PROCESS_PASSED);
    }

    /// A raw clone() runs no atfork handlers, so only the wipe-on-fork page
    /// can clear the slot in this child. This also catches a madvise call
    /// that fails without anyone noticing.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial]
    fn slot_is_zeroed_in_child_without_atfork_handlers() {
        TimeoutWatchdog::global();
        assert!(!global_slot().load(Ordering::Acquire).is_null());

        let pid = unsafe { libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0) };
        assert!(pid >= 0, "clone failed");
        if pid == 0 {
            // Only atomic loads and _exit: the child has one thread and must
            // not touch locks the parent's other threads may hold.
            let wiped = global_slot().load(Ordering::Acquire).is_null();
            unsafe { libc::_exit(if wiped { 0 } else { 1 }) };
        }
        let mut status = 0;
        let reaped = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        assert_eq!(reaped, pid as libc::pid_t);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "slot was not zeroed in the child (raw wait status {status})"
        );
    }
}
