//! Dedicated timeout watchdog thread that fires timeouts independently of the
//! Tokio runtime and provides structured diagnostics about timeout causes.
//!
//! Design: The hot path (`register()`) pushes the deadline into a per-thread-sharded
//! inbox (an uncontended mutex). The watchdog thread owns the deadline buckets
//! exclusively and publishes the time it will next look at the inboxes; a
//! registration wakes it only when its deadline is earlier than that. Otherwise
//! the thread sleeps to the next bucket that is due, or for at most
//! `DRAIN_INTERVAL` while registrations keep arriving (to recycle their slots).
//! (Previously: an std MPSC channel whose receiver slept to the next
//! nanosecond-resolution deadline, so it woke at roughly the registration rate.)
//!
//! The watchdog is a pure timer — it just signals "timeout fired" with `()`.
//! All diagnostic event construction moves to the consumer side (`client/mod.rs`).

use futures::task::AtomicWaker;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

// ─── Public Types ────────────────────────────────────────────────────────────

/// Instance-local snapshot capabilities. Only the worker owns the writer;
/// handles may clone readers without gaining publication authority.
mod pending_snapshot {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone)]
    pub(super) struct Reader(Arc<AtomicUsize>);

    pub(super) struct Writer(Arc<AtomicUsize>);

    pub(super) fn new() -> (Reader, Writer) {
        let count = Arc::new(AtomicUsize::new(0));
        (Reader(Arc::clone(&count)), Writer(count))
    }

    impl Reader {
        pub(super) fn load(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl Writer {
        pub(super) fn publish(&mut self, count: usize) {
            self.0.store(count, Ordering::Relaxed);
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

/// Coarse tick of the watchdog's deadline buckets. A timeout fires at the first tick boundary
/// at or after its deadline — never early, and less than one tick late plus the OS wake-up
/// latency of the watchdog thread (`park_timeout`). That latency is well under a tick on Linux;
/// platforms with a coarser sleep granularity add it on top.
/// Request timeouts are in the hundreds of milliseconds and up, so 1 ms is well inside them.
pub const WATCHDOG_TICK: Duration = Duration::from_millis(1);

/// While registrations keep arriving, the thread looks at the inboxes at least this often (even
/// when no deadline is due), so slots of completed requests return to the pools and
/// `pending_count()` stays fresh. With no new registrations it sleeps to the next due bucket.
const DRAIN_INTERVAL: Duration = Duration::from_millis(10);

/// Inbox shards, assigned to calling threads round-robin. Registrations from different threads
/// land in different shards, so the per-registration lock is almost always uncontended. (Most
/// glide clients register from their single runtime thread, so usually one shard is in use.)
const INBOX_SHARDS: usize = 16;

const SLOT_PENDING: u8 = 0;
const SLOT_FIRED: u8 = 1;
const SLOT_CANCELLED: u8 = 2;
/// The watchdog thread is gone (handle dropped or thread died): the receiver resolves to
/// `Err(RecvError)`, exactly like the old `oneshot` whose sender was dropped.
const SLOT_DEAD: u8 = 3;

/// Shared state of one registration: written by the watchdog (fire/dead) and by the receiver
/// (cancel on drop). Replaces the per-command `tokio::sync::oneshot` channel.
struct TimerSlot {
    state: AtomicU8,
    waker: AtomicWaker,
}

impl TimerSlot {
    /// Watchdog side: PENDING -> `to` (FIRED or DEAD), then wake the receiver. A slot the
    /// receiver already cancelled is left alone.
    fn resolve(&self, to: u8) {
        if self
            .state
            .compare_exchange(SLOT_PENDING, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.waker.wake();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Relaxed) == SLOT_CANCELLED
    }
}

/// Internal entry handed from callers to the watchdog thread.
/// Minimal struct: the watchdog is a pure timer.
///
/// Dropping an entry that still holds its slot resolves the slot to `SLOT_DEAD` (a no-op if it
/// already fired or was cancelled). So however an entry is lost on the watchdog side (shutdown,
/// or a panic mid-loop in a build that unwinds), its receiver gets `Err(RecvError)` and the
/// caller takes its fallback instead of waiting forever. (Builds with `panic = "abort"`, such
/// as the FFI, Java and Node libraries, abort the process on a panic instead.)
struct DeadlineEntry {
    deadline: Instant,
    /// `None` only after [`retire`] took the slot out.
    slot: Option<Arc<TimerSlot>>,
    /// Inbox shard of the registering thread: a retired slot goes back to this shard's free
    /// list, so it is reused (not freed) by the thread that allocated it.
    shard: u8,
}

impl DeadlineEntry {
    fn new(deadline: Instant, slot: Arc<TimerSlot>, shard: u8) -> Self {
        Self {
            deadline,
            slot: Some(slot),
            shard,
        }
    }

    fn slot(&self) -> &TimerSlot {
        self.slot
            .as_deref()
            .expect("a live DeadlineEntry holds its slot")
    }
}

impl Drop for DeadlineEntry {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            slot.resolve(SLOT_DEAD);
        }
    }
}

/// Max pooled slots per inbox shard; surplus retired slots are freed normally.
const FREE_CAP: usize = 8192;

/// Largest inbox buffer (in entries) the watchdog keeps after a drain; a larger one, left by a
/// registration burst, is freed instead of being handed back to a shard.
const INBOX_KEEP_CAPACITY: usize = 1024;

/// How often slots whose receiver went away while still in the deadline buckets are swept out
/// (and returned to their shard's pool).
const SWEEP_INTERVAL: Duration = Duration::from_millis(10);

/// Max entries one sweep pass inspects. The sweep resumes where the previous pass stopped, so a
/// large resident set (many blocking commands, or a timeout storm) is covered over several
/// passes instead of one pass costing O(resident entries) every `SWEEP_INTERVAL`.
const SWEEP_BUDGET: usize = 4096;

fn new_slot() -> Arc<TimerSlot> {
    Arc::new(TimerSlot {
        state: AtomicU8::new(SLOT_PENDING),
        waker: AtomicWaker::new(),
    })
}

/// Watchdog side: release our reference to a slot. If it was the last one (the receiver is
/// gone), reset the slot and queue it for its shard's pool instead of freeing it here — so the
/// allocation is neither re-made by the next `register()` nor freed on this thread (a
/// cross-thread free of memory a worker allocated).
///
/// Only called once the slot is resolved (fired) or cancelled, never while it is pending.
fn retire(recycle: &mut [Vec<Arc<TimerSlot>>], mut e: DeadlineEntry) {
    let Some(mut slot) = e.slot.take() else {
        return;
    };
    debug_assert_ne!(slot.state.load(Ordering::Relaxed), SLOT_PENDING);
    if let Some(s) = Arc::get_mut(&mut slot) {
        s.state = AtomicU8::new(SLOT_PENDING);
        s.waker = AtomicWaker::new();
        recycle[e.shard as usize].push(slot);
    }
}

/// Per-shard state behind the shard mutex.
#[derive(Default)]
struct ShardInner {
    /// New registrations, drained by the watchdog once per tick.
    pending: Vec<DeadlineEntry>,
    /// Retired slots handed back by the watchdog, reused by `register()`.
    free: Vec<Arc<TimerSlot>>,
}

/// Error returned by a [`TimeoutReceiver`] when the watchdog thread is gone before the deadline
/// fired (same meaning as `tokio::sync::oneshot::error::RecvError` in the previous design).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecvError;

impl std::fmt::Display for RecvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("timeout watchdog is gone")
    }
}
impl std::error::Error for RecvError {}

/// Error returned by [`TimeoutReceiver::try_recv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryRecvError {
    /// The deadline has not fired yet.
    Empty,
    /// The watchdog thread is gone.
    Closed,
}

/// Resolves to `Ok(())` when the deadline fires, or `Err(RecvError)` if the watchdog thread is
/// gone. Dropping it cancels the registration (the watchdog then discards the entry without
/// firing it), exactly like dropping the old `oneshot::Receiver`.
pub struct TimeoutReceiver {
    slot: Arc<TimerSlot>,
}

impl TimeoutReceiver {
    /// Non-blocking check, mirroring `oneshot::Receiver::try_recv`.
    pub fn try_recv(&mut self) -> Result<(), TryRecvError> {
        match self.slot.state.load(Ordering::Acquire) {
            SLOT_FIRED => Ok(()),
            SLOT_DEAD => Err(TryRecvError::Closed),
            _ => Err(TryRecvError::Empty),
        }
    }
}

impl std::future::Future for TimeoutReceiver {
    type Output = Result<(), RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let check = |s: u8| match s {
            SLOT_FIRED => Some(Ok(())),
            SLOT_DEAD => Some(Err(RecvError)),
            _ => None,
        };
        if let Some(r) = check(self.slot.state.load(Ordering::Acquire)) {
            return Poll::Ready(r);
        }
        self.slot.waker.register(cx.waker());
        // Re-check after registering, so a fire racing the registration is not lost.
        match check(self.slot.state.load(Ordering::Acquire)) {
            Some(r) => Poll::Ready(r),
            None => Poll::Pending,
        }
    }
}

impl Drop for TimeoutReceiver {
    fn drop(&mut self) {
        // PENDING -> CANCELLED; a fired/dead slot stays as it is.
        let _ = self.slot.state.compare_exchange(
            SLOT_PENDING,
            SLOT_CANCELLED,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        // Drop the registered task waker now rather than when the watchdog drops its ref.
        drop(self.slot.waker.take());
    }
}

// ─── Timeout Watchdog ────────────────────────────────────────────────────────

/// Cache-line padded inbox shard.
#[repr(align(128))]
struct InboxShard(Mutex<ShardInner>);

struct WatchdogShared {
    inbox: [InboxShard; INBOX_SHARDS],
    /// Origin of the deadline buckets and of `next_look`.
    epoch: Instant,
    /// When the watchdog thread will next look at the inboxes, in nanoseconds since `epoch`
    /// (`u64::MAX`: parked until woken). The thread stores it *before* it drains the inboxes
    /// and never sleeps past it. A registration whose deadline is earlier lowers it and unparks
    /// the thread, so a new short deadline is never served late, while registrations with later
    /// deadlines (the common case) neither write it nor wake the thread.
    ///
    /// The low bit tells who wrote the value. The thread stores odd values (a promise: it will
    /// look by then). Registrants lower it to even values (a request whose unpark may still be
    /// on its way: the registrant can be descheduled between its `fetch_min` and its unpark).
    /// A registrant may rely only on an odd value; on an even one it unparks the thread itself.
    next_look: AtomicU64,
    /// Set when the last handle is dropped, or by the thread itself on exit.
    shutdown: AtomicBool,
    thread: OnceLock<std::thread::Thread>,
    /// Loop iterations of the watchdog thread: one per wake-up, plus the rare round that goes on
    /// without parking. Written only by that thread.
    wakeups: AtomicU64,
    /// Test hook: panic in the middle of a drain, with drained entries still in hand.
    #[cfg(test)]
    panic_in_drain: AtomicBool,
    /// Test hook: when `HOOK_ARMED`, the first iteration that fires the last outstanding
    /// deadline stops right after its drain (`HOOK_HOLDING`) until the test sets `HOOK_RELEASED`.
    #[cfg(test)]
    hold_after_drain: AtomicU8,
    /// Test hook: when `HOOK_ARMED`, the first registrant that lowers `next_look` stops right
    /// before its unpark (`HOOK_HOLDING`), as if descheduled there, until the test sets
    /// `HOOK_RELEASED`.
    #[cfg(test)]
    hold_before_unpark: AtomicU8,
}

#[cfg(test)]
const HOOK_ARMED: u8 = 1;
#[cfg(test)]
const HOOK_HOLDING: u8 = 2;
#[cfg(test)]
const HOOK_RELEASED: u8 = 3;

impl WatchdogShared {
    fn unpark(&self) {
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    /// See `hold_before_unpark`.
    #[cfg(test)]
    fn test_hold_before_unpark(&self) {
        let hook = &self.hold_before_unpark;
        if hook
            .compare_exchange(
                HOOK_ARMED,
                HOOK_HOLDING,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            let held = Instant::now();
            while hook.load(Ordering::Acquire) != HOOK_RELEASED
                && held.elapsed() < Duration::from_secs(5)
            {
                std::thread::yield_now();
            }
        }
    }
}

/// Dropped when the last [`TimeoutWatchdog`] clone goes: tells the thread to resolve every
/// outstanding receiver to `Err(RecvError)` and exit (the old design's mpsc-disconnect path).
struct HandleToken(Arc<WatchdogShared>);

impl Drop for HandleToken {
    fn drop(&mut self) {
        self.0.shutdown.store(true, Ordering::SeqCst);
        self.0.unpark();
    }
}

/// Handle to the watchdog thread. Register deadlines and receive a signal
/// when the timeout fires.
///
/// Design: `register()` takes a small shared slot from its shard's pool
/// (allocating only when the pool is empty), pushes it into a per-thread-sharded inbox under an
/// uncontended mutex, and returns. Retired slots go back to the pool of the shard that
/// allocated them, so in steady state a registration neither allocates nor causes a free on
/// the watchdog thread. It wakes the watchdog thread only when its deadline is earlier than the
/// time the thread has published as its next look at the inboxes (`next_look`). The thread
/// drops drained entries whose receiver already went away without ever indexing them, and keeps
/// the rest in coarse per-tick buckets, so a command that completes before the next drain costs
/// the thread nothing beyond that drain.
#[derive(Clone)]
pub struct TimeoutWatchdog {
    shared: Arc<WatchdogShared>,
    _token: Arc<HandleToken>,
    pending: pending_snapshot::Reader,
}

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
/// The pending count is per instance, so clearing the slot also makes
/// [`pending_count`] report the fresh instance's count.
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

thread_local! {
    /// Inbox shard of the calling thread, assigned round-robin on first use.
    static SHARD: usize = {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed) % INBOX_SHARDS
    };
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
                // Another thread won the race — drop ours (dropping its last
                // handle sets `shutdown` and unparks the spawned thread, which exits).
                unsafe {
                    drop(Box::from_raw(ptr));
                    &*existing
                }
            }
        }
    }

    /// Test hook: stop the global watchdog's thread, as if it had died. Every outstanding and
    /// later registration on it resolves to `Err(RecvError)`, so callers take their
    /// dead-watchdog fallback. Call [`TimeoutWatchdog::restart_global_for_test`] to install a
    /// live one.
    #[cfg(any(test, feature = "test-util"))]
    pub fn stop_global_for_test() {
        let w = Self::global();
        w.shared.shutdown.store(true, Ordering::SeqCst);
        w.shared.unpark();
    }

    /// Test hook: unset the global watchdog, so the next [`TimeoutWatchdog::global`] call
    /// starts a fresh one. The old instance is leaked, as the fork reinit does.
    #[cfg(any(test, feature = "test-util"))]
    pub fn restart_global_for_test() {
        global_slot().store(ptr::null_mut(), Ordering::Release);
    }

    /// Construct matching registration and snapshot capabilities before spawning.
    /// Returns the handle, the state its worker runs on, and the only writer of
    /// this instance's pending-entry snapshot.
    fn prepare() -> (Self, Arc<WatchdogShared>, pending_snapshot::Writer) {
        let shared = Arc::new(WatchdogShared {
            inbox: std::array::from_fn(|_| InboxShard(Mutex::new(ShardInner::default()))),
            epoch: Instant::now(),
            next_look: AtomicU64::new(u64::MAX),
            shutdown: AtomicBool::new(false),
            thread: OnceLock::new(),
            wakeups: AtomicU64::new(0),
            #[cfg(test)]
            panic_in_drain: AtomicBool::new(false),
            #[cfg(test)]
            hold_after_drain: AtomicU8::new(0),
            #[cfg(test)]
            hold_before_unpark: AtomicU8::new(0),
        });
        let (pending, writer) = pending_snapshot::new();
        let watchdog = Self {
            _token: Arc::new(HandleToken(shared.clone())),
            shared: shared.clone(),
            pending,
        };
        (watchdog, shared, writer)
    }

    /// Start an independent watchdog with its own pending-entry snapshot.
    pub fn start() -> Self {
        let (watchdog, shared, pending) = Self::prepare();
        let handle = std::thread::Builder::new()
            .name("glide-timeout-watchdog".into())
            .spawn(move || Self::run_worker(shared, pending))
            .expect("Failed to spawn timeout watchdog thread");
        let _ = watchdog.shared.thread.set(handle.thread().clone());
        watchdog
    }

    /// Body of the watchdog thread.
    fn run_worker(shared: Arc<WatchdogShared>, mut pending: pending_snapshot::Writer) {
        // Whatever ends the loop (shutdown or a panic), every outstanding receiver must
        // resolve to Err(RecvError) so callers fall back instead of hanging. Entries the
        // loop held when it unwound were already resolved by `DeadlineEntry::drop`.
        let mut wheel = Wheel::new(shared.epoch);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::run(&shared, &mut wheel, &mut pending)
        }));
        shared.shutdown.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        // Dropping the entries resolves their receivers to Err(RecvError). Inbox entries
        // are dropped after the shard lock is released, so no receiver's waker runs
        // under it.
        wheel.kill_all();
        for shard in shared.inbox.iter() {
            let drained = std::mem::take(&mut lock(&shard.0).pending);
            drop(drained);
        }
        pending.publish(0);
        if let Err(p) = res {
            std::panic::resume_unwind(p);
        }
    }

    /// Register a timeout. Returns a [`TimeoutReceiver`] that resolves
    /// when the deadline fires.
    ///
    /// `submitted_at` should be the caller's `Instant::now()` — shared with
    /// the latency tracking timer to avoid a redundant clock read.
    #[inline]
    pub fn register(&self, timeout: Duration, submitted_at: Instant) -> TimeoutReceiver {
        let deadline = submitted_at + timeout;
        let shard = SHARD.with(|s| *s);
        let rx = {
            let mut inbox = lock(&self.shared.inbox[shard].0);
            let slot = inbox.free.pop().unwrap_or_else(new_slot);
            let rx = TimeoutReceiver { slot: slot.clone() };
            // Checked under the shard lock: the exiting thread sets `shutdown` before it takes
            // each shard lock for its final drain, so an entry pushed here (shutdown unset) is
            // always drained and resolved, and none is pushed once that drain may have passed.
            if self.shared.shutdown.load(Ordering::Acquire) {
                drop(inbox);
                // The watchdog is gone: resolve now so the caller takes its fallback.
                rx.slot.resolve(SLOT_DEAD);
                return rx;
            }
            inbox
                .pending
                .push(DeadlineEntry::new(deadline, slot, shard as u8));
            (rx, inbox.pending.len() == 1)
        };
        let (rx, first_in_shard) = rx;
        // Wake the thread only if it would otherwise look at the inboxes too late: after this
        // deadline, or (for the first entry of a shard) more than DRAIN_INTERVAL from now. The
        // second condition bounds how long registrations can pile up in an inbox, unrecycled,
        // while the thread sleeps towards a far deadline. It costs at most one wake-up per quiet
        // period: while traffic flows the thread looks every DRAIN_INTERVAL anyway.
        //
        // Why this cannot miss: the thread stores `next_look` before it takes each shard lock to
        // drain. If its drain of our shard came after our push, it sees the entry. Otherwise
        // its store happens-before our load (store, its unlock, our lock), so we read that value
        // or a later one. A later odd value is the thread's own next store (followed by another
        // drain). A later even value comes from another registrant, which may not have unparked
        // the thread yet (it can be descheduled right after its `fetch_min`), so we unpark the
        // thread ourselves instead of relying on it. Unpark tokens are sticky, so an unpark
        // before the thread parks is not lost either.
        let need_by = if first_in_shard {
            deadline.min(submitted_at + DRAIN_INTERVAL)
        } else {
            deadline
        };
        // Registrants write even values (see `WatchdogShared::next_look`).
        let at = self.nanos_since_epoch(need_by) & !1;
        let mut seen = self.shared.next_look.load(Ordering::Relaxed);
        if at < seen {
            seen = self.shared.next_look.fetch_min(at, Ordering::Relaxed);
            if at < seen {
                #[cfg(test)]
                self.shared.test_hold_before_unpark();
                self.shared.unpark();
                return rx;
            }
        }
        if seen & 1 == 0 {
            // Another registrant's request: its unpark may still be on its way.
            self.shared.unpark();
        }
        rx
    }

    fn nanos_since_epoch(&self, t: Instant) -> u64 {
        let nanos = t.saturating_duration_since(self.shared.epoch).as_nanos();
        nanos.min(u128::from(u64::MAX - 1)) as u64
    }

    /// Watchdog thread main loop. Returns on shutdown.
    fn run(shared: &WatchdogShared, wheel: &mut Wheel, pending: &mut pending_snapshot::Writer) {
        let mut last_sweep = Instant::now();
        let mut spare: Vec<DeadlineEntry> = Vec::new();
        // Whether the previous drain found registrations: traffic is flowing, so come back
        // within DRAIN_INTERVAL to recycle the slots of completed requests.
        let mut busy = false;
        // Entries still to inspect in the current sweep pass. While non-zero (a large resident
        // set, inspected SWEEP_BUDGET entries at a time) the thread comes back every
        // SWEEP_INTERVAL to continue the pass, even when traffic has stopped, so cancelled
        // entries do not stay resident until the next registration or a far deadline. Never
        // more than `wheel.count`: entries that fire mid-pass leave without being inspected.
        let mut sweep_left = 0usize;

        loop {
            if shared.shutdown.load(Ordering::SeqCst) {
                return;
            }
            shared.wakeups.fetch_add(1, Ordering::Relaxed);

            // Fire what is already due before draining, so a large registration burst does not
            // delay due timeouts by the time the drain takes.
            let woke_at = Instant::now();
            let _fired = wheel.fire_due(woke_at);
            // Sweep steps are timed from wake-ups, not from the end of an iteration's work, so
            // a step SWEEP_INTERVAL after the last one is due at the matching DRAIN_INTERVAL
            // wake-up under traffic instead of costing another short park.
            let sweep_due = woke_at.duration_since(last_sweep) >= SWEEP_INTERVAL;

            // Publish the latest time we will look at the inboxes next, BEFORE draining them
            // (see `register()`). We never sleep past it; registrants with an earlier deadline
            // lower it and wake us.
            let elapsed = woke_at.saturating_duration_since(wheel.epoch);
            let mut look = wheel.next_boundary();
            if busy {
                look = min_opt(look, Some(elapsed + DRAIN_INTERVAL));
            }
            // Whether the look below is earlier only because of an unfinished sweep pass.
            let mut look_for_sweep = false;
            if sweep_left > 0 {
                // An unfinished pass: its next step. If that step is due, this iteration runs
                // it, and the step after it is one SWEEP_INTERVAL from now; promising the due
                // (past) step instead would skip the park and cost a second iteration.
                let step = if sweep_due {
                    elapsed + SWEEP_INTERVAL
                } else {
                    next_sweep(last_sweep, wheel.epoch)
                };
                look_for_sweep = look.is_none_or(|l| step < l);
                look = min_opt(look, Some(step));
            }
            // Odd: the thread's own promise (see `WatchdogShared::next_look`). Rounding up by
            // 1 ns only makes registrants wake the thread slightly more eagerly.
            shared.next_look.store(
                look.map_or(u64::MAX, |d| duration_nanos(d) | 1),
                Ordering::Relaxed,
            );

            // Drain new registrations; entries whose command already completed are dropped
            // here without being indexed or counted.
            busy = false;
            for shard in shared.inbox.iter() {
                {
                    let mut guard = lock(&shard.0);
                    if guard.pending.is_empty() {
                        continue;
                    }
                    std::mem::swap(&mut guard.pending, &mut spare);
                }
                busy = true;
                for e in spare.drain(..) {
                    #[cfg(test)]
                    if shared.panic_in_drain.load(Ordering::Relaxed) {
                        panic!("test: injected watchdog panic mid-drain");
                    }
                    if e.slot().is_cancelled() {
                        retire(&mut wheel.recycle, e);
                    } else {
                        wheel.insert(e);
                    }
                }
                // `spare` is swapped into the next non-empty shard. Do not let one burst's
                // buffer circulate between the shards for the life of the process.
                if spare.capacity() > INBOX_KEEP_CAPACITY {
                    spare = Vec::new();
                }
            }

            #[cfg(test)]
            if _fired > 0
                && wheel.count == 0
                && shared
                    .hold_after_drain
                    .compare_exchange(
                        HOOK_ARMED,
                        HOOK_HOLDING,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                let held = Instant::now();
                while shared.hold_after_drain.load(Ordering::Acquire) != HOOK_RELEASED
                    && held.elapsed() < Duration::from_secs(5)
                {
                    std::thread::yield_now();
                }
            }

            // Fire all expired deadlines (including newly drained, already-due ones).
            let now = Instant::now();
            wheel.fire_due(now);

            // Periodic cleanup of entries whose receivers were dropped (command completed),
            // bounded per step by SWEEP_BUDGET.
            if sweep_due {
                if sweep_left == 0 {
                    // A new pass covers the entries resident now.
                    sweep_left = wheel.count;
                }
                let inspected = wheel.sweep_cancelled(SWEEP_BUDGET);
                // The entries the pass has not inspected yet are all still in the wheel; the
                // cap drops those that fired meanwhile (and ends the pass on an empty wheel).
                sweep_left = sweep_left.saturating_sub(inspected).min(wheel.count);
                last_sweep = woke_at;
            }

            // Hand retired slots back to the shards that allocated them.
            wheel.flush_recycled(shared);

            // Only this worker can publish to this instance's snapshot.
            pending.publish(wheel.count);

            // The pass ended in this step, but the look promised its next step. Sleeping to
            // that promise would wake us only to start a new pass over the same resident
            // entries, and so on for as long as they stay. Go round instead, to publish a look
            // without it before draining again (we never sleep past a published look).
            if look_for_sweep && sweep_left == 0 {
                continue;
            }

            // Sleep to the earliest of: the published look (never later), the next due bucket
            // (drained entries may have added an earlier one), and, while traffic flows, one
            // DRAIN_INTERVAL from now; and, while a sweep pass is unfinished, its next step
            // (one SWEEP_INTERVAL after this wake-up if this iteration ran a step, which is
            // what the look promised).
            let mut wake = min_opt(look, wheel.next_boundary());
            if busy {
                wake = min_opt(wake, Some(elapsed + DRAIN_INTERVAL));
            }
            if sweep_left > 0 {
                wake = min_opt(wake, Some(next_sweep(last_sweep, wheel.epoch)));
            }
            match wake {
                Some(at) => {
                    let sleep =
                        at.saturating_sub(Instant::now().saturating_duration_since(wheel.epoch));
                    if !sleep.is_zero() {
                        std::thread::park_timeout(sleep);
                    }
                }
                // Nothing outstanding and `next_look` is u64::MAX: park until a registration
                // (or shutdown) unparks us.
                None => std::thread::park(),
            }
        }
    }
}

fn min_opt(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Offset from `epoch` of the next sweep step after one at `last_sweep`.
fn next_sweep(last_sweep: Instant, epoch: Instant) -> Duration {
    last_sweep.saturating_duration_since(epoch) + SWEEP_INTERVAL
}

fn duration_nanos(d: Duration) -> u64 {
    d.as_nanos().min(u128::from(u64::MAX - 1)) as u64
}

/// One bucket of [`Wheel::sweep_cancelled`]: retire its cancelled entries and note it in
/// `emptied` if none remain. Returns the number of entries inspected.
fn sweep_bucket(
    recycle: &mut [Vec<Arc<TimerSlot>>],
    count: &mut usize,
    emptied: &mut Vec<u64>,
    tick: u64,
    entries: &mut Vec<DeadlineEntry>,
) -> usize {
    let inspected = entries.len();
    let mut i = 0;
    while i < entries.len() {
        if entries[i].slot().is_cancelled() {
            retire(recycle, entries.swap_remove(i));
            *count -= 1;
        } else {
            i += 1;
        }
    }
    if entries.is_empty() {
        emptied.push(tick);
    }
    inspected
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Coarse deadline buckets: one `Vec` per tick that has deadlines, keyed by tick number since
/// `epoch`. A deadline goes into the bucket of the first tick boundary at or after it, so firing a
/// bucket at its boundary never fires a deadline early.
struct Wheel {
    epoch: Instant,
    buckets: BTreeMap<u64, Vec<DeadlineEntry>>,
    /// Entries resident in `buckets` (same semantics as the old `local_count`: registered and
    /// not yet fired or swept).
    count: usize,
    /// Retired slots per shard, waiting to be returned to that shard's pool.
    recycle: Vec<Vec<Arc<TimerSlot>>>,
    /// First bucket the next budgeted sweep pass inspects.
    sweep_cursor: u64,
    /// Scratch list of buckets a sweep pass emptied.
    emptied: Vec<u64>,
}

impl Default for Wheel {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl Wheel {
    fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            buckets: BTreeMap::new(),
            count: 0,
            recycle: (0..INBOX_SHARDS).map(|_| Vec::new()).collect(),
            sweep_cursor: 0,
            emptied: Vec::new(),
        }
    }

    /// Bucket of `deadline`: the first tick boundary at or after it (rounds up, so never early).
    /// A deadline at or before `epoch` has already passed and goes into tick 0.
    fn tick_of(&self, deadline: Instant) -> u64 {
        let nanos = deadline.saturating_duration_since(self.epoch).as_nanos();
        nanos
            .div_ceil(WATCHDOG_TICK.as_nanos())
            .min(u64::MAX as u128) as u64
    }

    /// Offset of `tick`'s boundary from `epoch`. Kept as a `Duration` (not an `Instant`) so even
    /// the longest blocking-command timeouts (up to `u32::MAX` seconds) neither overflow nor get
    /// clamped to an earlier boundary.
    fn tick_offset(tick: u64) -> Duration {
        let tick_nanos = WATCHDOG_TICK.as_nanos() as u64;
        let nanos = u128::from(tick) * u128::from(tick_nanos);
        Duration::new(
            (nanos / 1_000_000_000).min(u128::from(u64::MAX)) as u64,
            (nanos % 1_000_000_000) as u32,
        )
    }

    fn insert(&mut self, e: DeadlineEntry) {
        let tick = self.tick_of(e.deadline);
        self.buckets.entry(tick).or_default().push(e);
        self.count += 1;
    }

    /// Fire every bucket that is due at `now`. Returns the number of entries taken out.
    fn fire_due(&mut self, now: Instant) -> usize {
        let elapsed = now.saturating_duration_since(self.epoch);
        let mut taken = 0;
        while let Some(first) = self.buckets.keys().next().copied() {
            if Self::tick_offset(first) > elapsed {
                break;
            }
            let entries = self.buckets.remove(&first).unwrap_or_default();
            self.count -= entries.len();
            taken += entries.len();
            for e in entries {
                // Cancelled slots are skipped inside `resolve`.
                e.slot().resolve(SLOT_FIRED);
                retire(&mut self.recycle, e);
            }
        }
        taken
    }

    /// Remove entries whose receiver is gone, inspecting about `budget` entries per call
    /// (whole buckets, starting at `sweep_cursor` and wrapping around). Returns the number of
    /// entries inspected.
    fn sweep_cancelled(&mut self, budget: usize) -> usize {
        let Wheel {
            buckets,
            count,
            recycle,
            sweep_cursor,
            emptied,
            ..
        } = self;
        let mut inspected = 0;
        let start = *sweep_cursor;
        // Resume at the cursor; wrap to the start once the end is reached. A full wrap leaves
        // the cursor at 0.
        let mut next = None;
        for (&tick, entries) in buckets.range_mut(start..) {
            if inspected >= budget {
                next = Some(tick);
                break;
            }
            inspected += sweep_bucket(recycle, count, emptied, tick, entries);
        }
        if next.is_none() {
            for (&tick, entries) in buckets.range_mut(..start) {
                if inspected >= budget {
                    next = Some(tick);
                    break;
                }
                inspected += sweep_bucket(recycle, count, emptied, tick, entries);
            }
        }
        *sweep_cursor = next.unwrap_or(0);
        for tick in emptied.drain(..) {
            buckets.remove(&tick);
        }
        inspected
    }

    fn flush_recycled(&mut self, shared: &WatchdogShared) {
        for (i, slots) in self.recycle.iter_mut().enumerate() {
            if slots.is_empty() {
                continue;
            }
            let mut g = lock(&shared.inbox[i].0);
            let room = FREE_CAP.saturating_sub(g.free.len());
            let n = room.min(slots.len());
            g.free.extend(slots.drain(..n));
            drop(g);
            // Pools full: free the surplus here (bounded memory over perfect locality).
            slots.clear();
        }
    }

    /// Offset from `epoch` of the earliest non-empty bucket's boundary, or `None` when no
    /// deadline is outstanding.
    fn next_boundary(&self) -> Option<Duration> {
        self.buckets.keys().next().map(|t| Self::tick_offset(*t))
    }

    /// Time from `now` until the earliest non-empty bucket is due (zero if already due), or
    /// `None` when no deadline is outstanding.
    #[cfg(test)]
    fn time_to_next(&self, now: Instant) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.epoch);
        self.next_boundary().map(|b| b.saturating_sub(elapsed))
    }

    /// Drop every entry: each one resolves its receiver to `Err(RecvError)`.
    fn kill_all(&mut self) {
        drop(std::mem::take(&mut self.buckets));
        self.count = 0;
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
        let rx = watchdog.register(Duration::from_millis(50), Instant::now());
        let slot = rx.slot.clone();
        drop(rx);
        // Wait for the watchdog to drain and retire the entry (bounded polling, not a fixed
        // sleep, so a loaded host cannot make this flaky), then stay past the 50 ms deadline
        // so a wrongly resident entry would have fired.
        let start = Instant::now();
        while Arc::strong_count(&slot) != 1 {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "watchdog still holds the entry"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if let Some(rest) = Duration::from_millis(100).checked_sub(start.elapsed()) {
            tokio::time::sleep(rest).await;
        }
        // Well past the deadline: the watchdog released its reference (the entry was retired,
        // not left resident), counts nothing, and left the slot CANCELLED. The slot cannot be
        // pooled while this test holds it, so it is not reset either.
        assert_eq!(
            Arc::strong_count(&slot),
            1,
            "watchdog still holds the entry"
        );
        assert_eq!(watchdog.pending.load(), 0);
        assert_eq!(slot.state.load(Ordering::Acquire), SLOT_CANCELLED);
    }

    // ── Sharded inbox, tick buckets, wake policy ────────────────────────

    /// Never early; the upper bound has 50 ms of CI slack, so this cannot check the one-tick
    /// lateness bound itself (see `bucket_boundary_is_never_early_and_less_than_one_tick_late`
    /// for the deterministic rounding check).
    #[tokio::test]
    async fn never_fires_early_and_is_not_grossly_late() {
        let watchdog = TimeoutWatchdog::start();
        for ms in [1u64, 3, 7, 20] {
            let start = Instant::now();
            let rx = watchdog.register(Duration::from_millis(ms), start);
            rx.await.unwrap();
            let el = start.elapsed();
            assert!(
                el >= Duration::from_millis(ms),
                "fired early: {el:?} < {ms}ms"
            );
            // One tick of rounding plus generous scheduling slack for CI.
            assert!(
                el < Duration::from_millis(ms) + WATCHDOG_TICK + Duration::from_millis(50),
                "fired too late: {el:?} for {ms}ms"
            );
        }
    }

    /// Wake-ups of `w`'s thread during `window`.
    fn wakeups_during(w: &TimeoutWatchdog, window: Duration) -> u64 {
        let before = w.shared.wakeups.load(Ordering::Relaxed);
        std::thread::sleep(window);
        w.shared.wakeups.load(Ordering::Relaxed) - before
    }

    /// Finding: one long outstanding deadline (e.g. `BLPOP q 30`) must not make the thread wake
    /// every tick for the life of the call. It should sleep until that deadline.
    #[test]
    fn long_outstanding_deadline_alone_does_not_wake_every_tick() {
        let watchdog = TimeoutWatchdog::start();
        let _blpop = watchdog.register(Duration::from_secs(30), Instant::now());
        // Measure only once the thread has drained the deadline and sleeps towards it.
        wait_until_idle_towards(&watchdog, Duration::from_secs(20));
        let wakeups = wakeups_during(&watchdog, Duration::from_millis(300));
        eprintln!("wake-ups in 300 ms with one 30 s deadline outstanding: {wakeups}");
        assert!(
            wakeups <= 3,
            "{wakeups} wake-ups in 300 ms with only a 30 s deadline outstanding"
        );
    }

    /// Waits for `rx` without spinning (the receiver is a future woken by the watchdog), and
    /// returns how late after `timeout` it fired. Panics if it resolved to Err.
    fn lateness_of(rx: TimeoutReceiver, start: Instant, timeout: Duration) -> Duration {
        futures::executor::block_on(rx).expect("watchdog alive");
        let fired_at = start.elapsed();
        assert!(fired_at >= timeout, "early: {fired_at:?} < {timeout:?}");
        fired_at - timeout
    }

    /// While only a long deadline is outstanding (the thread sleeps towards it), a new short
    /// registration must still be served on time: the registrant wakes the thread.
    #[test]
    fn short_registration_is_served_while_only_a_long_deadline_sleeps() {
        let watchdog = TimeoutWatchdog::start();
        let _long = watchdog.register(Duration::from_secs(30), Instant::now());
        let mut lateness = Vec::new();
        for ms in [1u64, 2, 3, 5, 8, 13].repeat(4) {
            // Wait until the thread is back to sleeping towards the 30 s deadline.
            wait_until_idle_towards(&watchdog, Duration::from_secs(20));
            let timeout = Duration::from_millis(ms);
            let start = Instant::now();
            let late = lateness_of(watchdog.register(timeout, start), start, timeout);
            // Without the registrant's wake-up it would fire only with the 30 s deadline.
            assert!(late < Duration::from_secs(1), "{ms} ms fired {late:?} late");
            lateness.push(late);
        }
        lateness.sort();
        let median = lateness[lateness.len() / 2];
        eprintln!(
            "lateness of short registrations while a 30 s deadline sleeps: min {:?} median {median:?} max {:?}",
            lateness[0],
            lateness[lateness.len() - 1]
        );
        // One tick of bucket rounding plus wake-up latency (the watchdog's and this thread's).
        // The median ignores the odd scheduling stall of a loaded CI host.
        assert!(
            median < WATCHDOG_TICK + Duration::from_millis(2),
            "median lateness {median:?}: {lateness:?}"
        );
    }

    /// Pins the handshake's ordering: the thread must publish `next_look` BEFORE it drains.
    ///
    /// A (1 ms) and B (3 ms) are drained together; the iteration that fires A then publishes
    /// B's boundary. The thread is held right after the drain of the iteration that fires B, and
    /// C is registered then, so that drain cannot have seen C and only the published value
    /// decides whether C's registrant wakes the thread. Correctly published (before the drain),
    /// it is `u64::MAX` (nothing left, so the thread is about to park) and the registrant wakes
    /// it. Published after the drain, the registrant would still read B's past boundary, skip
    /// the wake-up, and the thread would park with no timeout: C would never be served.
    #[test]
    fn registration_right_after_a_drain_is_served_on_time() {
        let watchdog = TimeoutWatchdog::start();
        let hook = &watchdog.shared.hold_after_drain;
        let wait = |mut rx: TimeoutReceiver, start: Instant, what: &str| {
            loop {
                match rx.try_recv() {
                    Ok(()) => return start.elapsed(),
                    Err(TryRecvError::Closed) => panic!("watchdog died"),
                    Err(TryRecvError::Empty) => {
                        assert!(
                            start.elapsed() < Duration::from_secs(2),
                            "{what} was never served (lost wake-up)"
                        );
                        std::thread::yield_now();
                    }
                }
            }
        };
        let (mut rounds, mut attempts) = (0, 0);
        while rounds < 5 {
            attempts += 1;
            assert!(
                attempts <= 25,
                "the hook was reached in only {rounds} of 25 attempts"
            );
            hook.store(0, Ordering::Release);
            std::thread::sleep(DRAIN_INTERVAL * 3);
            let t0 = Instant::now();
            let a = watchdog.register(Duration::from_millis(1), t0);
            let b = watchdog.register(Duration::from_millis(3), t0);
            wait(a, t0, "A");
            // The hook holds the iteration that fires B, the last outstanding deadline, if B is
            // fired before that iteration's drain (the usual case: the thread sleeps until B is
            // due). A wake-up just before B's boundary fires it after the drain instead and the
            // hook is never reached; that attempt is skipped.
            hook.store(HOOK_ARMED, Ordering::Release);
            while hook.load(Ordering::Acquire) != HOOK_HOLDING
                && t0.elapsed() < Duration::from_millis(200)
            {
                std::thread::yield_now();
            }
            if hook
                .compare_exchange(HOOK_ARMED, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                wait(b, t0, "B");
                continue;
            }
            assert_eq!(hook.load(Ordering::Acquire), HOOK_HOLDING);
            let round = rounds;
            rounds += 1;
            let timeout = Duration::from_millis(2);
            let start = Instant::now();
            let c = watchdog.register(timeout, start);
            hook.store(HOOK_RELEASED, Ordering::Release);
            let fired_at = wait(c, start, "C");
            assert!(fired_at >= timeout, "early: {fired_at:?}");
            assert!(
                fired_at < timeout + WATCHDOG_TICK + Duration::from_millis(5),
                "round {round}: C served at {fired_at:?}"
            );
            wait(b, t0, "B");
        }
    }

    /// Registrations racing the thread's publish/drain window. Each new registration is made
    /// right after the previous one fired, i.e. while the thread is in the iteration that fired
    /// it (fire, publish `next_look`, drain, park), with a varying delay to sweep that window.
    /// The thread has nothing else outstanding, so a lost wake-up (for example with `next_look`
    /// published after the drain instead of before it) leaves the registration served up to
    /// DRAIN_INTERVAL late, or never if the thread parks without a timeout. This is a
    /// probabilistic complement to `registration_right_after_a_drain_is_served_on_time`, which
    /// pins that ordering. Other tests run beside this one and a loaded host delays wake-ups by
    /// several ms, so it fails any registration that is never served but counts as late only
    /// those served more than DRAIN_INTERVAL late, which a lost wake-up does not explain.
    #[test]
    fn registrations_racing_the_drain_are_not_lost() {
        let watchdog = TimeoutWatchdog::start();
        let timeout = Duration::from_micros(500);
        let late_after = timeout + DRAIN_INTERVAL + WATCHDOG_TICK + Duration::from_millis(5);
        let mut start = Instant::now();
        let mut rx = watchdog.register(timeout, start);
        let mut late = 0;
        const N: u32 = 1500;
        for i in 0..N {
            loop {
                match rx.try_recv() {
                    Ok(()) => break,
                    Err(TryRecvError::Closed) => panic!("watchdog died"),
                    Err(TryRecvError::Empty) => assert!(
                        start.elapsed() < Duration::from_secs(2),
                        "iteration {i}: registration was never served"
                    ),
                }
            }
            if start.elapsed() > late_after {
                late += 1;
            }
            // 0 to ~7 us after the fire was observed.
            let delay = Duration::from_nanos(u64::from(i % 8) * 1_000);
            let t = Instant::now();
            while t.elapsed() < delay {
                std::hint::spin_loop();
            }
            start = Instant::now();
            rx = watchdog.register(timeout, start);
        }
        assert!(
            late <= N / 50,
            "{late} of {N} registrations served after {late_after:?}"
        );
    }

    /// Waits until `w`'s thread is parked with nothing outstanding: `next_look` is `u64::MAX`
    /// and it no longer wakes up.
    fn wait_until_parked(w: &TimeoutWatchdog) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let before = w.shared.wakeups.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(20));
            if w.shared.next_look.load(Ordering::Relaxed) == u64::MAX
                && w.shared.wakeups.load(Ordering::Relaxed) == before
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "watchdog thread never parked idle"
            );
        }
    }

    /// A registrant must not rely on a wake-up another registrant has not sent yet.
    ///
    /// The thread is parked with nothing outstanding. A lowers `next_look` and is then held
    /// right before its unpark (as if descheduled there). B registers a short deadline whose
    /// look is later than A's, so B sees A's lower value. If B trusted it and skipped its own
    /// unpark, the parked thread would serve B only once A runs again (here: never, until the
    /// test releases A).
    #[test]
    fn registration_does_not_rely_on_a_pending_unpark_of_another_registrant() {
        let watchdog = TimeoutWatchdog::start();
        wait_until_parked(&watchdog);
        let hook = &watchdog.shared.hold_before_unpark;
        hook.store(HOOK_ARMED, Ordering::Release);
        let w = watchdog.clone();
        let a = std::thread::spawn(move || w.register(Duration::from_secs(30), Instant::now()));
        let held = Instant::now();
        while hook.load(Ordering::Acquire) != HOOK_HOLDING {
            assert!(
                held.elapsed() < Duration::from_secs(2),
                "registrant A never reached the hook"
            );
            std::thread::yield_now();
        }
        let lowered = watchdog.shared.next_look.load(Ordering::Relaxed);
        assert_eq!(lowered & 1, 0, "A's request must be even, got {lowered}");

        let timeout = Duration::from_millis(20);
        let start = Instant::now();
        let mut b = watchdog.register(timeout, start);
        let served = loop {
            match b.try_recv() {
                Ok(()) => break Some(start.elapsed()),
                Err(TryRecvError::Closed) => panic!("watchdog died"),
                Err(TryRecvError::Empty) if start.elapsed() > Duration::from_secs(1) => {
                    break None;
                }
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_micros(200)),
            }
        };
        hook.store(HOOK_RELEASED, Ordering::Release);
        drop(a.join().unwrap());
        let served = served.expect("B was served only after A's unpark (lost wake-up)");
        assert!(served >= timeout, "early: {served:?}");
        assert!(
            served < timeout + WATCHDOG_TICK + Duration::from_millis(50),
            "B served {served:?} after registering"
        );
    }

    /// The wake handshake under concurrency: several threads register short deadlines at
    /// varied gaps (some longer than DRAIN_INTERVAL, so the thread also goes back to sleeping
    /// towards a far deadline in between). Every registration must be served, and almost all
    /// within one tick plus a few ms; a lost wake-up costs up to DRAIN_INTERVAL (traffic) or
    /// up to the far deadline (quiet).
    #[test]
    fn wake_handshake_stress_loses_no_registration() {
        let watchdog = TimeoutWatchdog::start();
        let _far = watchdog.register(Duration::from_secs(30), Instant::now());
        const PER_THREAD: u64 = 200;
        let threads: Vec<_> = (0..4u64)
            .map(|t| {
                let w = watchdog.clone();
                std::thread::spawn(move || {
                    let mut late = 0;
                    for i in 0..PER_THREAD {
                        let gap = if (i + t) % 10 == 0 {
                            DRAIN_INTERVAL + Duration::from_millis(5)
                        } else {
                            Duration::from_micros((i * 37 + t * 101) % 1500)
                        };
                        std::thread::sleep(gap);
                        let timeout = Duration::from_micros(200 + (i % 7) * 300);
                        let start = Instant::now();
                        let l = lateness_of(w.register(timeout, start), start, timeout);
                        assert!(
                            l < Duration::from_secs(2),
                            "thread {t} iteration {i}: served {l:?} late"
                        );
                        if l > WATCHDOG_TICK + Duration::from_millis(5) {
                            late += 1;
                        }
                    }
                    late
                })
            })
            .collect();
        let late: u64 = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(
            late <= 4 * PER_THREAD / 50,
            "{late} of {} registrations served more than 1 tick + 5 ms late",
            4 * PER_THREAD
        );
    }

    /// An isolated request on an idle client: its registration wakes the parked thread, which
    /// then needs only a follow-up drain and (if its entry was not swept by then) its deadline.
    #[test]
    fn isolated_request_costs_few_wakeups() {
        let watchdog = TimeoutWatchdog::start();
        wait_until_parked(&watchdog);
        let before = watchdog.shared.wakeups.load(Ordering::Relaxed);
        let rx = watchdog.register(Duration::from_millis(250), Instant::now());
        std::thread::sleep(Duration::from_millis(1));
        drop(rx);
        std::thread::sleep(Duration::from_millis(400));
        let wakeups = watchdog.shared.wakeups.load(Ordering::Relaxed) - before;
        eprintln!("wake-ups for one isolated request: {wakeups}");
        assert!(wakeups <= 4, "{wakeups} wake-ups for one isolated request");
    }

    /// A registration burst must not leave its inbox buffer allocated for the life of the
    /// process (it would otherwise circulate between the shards through the drain's swap).
    #[test]
    fn burst_inbox_buffer_is_not_retained() {
        let watchdog = TimeoutWatchdog::start();
        let wait_pending = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while watchdog.pending.load() < n {
                assert!(Instant::now() < deadline, "never drained {n}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // Each new thread gets the next shard: the burst lands in one shard, the single later
        // registration in another, which the drain would hand the burst-sized buffer to.
        let register_from_new_thread = |n: usize| {
            let w = watchdog.clone();
            std::thread::spawn(move || {
                (0..n)
                    .map(|_| w.register(Duration::from_secs(60), Instant::now()))
                    .collect::<Vec<_>>()
            })
            .join()
            .unwrap()
        };
        let _burst = register_from_new_thread(20_000);
        wait_pending(20_000);
        let _one = register_from_new_thread(1);
        wait_pending(20_001);
        for s in watchdog.shared.inbox.iter() {
            let cap = lock(&s.0).pending.capacity();
            assert!(
                cap <= INBOX_KEEP_CAPACITY,
                "shard kept a {cap}-entry buffer"
            );
        }
    }

    /// Steady traffic of requests that complete well before their deadline must not keep the
    /// thread at one wake-up per tick either.
    #[test]
    fn steady_completed_traffic_does_not_wake_every_tick() {
        let watchdog = TimeoutWatchdog::start();
        let w = watchdog.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let traffic = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                // A request with a 250 ms timeout that completes in ~100 us.
                let rx = w.register(Duration::from_millis(250), Instant::now());
                std::thread::sleep(Duration::from_micros(100));
                drop(rx);
            }
        });
        // Let the traffic reach its steady state (no worker state to wait for: it never idles).
        std::thread::sleep(Duration::from_millis(50));
        let wakeups = wakeups_during(&watchdog, Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        traffic.join().unwrap();
        eprintln!("wake-ups in 300 ms of steady completed traffic: {wakeups}");
        assert!(
            wakeups <= 100,
            "{wakeups} wake-ups in 300 ms of steady traffic (one per tick would be ~300)"
        );
    }

    /// A wheel with `n` entries spread over `n / per_tick` buckets starting 250 ms out; the
    /// returned slots keep every receiver side alive (no entry is cancelled).
    fn wheel_with_live_entries(n: usize, per_tick: usize) -> (Wheel, Vec<Arc<TimerSlot>>) {
        let mut wheel = Wheel::default();
        let mut slots = Vec::with_capacity(n);
        for i in 0..n {
            let slot = new_slot();
            slots.push(slot.clone());
            let at = Duration::from_millis(250) + WATCHDOG_TICK * (i / per_tick) as u32;
            wheel.insert(DeadlineEntry::new(wheel.epoch + at, slot, 0));
        }
        (wheel, slots)
    }

    /// Finding: a sweep pass must not cost O(resident entries). Each pass inspects about
    /// SWEEP_BUDGET entries, and successive passes still reach every bucket.
    #[test]
    fn sweep_is_budgeted_and_eventually_covers_every_entry() {
        const N: usize = 5 * SWEEP_BUDGET;
        let (mut wheel, mut slots) = wheel_with_live_entries(N, 10);
        for _ in 0..10 {
            let inspected = wheel.sweep_cancelled(SWEEP_BUDGET);
            // Whole buckets (10 entries each) are inspected, so at most one bucket over.
            assert!(
                inspected <= SWEEP_BUDGET + 10,
                "one pass inspected {inspected} of {N} resident entries"
            );
        }
        assert_eq!(wheel.count, N, "nothing is cancelled, nothing may be swept");

        // Cancel everything (the receiver sides go away): a few budgeted passes must remove
        // all of it, whichever bucket the cursor stopped at.
        for s in &slots {
            s.state.store(SLOT_CANCELLED, Ordering::Release);
        }
        slots.clear();
        let mut passes = 0;
        while wheel.count > 0 {
            wheel.sweep_cancelled(SWEEP_BUDGET);
            passes += 1;
            assert!(
                passes <= N / SWEEP_BUDGET + 2,
                "sweep does not make progress"
            );
        }
        assert!(wheel.buckets.is_empty(), "emptied buckets must be removed");
        assert_eq!(
            wheel.recycle[0].len(),
            N,
            "swept slots must be queued for their pool"
        );
    }

    /// Cost report for one sweep pass over a large resident set with a cold cache (run with
    /// `--ignored --nocapture`, in release). Not a pass/fail test.
    #[test]
    #[ignore]
    fn sweep_cost_report() {
        for n in [10_000usize, 100_000] {
            let (mut wheel, slots) = wheel_with_live_entries(n, 25);
            let mut flush = vec![0u8; 64 << 20];
            let mut total = Duration::ZERO;
            for r in 0..20u8 {
                for b in flush.iter_mut().step_by(64) {
                    *b = b.wrapping_add(r);
                }
                let start = Instant::now();
                std::hint::black_box(wheel.sweep_cancelled(SWEEP_BUDGET));
                total += start.elapsed();
            }
            eprintln!(
                "cold budgeted sweep pass, {n} live entries: {:?}",
                total / 20
            );
            std::hint::black_box((&flush, &slots));
        }
    }

    #[tokio::test]
    async fn idle_thread_is_woken_by_registration() {
        let watchdog = TimeoutWatchdog::start();
        // Let the thread go fully idle: no deadlines -> parked without a timeout, which it
        // publishes as next_look = u64::MAX. Confirm it really parked (no further wake-ups).
        wait_until_parked(&watchdog);
        let start = Instant::now();
        let rx = watchdog.register(Duration::from_millis(10), start);
        let r = tokio::time::timeout(Duration::from_millis(500), rx).await;
        assert_eq!(
            r,
            Ok(Ok(())),
            "parked watchdog must be unparked by register() and fire"
        );
        assert!(start.elapsed() >= Duration::from_millis(10));
    }

    #[test]
    fn register_after_thread_exit_resolves_err_without_queueing() {
        // Panic/exit path: once the thread has done its final drain, a registration must resolve
        // to Err immediately and must not leave an entry nobody will ever drain.
        let (watchdog, shared, writer) = TimeoutWatchdog::prepare();
        let worker = std::thread::spawn(move || TimeoutWatchdog::run_worker(shared, writer));
        let _ = watchdog.shared.thread.set(worker.thread().clone());
        watchdog.shared.shutdown.store(true, Ordering::SeqCst);
        watchdog.shared.unpark();
        // The thread has really exited (final drain done) before anything registers.
        join_worker(worker);
        for _ in 0..100 {
            let rx = watchdog.register(Duration::from_secs(60), Instant::now());
            assert_eq!(futures::executor::block_on(rx), Err(RecvError));
        }
        assert!(
            watchdog
                .shared
                .inbox
                .iter()
                .all(|s| lock(&s.0).pending.is_empty()),
            "registrations after exit must not accumulate"
        );
    }

    #[tokio::test]
    async fn dropping_last_handle_resolves_pending_to_err() {
        // Old design: dropping the last mpsc sender disconnected the thread, which dropped
        // every oneshot sender -> receivers got Err(RecvError). Keep that contract.
        let watchdog = TimeoutWatchdog::start();
        let rx = watchdog.register(Duration::from_secs(60), Instant::now());
        drop(watchdog);
        let r = tokio::time::timeout(Duration::from_millis(500), rx).await;
        assert_eq!(r.expect("must resolve promptly"), Err(RecvError));
    }

    #[test]
    fn try_recv_reports_fired() {
        let watchdog = TimeoutWatchdog::start();
        // Pending: a deadline no scheduling delay of this test can reach.
        let mut pending = watchdog.register(Duration::from_secs(60), Instant::now());
        assert_eq!(pending.try_recv(), Err(TryRecvError::Empty));
        // Fired: poll until the watchdog fires it (bounded), never seeing it closed.
        let start = Instant::now();
        let mut rx = watchdog.register(Duration::from_millis(5), start);
        loop {
            match rx.try_recv() {
                Ok(()) => break,
                Err(TryRecvError::Closed) => panic!("watchdog died"),
                Err(TryRecvError::Empty) => {
                    assert!(start.elapsed() < Duration::from_secs(2), "never fired");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        assert!(start.elapsed() >= Duration::from_millis(5));
        assert_eq!(rx.try_recv(), Ok(()), "a fired receiver stays fired");
        assert_eq!(pending.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn bucket_boundary_is_never_early_and_less_than_one_tick_late() {
        // Deterministic check of the rounding the timing tests above can only sample:
        // boundary(tick_of(d)) is in [d, d + WATCHDOG_TICK).
        let wheel = Wheel::default();
        let tick = WATCHDOG_TICK.as_nanos() as u64;
        for offset_ns in [
            0,
            1,
            tick - 1,
            tick,
            tick + 1,
            7 * tick + tick / 2,
            250_000_000,
            250_000_001,
        ] {
            let offset = Duration::from_nanos(offset_ns);
            let boundary = Wheel::tick_offset(wheel.tick_of(wheel.epoch + offset));
            assert!(boundary >= offset, "early: {boundary:?} < {offset:?}");
            assert!(
                boundary < offset + WATCHDOG_TICK,
                "a full tick late or more: {boundary:?} for {offset:?}"
            );
        }
    }

    #[test]
    fn long_blocking_timeouts_are_not_clamped_early() {
        // Blocking commands may carry timeouts up to u32::MAX seconds (#6978). Their bucket
        // boundary must not be clamped below the deadline, which would fire them early.
        let mut wheel = Wheel::default();
        let far = Duration::from_secs(u32::MAX as u64);
        let boundary = Wheel::tick_offset(wheel.tick_of(wheel.epoch + far));
        assert!(boundary >= far, "clamped early: {boundary:?} < {far:?}");
        assert!(boundary < far + WATCHDOG_TICK);

        let slot = new_slot();
        wheel.insert(DeadlineEntry::new(wheel.epoch + far, slot.clone(), 0));
        // Days later (well past any u32-millisecond clamp of ~49.7 days) it is still pending.
        wheel.fire_due(wheel.epoch + Duration::from_secs(60 * 24 * 3600));
        assert_eq!(slot.state.load(Ordering::Acquire), SLOT_PENDING);
        assert!(wheel.time_to_next(wheel.epoch).is_some_and(|d| d >= far));
        wheel.fire_due(wheel.epoch + far + WATCHDOG_TICK);
        assert_eq!(slot.state.load(Ordering::Acquire), SLOT_FIRED);
    }

    /// Child exit code: the watchdog thread spawned in the child never started its loop. On
    /// older glibc (e.g. 2.26), a fork() that lands while another parent thread holds the
    /// dynamic loader lock (every new thread takes it briefly to register its TLS destructors)
    /// leaves that lock held in the child, and any thread spawned there blocks at startup. The
    /// lib tests spawn threads constantly in parallel, so this hazard is real here; it is not
    /// what these tests examine (it affects every post-fork thread spawn, including the
    /// child's fresh watchdog), so the fork is retried on this code only.
    #[cfg(unix)]
    const CHILD_THREAD_NEVER_STARTED: i32 = 7;

    /// In a forked child: wait for `rx` (registered at `start` for 20 ms on `instance`) and
    /// return the child's exit code: 0 fired on time, 2 early, 3 closed, 4 never fired,
    /// [`CHILD_THREAD_NEVER_STARTED`].
    #[cfg(unix)]
    fn child_wait(mut rx: TimeoutReceiver, start: Instant, instance: &TimeoutWatchdog) -> i32 {
        loop {
            match rx.try_recv() {
                Ok(()) if start.elapsed() >= Duration::from_millis(20) => return 0,
                Ok(()) => return 2,
                Err(TryRecvError::Closed) => return 3,
                Err(TryRecvError::Empty) if start.elapsed() > Duration::from_secs(5) => {
                    return if instance.shared.wakeups.load(Ordering::Relaxed) == 0 {
                        CHILD_THREAD_NEVER_STARTED
                    } else {
                        4
                    };
                }
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// Fork while holding every inbox lock of the current global watchdog (in the child these
    /// locks are never released, exactly like a mutex some other parent thread held at fork
    /// time), run `child` in the child and return its exit code. The child has a 10 s
    /// `alarm`, so a hang fails the test instead of hanging it. Retries the fork when the
    /// child reports [`CHILD_THREAD_NEVER_STARTED`].
    #[cfg(unix)]
    fn fork_with_inherited_locks_held(child: impl Fn(&'static TimeoutWatchdog) -> i32) -> i32 {
        let mut code = CHILD_THREAD_NEVER_STARTED;
        for _attempt in 0..3 {
            let old = TimeoutWatchdog::global();
            let guards: Vec<_> = old.shared.inbox.iter().map(|s| lock(&s.0)).collect();
            // SAFETY: the child only spawns a thread, allocates and calls `_exit`, matching what
            // the production post-fork paths do.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                // SAFETY: async-signal-safe libc call.
                unsafe { libc::alarm(10) };
                let code = child(old);
                // SAFETY: terminate the forked child without running the parent's harness.
                unsafe { libc::_exit(code) };
            }
            drop(guards);
            let mut status = 0;
            // SAFETY: `pid` is our child.
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            assert_eq!(waited, pid);
            assert!(
                libc::WIFEXITED(status),
                "child did not exit (hung on an inherited lock?): {status}"
            );
            code = libc::WEXITSTATUS(status);
            if code != CHILD_THREAD_NEVER_STARTED {
                return code;
            }
            eprintln!("fork child: its new thread never started (loader lock); retrying");
        }
        code
    }

    /// In a forked child, register through `global()` with no reinit after fork() returns.
    /// Returns the child's exit code (6: the inherited instance was not replaced).
    #[cfg(unix)]
    fn fork_and_register_through_global() -> i32 {
        fork_with_inherited_locks_held(|old| {
            let start = Instant::now();
            let current = TimeoutWatchdog::global();
            if std::ptr::eq(current, old) {
                // Registering on it would block on its held lock (the alarm would fire).
                return 6;
            }
            child_wait(
                current.register(Duration::from_millis(20), start),
                start,
                current,
            )
        })
    }

    #[test]
    fn slot_still_held_by_a_receiver_is_not_pooled() {
        let mut recycle: Vec<Vec<Arc<TimerSlot>>> = (0..INBOX_SHARDS).map(|_| Vec::new()).collect();
        let held = new_slot();
        let rx = TimeoutReceiver { slot: held.clone() };
        held.resolve(SLOT_FIRED);
        retire(&mut recycle, DeadlineEntry::new(Instant::now(), held, 3));
        assert!(
            recycle.iter().all(Vec::is_empty),
            "a slot whose receiver is alive must not be reused"
        );
        drop(rx);

        // Receiver gone: the slot is reset to PENDING and queued for its own shard.
        let slot = new_slot();
        drop(TimeoutReceiver { slot: slot.clone() });
        retire(&mut recycle, DeadlineEntry::new(Instant::now(), slot, 3));
        assert_eq!(recycle[3].len(), 1);
        assert_eq!(recycle[3][0].state.load(Ordering::Acquire), SLOT_PENDING);
    }

    /// Finding: "Err on panic" must be structural. An entry dropped on the watchdog side
    /// without being fired resolves its receiver to Err; dropping a fired or cancelled entry
    /// changes nothing, and a retired (pooled) slot is not touched afterwards.
    #[test]
    fn dropping_an_unfired_entry_resolves_its_receiver_to_err() {
        let slot = new_slot();
        let mut rx = TimeoutReceiver { slot: slot.clone() };
        drop(DeadlineEntry::new(Instant::now(), slot, 0));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Closed));

        let slot = new_slot();
        let mut rx = TimeoutReceiver { slot: slot.clone() };
        slot.resolve(SLOT_FIRED);
        drop(DeadlineEntry::new(Instant::now(), slot, 0));
        assert_eq!(rx.try_recv(), Ok(()), "a fired entry stays fired");

        let slot = new_slot();
        drop(TimeoutReceiver { slot: slot.clone() });
        let mut recycle: Vec<Vec<Arc<TimerSlot>>> = (0..INBOX_SHARDS).map(|_| Vec::new()).collect();
        retire(&mut recycle, DeadlineEntry::new(Instant::now(), slot, 1));
        assert_eq!(
            recycle[1][0].state.load(Ordering::Acquire),
            SLOT_PENDING,
            "a pooled slot must not be marked dead by the retired entry's drop"
        );
    }

    /// A panic in the middle of a drain (entries already swapped out of the inbox and held only
    /// by the loop) must still resolve every receiver to Err, not leave them pending forever.
    #[tokio::test]
    async fn panic_mid_drain_resolves_held_entries_to_err() {
        let watchdog = TimeoutWatchdog::start();
        watchdog
            .shared
            .panic_in_drain
            .store(true, Ordering::Relaxed);
        // One registrant thread, so all entries are in one shard and drained in one batch.
        let w = watchdog.clone();
        let rxs = std::thread::spawn(move || {
            (0..50)
                .map(|_| w.register(Duration::from_secs(60), Instant::now()))
                .collect::<Vec<_>>()
        })
        .join()
        .unwrap();
        for rx in rxs {
            let r = tokio::time::timeout(Duration::from_secs(2), rx).await;
            assert_eq!(r.expect("must resolve, not hang"), Err(RecvError));
        }
    }

    #[test]
    fn slot_pool_is_capped_per_shard() {
        let watchdog = TimeoutWatchdog::start();
        let mut wheel = Wheel::default();
        wheel.recycle[0] = (0..FREE_CAP + 10).map(|_| new_slot()).collect();
        wheel.flush_recycled(&watchdog.shared);
        assert_eq!(lock(&watchdog.shared.inbox[0].0).free.len(), FREE_CAP);
        assert!(
            wheel.recycle[0].is_empty(),
            "surplus slots must be freed, not kept"
        );
    }

    #[tokio::test]
    async fn retired_slots_are_pooled_and_reused_cleanly() {
        let watchdog = TimeoutWatchdog::start();
        // Cancelled slots (receiver dropped before the deadline) must come back. A fired slot is
        // pooled only if its receiver was already gone at fire time; awaited receivers below
        // still hold theirs then, so those slots are freed by the receiver instead.
        for _ in 0..50 {
            let rx = watchdog.register(Duration::from_millis(2), Instant::now());
            rx.await.unwrap();
        }
        for _ in 0..50 {
            drop(watchdog.register(Duration::from_secs(60), Instant::now()));
        }
        let pooled_now = || -> usize {
            watchdog
                .shared
                .inbox
                .iter()
                .map(|s| lock(&s.0).free.len())
                .sum()
        };
        // Pooled at the next drain, within DRAIN_INTERVAL; poll so a loaded host cannot flake.
        let deadline = Instant::now() + Duration::from_secs(2);
        while pooled_now() == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let pooled = pooled_now();
        assert!(pooled > 0, "retired slots must be pooled, got {pooled}");
        // A reused slot starts PENDING: it must neither be pre-fired nor fire early. Check the
        // reset state with a deadline nothing can reach first, then let a reused slot fire.
        for _ in 0..(pooled.min(20) / 2).max(1) {
            let mut idle = watchdog.register(Duration::from_secs(60), Instant::now());
            assert_eq!(idle.try_recv(), Err(TryRecvError::Empty));
            let start = Instant::now();
            let rx = watchdog.register(Duration::from_millis(5), start);
            let fired = tokio::time::timeout(Duration::from_secs(2), rx).await;
            assert_eq!(fired, Ok(Ok(())), "a reused slot must fire");
            assert!(start.elapsed() >= Duration::from_millis(5));
            assert_eq!(idle.try_recv(), Err(TryRecvError::Empty));
        }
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

        // Poll until the watchdog thread drains the inboxes and publishes our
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

        // Entries that were live when drained are counted, and leave the count once their
        // receivers are dropped (the sweep removes them; they are 60 s from firing).
        let live: Vec<_> = (0..1000)
            .map(|_| watchdog.register(Duration::from_secs(60), Instant::now()))
            .collect();
        let pending = || watchdog.pending.load();
        let deadline = Instant::now() + Duration::from_secs(2);
        while pending() < 1000 {
            assert!(
                Instant::now() < deadline,
                "count never reached 1000: {}",
                pending()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Wait until the thread sleeps towards the 60 s deadlines (no more wake-ups).
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let before = watchdog.shared.wakeups.load(Ordering::Relaxed);
            tokio::time::sleep(DRAIN_INTERVAL * 3).await;
            if watchdog.shared.wakeups.load(Ordering::Relaxed) == before {
                break;
            }
            assert!(Instant::now() < deadline, "watchdog thread never settled");
        }
        drop(live);
        // Nothing wakes a sleeping thread for cancellations. The next registration does even
        // though its deadline is later than the thread's next look (it is the first entry in an
        // empty inbox shard), and the DRAIN_INTERVAL wake-up that follows sweeps.
        drop(watchdog.register(Duration::from_secs(60), Instant::now()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while pending() != 0 {
            assert!(
                Instant::now() < deadline,
                "cancelled entries still counted: {}",
                pending()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A resident set larger than one sweep pass's budget, cancelled after traffic stopped, is
    /// swept out completely after a single later registration: the thread keeps coming back
    /// every SWEEP_INTERVAL until the pass is done, instead of going back to sleeping towards
    /// the 60 s deadlines after the one or two passes that registration's wake-ups allow.
    #[test]
    fn unfinished_sweep_pass_is_continued_after_traffic_stops() {
        const N: usize = 5 * SWEEP_BUDGET;
        let watchdog = TimeoutWatchdog::start();
        // About 10 entries per tick bucket, so a pass takes several budgeted steps (the sweep
        // inspects whole buckets, so a few huge buckets would be covered in one or two steps).
        let t0 = Instant::now();
        let live: Vec<_> = (0..N as u64)
            .map(|i| {
                watchdog.register(Duration::from_secs(60) + Duration::from_micros(i * 100), t0)
            })
            .collect();
        wait_for_pending(&watchdog, N);
        wait_until_idle(&watchdog);
        drop(live);
        let before = watchdog.shared.wakeups.load(Ordering::Relaxed);
        // Nothing wakes a sleeping thread for cancellations; one registration does.
        drop(watchdog.register(Duration::from_secs(60), Instant::now()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while watchdog.pending.load() != 0 {
            assert!(
                Instant::now() < deadline,
                "{} cancelled entries still resident",
                watchdog.pending.load()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Once the pass is done the thread sleeps again: nothing is outstanding.
        wait_until_parked(&watchdog);
        // One loop iteration per step: the pass takes N / SWEEP_BUDGET (5) steps, the first at
        // the registration's wake-up and the second at its follow-up drain, plus one iteration
        // at the end of the pass to withdraw the promised next step: 6 (measured: 6). Promising
        // a step that is already due skips the park and costs a second iteration for every
        // later step (measured: 9).
        let wakeups = watchdog.shared.wakeups.load(Ordering::Relaxed) - before;
        eprintln!("wake-ups for a {N}-entry sweep pass: {wakeups}");
        assert!(
            wakeups <= 7,
            "{wakeups} wake-ups for a sweep pass of 5 steps"
        );
    }

    /// Entries that fire during a sweep pass leave the wheel without being inspected, so they
    /// must not keep the pass going: once only one long deadline is left, the thread sleeps
    /// towards it, instead of waking every SWEEP_INTERVAL to inspect that one entry once per
    /// fired entry the pass had counted.
    #[test]
    fn entries_that_fire_mid_pass_do_not_prolong_the_sweep_pass() {
        const N: usize = 20 * SWEEP_BUDGET;
        let watchdog = TimeoutWatchdog::start();
        let t0 = Instant::now();
        let _blpop = watchdog.register(Duration::from_secs(30), t0);
        // Live entries spread over 100 tick buckets, firing 300-400 ms after t0. A pass that
        // starts while they are resident takes about 17 steps (170 ms), so the last of them
        // fire while it is unfinished (the sweep inspects whole buckets: a few huge buckets
        // would be covered in one or two steps).
        let mut short: Vec<_> = (0..N as u64)
            .map(|i| {
                let spread = Duration::from_millis(100) * i as u32 / N as u32;
                watchdog.register(Duration::from_millis(300) + spread, t0)
            })
            .collect();
        // The last registration has the latest deadline: once it fired, so did the others.
        wait_for_signal(short.pop().unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        while watchdog.pending.load() != 1 {
            assert!(
                Instant::now() < deadline,
                "{} entries still pending",
                watchdog.pending.load()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Let the thread finish the pass's last step(s) and publish a look towards the 30 s
        // deadline; without the cap it never does, and the measurement below shows it.
        let far = watchdog.nanos_since_epoch(Instant::now() + Duration::from_secs(20));
        let settle = Instant::now() + Duration::from_millis(500);
        while watchdog.shared.next_look.load(Ordering::Relaxed) < far && Instant::now() < settle {
            std::thread::sleep(Duration::from_millis(5));
        }
        let wakeups = wakeups_during(&watchdog, Duration::from_millis(300));
        eprintln!("wake-ups in 300 ms after a mid-pass firing, one 30 s deadline left: {wakeups}");
        assert!(
            wakeups <= 3,
            "{wakeups} wake-ups in 300 ms with only a 30 s deadline outstanding"
        );
        drop(short);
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

    /// Waits until `watchdog` is idle: its `next_look` is parked far out (only distant
    /// deadlines outstanding) and it has stopped waking up. A busy worker wakes again within
    /// DRAIN_INTERVAL and republishes its count, which could hide a competing publication.
    fn wait_until_idle(watchdog: &TimeoutWatchdog) {
        wait_until_idle_towards(watchdog, Duration::from_secs(30));
    }

    /// [`wait_until_idle`] with "far" meaning at least `beyond` from now.
    fn wait_until_idle_towards(watchdog: &TimeoutWatchdog, beyond: Duration) {
        let far = watchdog.nanos_since_epoch(Instant::now() + beyond);
        let deadline = Instant::now() + Duration::from_secs(2);
        while watchdog.shared.next_look.load(Ordering::Relaxed) < far {
            assert!(
                Instant::now() < deadline,
                "watchdog never parked its next look"
            );
            std::thread::yield_now();
        }
        loop {
            let before = watchdog.shared.wakeups.load(Ordering::Relaxed);
            std::thread::sleep(DRAIN_INTERVAL * 3);
            if watchdog.shared.wakeups.load(Ordering::Relaxed) == before {
                return;
            }
            assert!(Instant::now() < deadline, "watchdog kept waking up");
        }
    }

    fn wait_for_signal(mut signal: TimeoutReceiver) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match signal.try_recv() {
                Ok(()) => return,
                Err(TryRecvError::Closed) => {
                    panic!("worker dropped timeout signal")
                }
                Err(TryRecvError::Empty) => {}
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
        let (retired, shared, writer) = TimeoutWatchdog::prepare();
        let worker = std::thread::spawn(move || TimeoutWatchdog::run_worker(shared, writer));
        // `start()` does this for the threads it spawns; registrations unpark it.
        let _ = retired.shared.thread.set(worker.thread().clone());
        // Establish that the old worker is running before creating its replacement.
        let first = retired.register(Duration::ZERO, Instant::now());
        wait_for_signal(first);

        let replacement = TimeoutWatchdog::start();
        let mut first = replacement.register(Duration::from_secs(60), Instant::now());
        let mut second = replacement.register(Duration::from_secs(60), Instant::now());
        wait_for_pending(&replacement, 2);
        // The replacement must not republish 2 after the retired worker's publication.
        wait_until_idle(&replacement);

        // Force a publication by the retired worker AFTER the replacement's 2.
        // Joining ensures its final zero publication has completed before asserting.
        let wake = retired.register(Duration::ZERO, Instant::now());
        wait_for_signal(wake);
        drop(retired);
        join_worker(worker);
        assert_eq!(replacement.pending.load(), 2);
        assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(second.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn losing_candidate_cannot_overwrite_elected_snapshot() {
        let elected = TimeoutWatchdog::start();
        let mut first = elected.register(Duration::from_secs(60), Instant::now());
        let mut second = elected.register(Duration::from_secs(60), Instant::now());
        wait_for_pending(&elected, 2);
        // The elected worker must not republish 2 after the loser's publication.
        wait_until_idle(&elected);

        // Model a candidate losing the CAS and being dropped before its spawned
        // worker is first scheduled. Whatever the worker publishes on its way out
        // must belong only to the loser.
        let (loser, shared, writer) = TimeoutWatchdog::prepare();
        drop(loser);
        join_worker(std::thread::spawn(move || {
            TimeoutWatchdog::run_worker(shared, writer)
        }));
        assert_eq!(elected.pending.load(), 2);
        assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(second.try_recv(), Err(TryRecvError::Empty));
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

    /// Real fork() with no explicit reinit after it returns (the sync Python client's child
    /// path): the fork reinit clears the inherited instance, so `global()` starts a fresh one
    /// and a registration in the child still fires.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn fork_child_global_replaces_inherited_watchdog() {
        // The inbox locks are held across fork(): the parent's watchdog thread takes them on
        // every drain, so a fork can land while one is held. The child must not need them.
        assert_eq!(
            fork_and_register_through_global(),
            0,
            "child watchdog failed (2=early, 3=closed, 4=never fired, 6=not replaced, 7=thread never started)"
        );
    }
}
