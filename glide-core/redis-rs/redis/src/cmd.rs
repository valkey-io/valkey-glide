#[cfg(feature = "aio")]
use futures_util::{
    future::BoxFuture,
    task::{Context, Poll},
    Stream, StreamExt,
};
#[cfg(feature = "aio")]
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::{borrow::Borrow, fmt, io};

use crate::pipeline::Pipeline;
use crate::types::{from_owned_redis_value, FromRedisValue, RedisResult, RedisWrite, ToRedisArgs};
use crate::{cache::glide_cache::CachedKeyType, connection::ConnectionLike};
use glide_telemetry::GlideSpan;

/// An argument to a redis command
#[derive(Clone)]
pub enum Arg<D> {
    /// A normal argument
    Simple(D),
    /// A cursor argument created from `cursor_arg()`
    Cursor,
}

/// Internal argument storage. Inline arguments live contiguously in
/// `Cmd::data` (cheap for small args); large payloads are stored out-of-line
/// as refcounted [`bytes::Bytes`] so they are never copied into the command
/// buffer (send-side zero-copy).
#[derive(Clone)]
enum StoredArg {
    /// Start and end offsets of an inline argument in `Cmd::data`.
    Inline { start: usize, end: usize },
    /// Refcounted shared payload stored out-of-line.
    Shared(bytes::Bytes),
    /// A cursor placeholder created from `cursor_arg()`.
    Cursor,
}

/// Atomic phase value: command is queued but not yet sent.
pub const PHASE_QUEUED: u8 = 0;
/// Atomic phase value: command has been sent to a node.
pub const PHASE_SENT: u8 = 1;

/// Represents redis commands.
pub struct Cmd {
    data: Vec<u8>,
    args: Vec<StoredArg>,
    #[cfg(not(feature = "rdma"))]
    cursor: Option<u64>,
    // Keep the RDMA caller signal within the command's existing allocation size.
    #[cfg(feature = "rdma")]
    cursor: Option<Box<u64>>,
    // If it's true command's response won't be read from socket. Useful for Pub/Sub.
    no_response: bool,
    /// The span associated with this command
    span: Option<GlideSpan>,
    //  A flag indicating whether this is a fenced command  (will have PING appended to ensure ordering)
    is_fenced: bool,
    /// Whether `ASKING` is packed before the command, in the same write. The node honours
    /// `ASKING` only for the next command it reads from the connection, so on a shared
    /// connection it must not be a request of its own. Only `MultiplexedConnection` reads
    /// (and discards) the extra reply; set it only for commands sent there, never in a
    /// pipeline.
    asking: bool,
    /// Whether this is a blocking command (e.g. XREAD BLOCK, BLPOP). When true,
    /// the response-wait warning in the multiplexed connection is suppressed for
    /// waits that are within the blocking window, because long waits are expected
    /// and not indicative of a slow connection.
    is_blocking: bool,
    /// Whether glide-core's graph hook builds and decodes this command: set only
    /// for typed graph calls, never for a raw `GRAPH.*` command. Batches and
    /// scoped connections refuse a marked command.
    is_typed_graph_call: bool,
    /// Per-command response timeout. When set, overrides the connection-level
    /// response_timeout for this specific command. Used to propagate the
    /// caller's request_timeout into the multiplexed connection layer.
    response_timeout: Option<std::time::Duration>,
    /// See [`Cmd::set_allow_partial_results`].
    allow_partial_results: bool,
    /// Inflight slot tracker. When set, the slot is released when the last
    /// clone of this Cmd (or its Arc) is dropped. Used to decouple user-facing
    /// timeout from internal pipeline cleanup.
    #[cfg(feature = "cluster-async")]
    inflight_tracker: Option<crate::cluster_async::InflightRequestTracker>,
    #[cfg(feature = "rdma")]
    pub(crate) cluster_caller: Option<tokio::sync::watch::Sender<()>>,
    /// Inline watchdog phase: 0 = Queued, 1 = Sent. Updated atomically by the
    /// routing layer after connection resolution.
    pub watchdog_phase: AtomicU8,
    /// Number of retries attempted. Incremented by the routing layer.
    pub watchdog_retry_count: AtomicU8,
}

// Manual Clone implementation: AtomicU8 and OnceLock don't implement Clone,
// and watchdog state should reset to defaults on clone (each clone represents
// a new command attempt).
impl Clone for Cmd {
    fn clone(&self) -> Self {
        Self {
            data: self.data.clone(),
            args: self.args.clone(),
            #[cfg(not(feature = "rdma"))]
            cursor: self.cursor,
            #[cfg(feature = "rdma")]
            cursor: self.cursor.clone(),
            no_response: self.no_response,
            span: self.span.clone(),
            is_fenced: self.is_fenced,
            asking: self.asking,
            is_blocking: self.is_blocking,
            is_typed_graph_call: self.is_typed_graph_call,
            response_timeout: self.response_timeout,
            allow_partial_results: self.allow_partial_results,
            #[cfg(feature = "cluster-async")]
            inflight_tracker: self.inflight_tracker.clone(),
            #[cfg(feature = "rdma")]
            cluster_caller: self.cluster_caller.clone(),
            // Reset watchdog fields — each clone is a fresh command attempt
            watchdog_phase: AtomicU8::new(PHASE_QUEUED),
            watchdog_retry_count: AtomicU8::new(0),
        }
    }
}

/// The PING command used to fence other commands for ordering guarantees
const FENCE_COMMAND: &[u8] = b"*1\r\n$4\r\nPING\r\n";

/// The `ASKING` command packed before a command that has the `asking` flag.
const ASKING_COMMAND: &[u8] = b"*1\r\n$6\r\nASKING\r\n";

/// Represents a redis iterator.
pub struct Iter<'a, T: FromRedisValue> {
    batch: std::vec::IntoIter<T>,
    cursor: u64,
    con: &'a mut (dyn ConnectionLike + 'a),
    cmd: Cmd,
}

impl<T: FromRedisValue> Iterator for Iter<'_, T> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<T> {
        // we need to do this in a loop until we produce at least one item
        // or we find the actual end of the iteration.  This is necessary
        // because with filtering an iterator it is possible that a whole
        // chunk is not matching the pattern and thus yielding empty results.
        loop {
            if let Some(v) = self.batch.next() {
                return Some(v);
            };
            if self.cursor == 0 {
                return None;
            }

            let packed_cmd = self.cmd.get_packed_command_with_cursor(self.cursor)?;
            let rv = self.con.req_packed_command(&packed_cmd).ok()?;
            let (cur, batch): (u64, Vec<T>) = from_owned_redis_value(rv).ok()?;

            self.cursor = cur;
            self.batch = batch.into_iter();
        }
    }
}

#[cfg(feature = "aio")]
use crate::aio::ConnectionLike as AsyncConnection;

/// The inner future of AsyncIter
#[cfg(feature = "aio")]
struct AsyncIterInner<'a, T: FromRedisValue + 'a> {
    batch: std::vec::IntoIter<T>,
    con: &'a mut (dyn AsyncConnection + Send + 'a),
    cmd: Cmd,
}

/// Represents the state of AsyncIter
#[cfg(feature = "aio")]
#[allow(clippy::large_enum_variant)]
enum IterOrFuture<'a, T: FromRedisValue + 'a> {
    Iter(AsyncIterInner<'a, T>),
    Future(BoxFuture<'a, (AsyncIterInner<'a, T>, Option<T>)>),
    Empty,
}

/// Represents a redis iterator that can be used with async connections.
#[cfg(feature = "aio")]
pub struct AsyncIter<'a, T: FromRedisValue + 'a> {
    inner: IterOrFuture<'a, T>,
}

#[cfg(feature = "aio")]
impl<'a, T: FromRedisValue + 'a> AsyncIterInner<'a, T> {
    #[inline]
    pub async fn next_item(&mut self) -> Option<T> {
        // we need to do this in a loop until we produce at least one item
        // or we find the actual end of the iteration.  This is necessary
        // because with filtering an iterator it is possible that a whole
        // chunk is not matching the pattern and thus yielding empty results.
        loop {
            if let Some(v) = self.batch.next() {
                return Some(v);
            };
            {
                let cursor = self.cmd.cursor()?;
                if cursor == 0 {
                    return None;
                }
            }

            let rv = self.con.req_packed_command(&self.cmd).await.ok()?;
            let (cur, batch): (u64, Vec<T>) = from_owned_redis_value(rv).ok()?;

            self.cmd.set_cursor(cur);
            self.batch = batch.into_iter();
        }
    }
}

#[cfg(feature = "aio")]
impl<'a, T: FromRedisValue + 'a + Unpin + Send> AsyncIter<'a, T> {
    /// ```rust,no_run
    /// # use redis::AsyncCommands;
    /// # async fn scan_set() -> redis::RedisResult<()> {
    /// # let client = redis::Client::open("redis://127.0.0.1/")?;
    /// # let mut con = client.get_async_connection(None).await?;
    /// con.sadd::<_, _, ()>("my_set", 42i32).await?;
    /// con.sadd::<_, _, ()>("my_set", 43i32).await?;
    /// let mut iter: redis::AsyncIter<i32> = con.sscan("my_set").await?;
    /// while let Some(element) = iter.next_item().await {
    ///     assert!(element == 42 || element == 43);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    pub async fn next_item(&mut self) -> Option<T> {
        StreamExt::next(self).await
    }
}

#[cfg(feature = "aio")]
impl<'a, T: FromRedisValue + Unpin + Send + 'a> Stream for AsyncIter<'a, T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let this = self.get_mut();
        let inner = std::mem::replace(&mut this.inner, IterOrFuture::Empty);
        match inner {
            IterOrFuture::Iter(mut iter) => {
                let fut = async move {
                    let next_item = iter.next_item().await;
                    (iter, next_item)
                };
                this.inner = IterOrFuture::Future(Box::pin(fut));
                Pin::new(this).poll_next(cx)
            }
            IterOrFuture::Future(mut fut) => match fut.as_mut().poll(cx) {
                Poll::Pending => {
                    this.inner = IterOrFuture::Future(fut);
                    Poll::Pending
                }
                Poll::Ready((iter, value)) => {
                    this.inner = IterOrFuture::Iter(iter);
                    Poll::Ready(value)
                }
            },
            IterOrFuture::Empty => unreachable!(),
        }
    }
}

fn countdigits(mut v: usize) -> usize {
    let mut result = 1;
    loop {
        if v < 10 {
            return result;
        }
        if v < 100 {
            return result + 1;
        }
        if v < 1000 {
            return result + 2;
        }
        if v < 10000 {
            return result + 3;
        }

        v /= 10000;
        result += 4;
    }
}

#[inline]
fn bulklen(len: usize) -> usize {
    1 + countdigits(len) + 2 + len + 2
}

fn args_len<'a, I>(args: I, cursor: u64) -> usize
where
    I: IntoIterator<Item = Arg<&'a [u8]>> + ExactSizeIterator,
{
    let mut total_len = countdigits(args.len()).saturating_add(3);
    for item in args {
        total_len += bulklen(match item {
            Arg::Cursor => countdigits(cursor as usize),
            Arg::Simple(val) => val.len(),
        });
    }
    total_len
}

pub(crate) fn cmd_len(cmd: &impl Borrow<Cmd>) -> usize {
    let cmd_ref: &Cmd = cmd.borrow();
    args_len(cmd_ref.args_iter(), cmd_ref.cursor().unwrap_or(0))
        + if cmd_ref.asking {
            ASKING_COMMAND.len()
        } else {
            0
        }
}

/// Returns the key type if the command is a cacheable full-key-retrieval command.
/// Returns None if the command is not cacheable.
pub fn cacheable_cmd_type(cmd: &[u8]) -> Option<CachedKeyType> {
    match cmd.to_ascii_uppercase().as_slice() {
        b"GET" => Some(CachedKeyType::String),
        b"HGETALL" => Some(CachedKeyType::Hash),
        b"SMEMBERS" => Some(CachedKeyType::Set),
        _ => None,
    }
}

fn encode_command<'a, I>(args: I, cursor: u64) -> Vec<u8>
where
    I: IntoIterator<Item = Arg<&'a [u8]>> + Clone + ExactSizeIterator,
{
    let mut cmd = Vec::new();
    write_command_to_vec(&mut cmd, args, cursor, false);
    cmd
}

fn write_command_to_vec<'a, I>(cmd: &mut Vec<u8>, args: I, cursor: u64, is_fenced: bool)
where
    I: IntoIterator<Item = Arg<&'a [u8]>> + Clone + ExactSizeIterator,
{
    let total_len =
        args_len(args.clone(), cursor) + if is_fenced { FENCE_COMMAND.len() } else { 0 };

    cmd.reserve(total_len);

    write_command(cmd, args, cursor, is_fenced).unwrap()
}

fn write_command<'a, I>(
    cmd: &mut (impl ?Sized + io::Write),
    args: I,
    cursor: u64,
    is_fenced: bool,
) -> io::Result<()>
where
    I: IntoIterator<Item = Arg<&'a [u8]>> + Clone + ExactSizeIterator,
{
    let mut buf = ::itoa::Buffer::new();

    cmd.write_all(b"*")?;
    let s = buf.format(args.len());
    cmd.write_all(s.as_bytes())?;
    cmd.write_all(b"\r\n")?;

    let mut cursor_bytes = itoa::Buffer::new();
    for item in args {
        let bytes = match item {
            Arg::Cursor => cursor_bytes.format(cursor).as_bytes(),
            Arg::Simple(val) => val,
        };

        cmd.write_all(b"$")?;
        let s = buf.format(bytes.len());
        cmd.write_all(s.as_bytes())?;
        cmd.write_all(b"\r\n")?;

        cmd.write_all(bytes)?;
        cmd.write_all(b"\r\n")?;
    }

    // If this is a fenced command, append a PING command
    if is_fenced {
        cmd.write_all(FENCE_COMMAND)?;
    }

    Ok(())
}

/// Payloads at or below this size are inlined into the command buffer by
/// [`Cmd::arg_shared`]; larger payloads are kept as refcounted segments and
/// written to the socket via vectored I/O without ever being copied into a
/// command or write buffer.
pub const SHARED_ARG_INLINE_MAX: usize = 4 * 1024;

/// A packed command (or pipeline of commands) represented as a sequence of
/// byte segments for vectored socket writes.
///
/// Protocol framing and small inline arguments coalesce into contiguous
/// segments; large shared payloads ([`Cmd::arg_shared`]) appear as their own
/// refcounted segments pointing at the caller's allocation.
///
/// The first segment is stored inline: the overwhelmingly common case (a
/// command with no out-of-line payload packs into exactly one contiguous
/// segment) performs **zero** heap allocations for the container. Profiling
/// small pipelined commands showed a per-command `Vec<Bytes>` roughly
/// doubling hot-path malloc/free traffic.
#[derive(Debug, Default, Clone)]
pub struct SegmentedBytes {
    first: Option<bytes::Bytes>,
    rest: Vec<bytes::Bytes>,
    len: usize,
}

impl SegmentedBytes {
    /// Append a segment. Empty segments are dropped.
    pub fn push(&mut self, bytes: bytes::Bytes) {
        if !bytes.is_empty() {
            self.len += bytes.len();
            if self.first.is_none() && self.rest.is_empty() {
                self.first = Some(bytes);
            } else {
                self.rest.push(bytes);
            }
        }
    }

    /// Total byte length across all segments.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if there are no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Iterate over the segments in order.
    pub fn segments(&self) -> impl Iterator<Item = &bytes::Bytes> {
        self.first.iter().chain(self.rest.iter())
    }

    /// Consume into an iterator over the segments in order.
    pub fn into_segments(self) -> impl Iterator<Item = bytes::Bytes> {
        self.first.into_iter().chain(self.rest)
    }

    /// Concatenate all segments into one contiguous buffer (used by tests and
    /// non-vectored fallbacks).
    pub fn to_contiguous(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for seg in self.segments() {
            out.extend_from_slice(seg);
        }
        out
    }
}

impl From<Vec<u8>> for SegmentedBytes {
    fn from(buf: Vec<u8>) -> Self {
        let mut out = SegmentedBytes::default();
        out.push(bytes::Bytes::from(buf));
        out
    }
}

/// A packed request travelling to a connection's write task.
///
/// Commands with no out-of-line payloads travel as the plain packed byte
/// buffer (`Contiguous`) — the exact representation the framed writer used,
/// with no segment container, `Bytes` conversion, or refcount bookkeeping on
/// the hot path. Only commands carrying large shared payloads pay for the
/// segmented representation.
#[derive(Debug, Clone)]
pub enum SendBuf {
    /// Fully packed command bytes (no out-of-line payloads).
    Contiguous(Vec<u8>),
    /// Framing segments interleaved with zero-copy payload segments.
    Segmented(SegmentedBytes),
}

impl From<Vec<u8>> for SendBuf {
    fn from(buf: Vec<u8>) -> Self {
        SendBuf::Contiguous(buf)
    }
}

impl From<SegmentedBytes> for SendBuf {
    fn from(segments: SegmentedBytes) -> Self {
        SendBuf::Segmented(segments)
    }
}

impl RedisWrite for Cmd {
    fn write_arg(&mut self, arg: &[u8]) {
        if arg.len() > SHARED_ARG_INLINE_MAX {
            // One copy into an owned refcounted buffer, then zero-copy all
            // the way to the socket (skips the packing and encode copies).
            // The buffer comes from the recycled pool: it stays alive until
            // the socket write completes, so at pipeline depth N there are N
            // such buffers in flight — allocating them fresh per command
            // caused page-fault churn that dominated client CPU (~37
            // faults/op at 64 KB, depth 16). Pooling keeps the pages
            // resident across commands.
            self.args
                .push(StoredArg::Shared(crate::buf_pool::pooled_bytes_from_slice(
                    arg,
                )));
        } else {
            let start = self.data.len();
            self.data.extend_from_slice(arg);
            self.args.push(StoredArg::Inline {
                start,
                end: self.data.len(),
            });
        }
    }

    fn write_arg_fmt(&mut self, arg: impl fmt::Display) {
        use std::io::Write;
        let start = self.data.len();
        write!(self.data, "{arg}").unwrap();
        self.args.push(StoredArg::Inline {
            start,
            end: self.data.len(),
        });
    }
}

impl Default for Cmd {
    fn default() -> Cmd {
        Cmd::new()
    }
}

/// A command acts as a builder interface to creating encoded redis
/// requests.  This allows you to easily assemble a packed command
/// by chaining arguments together.
///
/// Basic example:
///
/// ```rust
/// redis::Cmd::new().arg("SET").arg("my_key").arg(42);
/// ```
///
/// There is also a helper function called `cmd` which makes it a
/// tiny bit shorter:
///
/// ```rust
/// redis::cmd("SET").arg("my_key").arg(42);
/// ```
///
/// Because Rust currently does not have an ideal system
/// for lifetimes of temporaries, sometimes you need to hold on to
/// the initially generated command:
///
/// ```rust,no_run
/// # let client = redis::Client::open("redis://127.0.0.1/").unwrap();
/// # let mut con = client.get_connection(None).unwrap();
/// let mut cmd = redis::cmd("SMEMBERS");
/// let mut iter : redis::Iter<i32> = cmd.arg("my_set").clone().iter(&mut con).unwrap();
/// ```
impl Cmd {
    /// Creates a new empty command.
    pub fn new() -> Cmd {
        Cmd {
            data: vec![],
            args: vec![],
            cursor: None,
            no_response: false,
            span: None,
            is_fenced: false,
            asking: false,
            is_blocking: false,
            is_typed_graph_call: false,
            response_timeout: None,
            allow_partial_results: false,
            #[cfg(feature = "cluster-async")]
            inflight_tracker: None,
            #[cfg(feature = "rdma")]
            cluster_caller: None,
            watchdog_phase: AtomicU8::new(PHASE_QUEUED),
            watchdog_retry_count: AtomicU8::new(0),
        }
    }

    /// Creates a new empty command, with at least the requested capacity.
    pub fn with_capacity(arg_count: usize, size_of_data: usize) -> Cmd {
        Cmd {
            data: Vec::with_capacity(size_of_data),
            args: Vec::with_capacity(arg_count),
            cursor: None,
            no_response: false,
            span: None,
            is_fenced: false,
            asking: false,
            is_blocking: false,
            is_typed_graph_call: false,
            response_timeout: None,
            allow_partial_results: false,
            #[cfg(feature = "cluster-async")]
            inflight_tracker: None,
            #[cfg(feature = "rdma")]
            cluster_caller: None,
            watchdog_phase: AtomicU8::new(PHASE_QUEUED),
            watchdog_retry_count: AtomicU8::new(0),
        }
    }

    /// Get the capacities for the internal buffers.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn capacity(&self) -> (usize, usize) {
        (self.args.capacity(), self.data.capacity())
    }

    /// Appends an argument to the command.  The argument passed must
    /// be a type that implements `ToRedisArgs`.  Most primitive types as
    /// well as vectors of primitive types implement it.
    ///
    /// For instance all of the following are valid:
    ///
    /// ```rust,no_run
    /// # let client = redis::Client::open("redis://127.0.0.1/").unwrap();
    /// # let mut con = client.get_connection(None).unwrap();
    /// redis::cmd("SET").arg(&["my_key", "my_value"]);
    /// redis::cmd("SET").arg("my_key").arg(42);
    /// redis::cmd("SET").arg("my_key").arg(b"my_value");
    /// ```
    #[inline]
    pub fn arg<T: ToRedisArgs>(&mut self, arg: T) -> &mut Cmd {
        arg.write_redis_args(self);
        self
    }

    /// Appends a binary argument without copying it into the command buffer.
    ///
    /// Payloads larger than [`SHARED_ARG_INLINE_MAX`] are stored as
    /// refcounted [`bytes::Bytes`] and written to the socket directly from
    /// the caller's allocation (vectored write) — the send-side zero-copy
    /// path. Smaller payloads are inlined like a normal `arg()`, which is
    /// cheaper than scatter-gather at small sizes.
    #[inline]
    pub fn arg_shared(&mut self, arg: bytes::Bytes) -> &mut Cmd {
        if arg.len() <= SHARED_ARG_INLINE_MAX {
            use crate::types::RedisWrite;
            self.write_arg(&arg);
        } else {
            self.args.push(StoredArg::Shared(arg));
        }
        self
    }

    /// Associate a trackable span to the command. This allow tracking the lifetime
    /// of the command.
    ///
    /// A span is used by an OpenTelemetry backend to track the lifetime of the command
    #[inline]
    pub fn set_span(&mut self, span: Option<GlideSpan>) -> &mut Cmd {
        self.span = span;
        self
    }

    /// Works similar to `arg` but adds a cursor argument.  This is always
    /// an integer and also flips the command implementation to support a
    /// different mode for the iterators where the iterator will ask for
    /// another batch of items when the local data is exhausted.
    ///
    /// ```rust,no_run
    /// # let client = redis::Client::open("redis://127.0.0.1/").unwrap();
    /// # let mut con = client.get_connection(None).unwrap();
    /// let mut cmd = redis::cmd("SSCAN");
    /// let mut iter : redis::Iter<isize> =
    ///     cmd.arg("my_set").cursor_arg(0).clone().iter(&mut con).unwrap();
    /// for x in iter {
    ///     // do something with the item
    /// }
    /// ```
    #[inline]
    pub fn cursor_arg(&mut self, cursor: u64) -> &mut Cmd {
        assert!(!self.in_scan_mode());
        self.set_cursor(cursor);
        self.args.push(StoredArg::Cursor);
        self
    }

    #[inline]
    fn cursor(&self) -> Option<u64> {
        #[cfg(feature = "rdma")]
        {
            self.cursor.as_deref().copied()
        }
        #[cfg(not(feature = "rdma"))]
        {
            self.cursor
        }
    }

    #[inline]
    fn set_cursor(&mut self, cursor: u64) {
        #[cfg(feature = "rdma")]
        {
            **self.cursor.get_or_insert_with(|| Box::new(cursor)) = cursor;
        }
        #[cfg(not(feature = "rdma"))]
        {
            self.cursor = Some(cursor);
        }
    }

    /// Returns the packed command as a byte vector.
    #[inline]
    pub fn get_packed_command(&self) -> Vec<u8> {
        let mut cmd = Vec::new();
        self.write_packed_command(&mut cmd);
        cmd
    }

    /// Returns the packed command as segments for vectored writes.
    ///
    /// Byte-identical on the wire to [`Cmd::get_packed_command`], but large
    /// shared payloads ([`Cmd::arg_shared`]) are emitted as their own
    /// refcounted segments instead of being copied into the packed buffer.
    #[inline]
    pub fn get_packed_segments(&self) -> SegmentedBytes {
        let mut out = SegmentedBytes::default();
        let mut scratch = Vec::new();
        self.write_packed_segments(&mut out, &mut scratch);
        // from_owner: the framing reserve over-estimates, so `scratch`
        // usually has spare capacity. For such a Vec, `Bytes::from` on the
        // locked bytes 1.12 allocates a `Shared` header, and from_owner
        // allocates one owner box; both keep the Vec's buffer as-is.
        out.push(bytes::Bytes::from_owner(scratch));
        out
    }

    /// Append this command's packed form to `out`, coalescing framing and
    /// inline args into `scratch`. `scratch` is only flushed to `out` at
    /// shared-payload boundaries — the caller MUST flush the remaining
    /// `scratch` into `out` after the last command (as
    /// [`Cmd::get_packed_segments`] does), so consecutive small commands
    /// share one contiguous segment.
    pub(crate) fn write_packed_segments(&self, out: &mut SegmentedBytes, scratch: &mut Vec<u8>) {
        let mut int_buf = ::itoa::Buffer::new();

        if self.asking {
            scratch.extend_from_slice(ASKING_COMMAND);
        }

        // Reserve for everything that lands in scratch: all inline payloads
        // (self.data) plus per-arg framing. Without this, large inline args
        // pay repeated Vec-growth reallocs (the contiguous packer reserves
        // exactly, see write_command_to_vec).
        scratch.reserve(
            self.data.len()
                + 32 * (self.args.len() + 1)
                + if self.is_fenced {
                    FENCE_COMMAND.len()
                } else {
                    0
                },
        );

        scratch.push(b'*');
        scratch.extend_from_slice(int_buf.format(self.args.len()).as_bytes());
        scratch.extend_from_slice(b"\r\n");

        for arg in &self.args {
            match arg {
                StoredArg::Inline { start, end } => {
                    let payload = &self.data[*start..*end];
                    scratch.push(b'$');
                    scratch.extend_from_slice(int_buf.format(payload.len()).as_bytes());
                    scratch.extend_from_slice(b"\r\n");
                    scratch.extend_from_slice(payload);
                    scratch.extend_from_slice(b"\r\n");
                }
                StoredArg::Cursor => {
                    let cursor = int_buf.format(self.cursor().unwrap_or(0));
                    let mut len_buf = ::itoa::Buffer::new();
                    scratch.push(b'$');
                    scratch.extend_from_slice(len_buf.format(cursor.len()).as_bytes());
                    scratch.extend_from_slice(b"\r\n");
                    scratch.extend_from_slice(cursor.as_bytes());
                    scratch.extend_from_slice(b"\r\n");
                }
                StoredArg::Shared(payload) => {
                    scratch.push(b'$');
                    scratch.extend_from_slice(int_buf.format(payload.len()).as_bytes());
                    scratch.extend_from_slice(b"\r\n");
                    // Flush framing accumulated so far, then emit the payload
                    // as its own zero-copy segment.
                    out.push(bytes::Bytes::from_owner(std::mem::take(scratch)));
                    out.push(payload.clone());
                    scratch.extend_from_slice(b"\r\n");
                }
            }
        }

        // If this is a fenced command, append a PING command
        if self.is_fenced {
            scratch.extend_from_slice(FENCE_COMMAND);
        }
    }

    pub(crate) fn write_packed_command(&self, cmd: &mut Vec<u8>) {
        if self.asking {
            cmd.extend_from_slice(ASKING_COMMAND);
        }
        write_command_to_vec(
            cmd,
            self.args_iter(),
            self.cursor().unwrap_or(0),
            self.is_fenced,
        )
    }

    pub(crate) fn write_packed_command_preallocated(&self, cmd: &mut Vec<u8>) {
        if self.asking {
            cmd.extend_from_slice(ASKING_COMMAND);
        }
        write_command(
            cmd,
            self.args_iter(),
            self.cursor().unwrap_or(0),
            self.is_fenced,
        )
        .unwrap()
    }

    /// Like `get_packed_command` but replaces the cursor with the
    /// provided value.  If the command is not in scan mode, `None`
    /// is returned.
    #[inline]
    fn get_packed_command_with_cursor(&self, cursor: u64) -> Option<Vec<u8>> {
        if !self.in_scan_mode() {
            None
        } else {
            Some(encode_command(self.args_iter(), cursor))
        }
    }

    /// Returns true if the command is in scan mode.
    #[inline]
    pub fn in_scan_mode(&self) -> bool {
        self.cursor.is_some()
    }

    /// Sends the command as query to the connection and converts the
    /// result to the target redis value.  This is the general way how
    /// you can retrieve data.
    #[inline]
    pub fn query<T: FromRedisValue>(&self, con: &mut dyn ConnectionLike) -> RedisResult<T> {
        match con.req_command(self) {
            Ok(val) => from_owned_redis_value(val),
            Err(e) => Err(e),
        }
    }

    /// Async version of `query`.
    #[inline]
    #[cfg(feature = "aio")]
    pub async fn query_async<C, T: FromRedisValue>(&self, con: &mut C) -> RedisResult<T>
    where
        C: crate::aio::ConnectionLike,
    {
        let val = con.req_packed_command(self).await?;
        from_owned_redis_value(val)
    }

    /// Similar to `query()` but returns an iterator over the items of the
    /// bulk result or iterator.  In normal mode this is not in any way more
    /// efficient than just querying into a `Vec<T>` as it's internally
    /// implemented as buffering into a vector.  This however is useful when
    /// `cursor_arg` was used in which case the iterator will query for more
    /// items until the server side cursor is exhausted.
    ///
    /// This is useful for commands such as `SSCAN`, `SCAN` and others.
    ///
    /// One specialty of this function is that it will check if the response
    /// looks like a cursor or not and always just looks at the payload.
    /// This way you can use the function the same for responses in the
    /// format of `KEYS` (just a list) as well as `SSCAN` (which returns a
    /// tuple of cursor and list).
    #[inline]
    pub fn iter<T: FromRedisValue>(self, con: &mut dyn ConnectionLike) -> RedisResult<Iter<'_, T>> {
        let rv = con.req_command(&self)?;

        let (cursor, batch) = if rv.looks_like_cursor() {
            from_owned_redis_value::<(u64, Vec<T>)>(rv)?
        } else {
            (0, from_owned_redis_value(rv)?)
        };

        Ok(Iter {
            batch: batch.into_iter(),
            cursor,
            con,
            cmd: self,
        })
    }

    /// Similar to `iter()` but returns an AsyncIter over the items of the
    /// bulk result or iterator.  A [futures::Stream](https://docs.rs/futures/0.3.3/futures/stream/trait.Stream.html)
    /// is implemented on AsyncIter. In normal mode this is not in any way more
    /// efficient than just querying into a `Vec<T>` as it's internally
    /// implemented as buffering into a vector.  This however is useful when
    /// `cursor_arg` was used in which case the stream will query for more
    /// items until the server side cursor is exhausted.
    ///
    /// This is useful for commands such as `SSCAN`, `SCAN` and others in async contexts.
    ///
    /// One specialty of this function is that it will check if the response
    /// looks like a cursor or not and always just looks at the payload.
    /// This way you can use the function the same for responses in the
    /// format of `KEYS` (just a list) as well as `SSCAN` (which returns a
    /// tuple of cursor and list).
    #[cfg(feature = "aio")]
    #[inline]
    pub async fn iter_async<'a, T: FromRedisValue + 'a>(
        mut self,
        con: &'a mut (dyn AsyncConnection + Send),
    ) -> RedisResult<AsyncIter<'a, T>> {
        let rv = con.req_packed_command(&self).await?;

        let (cursor, batch) = if rv.looks_like_cursor() {
            from_owned_redis_value::<(u64, Vec<T>)>(rv)?
        } else {
            (0, from_owned_redis_value(rv)?)
        };
        if cursor == 0 {
            self.cursor = None;
        } else {
            self.set_cursor(cursor);
        }

        Ok(AsyncIter {
            inner: IterOrFuture::Iter(AsyncIterInner {
                batch: batch.into_iter(),
                con,
                cmd: self,
            }),
        })
    }

    /// This is a shortcut to `query()` that does not return a value and
    /// will fail the task if the query fails because of an error.  This is
    /// mainly useful in examples and for simple commands like setting
    /// keys.
    ///
    /// This is equivalent to a call of query like this:
    ///
    /// ```rust,no_run
    /// # let client = redis::Client::open("redis://127.0.0.1/").unwrap();
    /// # let mut con = client.get_connection(None).unwrap();
    /// let _ : () = redis::cmd("PING").query(&mut con).unwrap();
    /// ```
    #[inline]
    pub fn execute(&self, con: &mut dyn ConnectionLike) {
        self.query::<()>(con).unwrap();
    }

    /// Returns an iterator over the arguments in this command (including the command name itself)
    /// Returns whether any argument is stored out-of-line as a shared
    /// refcounted payload (via [`Cmd::arg_shared`] or a large [`RedisWrite`]
    /// arg). When false, the command has no zero-copy send benefit and the
    /// cheaper contiguous packing path is used.
    #[inline]
    pub fn has_out_of_line_args(&self) -> bool {
        self.args.iter().any(|a| matches!(a, StoredArg::Shared(_)))
    }

    /// Iterate over the command arguments as byte slices (framing excluded).
    pub fn args_iter(&self) -> impl Clone + ExactSizeIterator<Item = Arg<&[u8]>> {
        self.args.iter().map(move |arg| match arg {
            StoredArg::Inline { start, end } => Arg::Simple(&self.data[*start..*end]),
            StoredArg::Shared(bytes) => Arg::Simple(&bytes[..]),
            StoredArg::Cursor => Arg::Cursor,
        })
    }

    /// Get a reference to the argument at `idx`.
    #[cfg(feature = "cluster")]
    pub fn arg_idx(&self, idx: usize) -> Option<&[u8]> {
        // Return the argument even when it is an empty slice: an empty bulk
        // string (`b""`) is a present argument and must be distinguished from
        // a missing one, so cluster routing of a `Cmd` matches routing of its
        // packed RESP form (see `Routable for Value`).
        match self.args.get(idx)? {
            StoredArg::Inline { start, end } => Some(&self.data[*start..*end]),
            StoredArg::Shared(bytes) => Some(&bytes[..]),
            StoredArg::Cursor => None,
        }
    }

    /// Client won't read and wait for results. Currently only used for Pub/Sub commands in RESP3.
    #[inline]
    pub fn set_no_response(&mut self, nr: bool) -> &mut Cmd {
        self.no_response = nr;
        self
    }

    /// Check whether command's result will be waited for.
    #[inline]
    pub fn is_no_response(&self) -> bool {
        self.no_response
    }

    /// Return this command span
    #[inline]
    pub fn span(&self) -> Option<GlideSpan> {
        self.span.clone()
    }

    /// Mark this command as fenced. A PING command will be appended after it
    /// to ensure proper ordering of response processing.
    #[inline]
    pub fn set_fenced(&mut self, fenced: bool) -> &mut Cmd {
        self.is_fenced = fenced;
        self
    }

    /// Check whether this command is fenced.
    #[inline]
    pub fn is_fenced(&self) -> bool {
        self.is_fenced
    }

    /// Pack `ASKING` before this command, in the same write. The reply to `ASKING` comes
    /// first, and `MultiplexedConnection` discards it; see the `asking` field.
    #[cfg(feature = "aio")]
    #[inline]
    pub(crate) fn set_asking(&mut self, asking: bool) -> &mut Cmd {
        self.asking = asking;
        self
    }

    /// Whether `ASKING` is packed before this command.
    #[cfg(feature = "aio")]
    #[inline]
    pub(crate) fn is_asking(&self) -> bool {
        self.asking
    }

    /// Mark this command as blocking (e.g. XREAD BLOCK, BLPOP). Blocking
    /// commands intentionally wait for a server event and thus have long
    /// response times; the pipeline layer suppresses its response-wait warning
    /// for these commands to avoid spurious noise.
    #[inline]
    pub fn set_is_blocking(&mut self, blocking: bool) -> &mut Cmd {
        self.is_blocking = blocking;
        self
    }

    /// Check whether this command is a blocking command.
    #[inline]
    pub fn is_blocking(&self) -> bool {
        self.is_blocking
    }

    /// Mark this command as a typed graph call, which glide-core's graph hook
    /// builds and decodes. Raw `GRAPH.*` commands must not set it.
    #[inline]
    pub fn set_typed_graph_call(&mut self, typed: bool) -> &mut Cmd {
        self.is_typed_graph_call = typed;
        self
    }

    /// Check whether this command is a typed graph call.
    #[inline]
    pub fn is_typed_graph_call(&self) -> bool {
        self.is_typed_graph_call
    }

    /// Set a per-command response timeout that overrides the connection default.
    #[inline]
    pub fn set_response_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.response_timeout = timeout;
    }

    /// Get the per-command response timeout, if set.
    #[inline]
    pub fn response_timeout(&self) -> Option<std::time::Duration> {
        self.response_timeout
    }

    /// Return one entry per target node instead of failing on the first node
    /// error. Applies only to commands sent to all nodes or all primaries whose
    /// reply is a map keyed by node address (`ResponsePolicy::Special` or no
    /// policy), such as `INFO`. Failed nodes hold a `Value::ServerError`.
    #[inline]
    pub fn set_allow_partial_results(&mut self, allow: bool) -> &mut Cmd {
        self.allow_partial_results = allow;
        self
    }

    /// Check whether this command returns partial results. See
    /// [`Cmd::set_allow_partial_results`].
    #[inline]
    pub fn allow_partial_results(&self) -> bool {
        self.allow_partial_results
    }

    /// Wait for the caller of a single-node cluster transfer to stop waiting.
    #[cfg(feature = "rdma")]
    pub fn cluster_caller_closed(&self) -> Option<impl std::future::Future<Output = ()> + '_> {
        self.cluster_caller.as_ref().map(|caller| caller.closed())
    }

    /// Attach an inflight slot tracker. The slot is released when the last
    /// clone of this Cmd (or its `Arc<Cmd>`) is dropped.
    #[cfg(feature = "cluster-async")]
    #[inline]
    pub fn set_inflight_tracker(&mut self, tracker: crate::cluster_async::InflightRequestTracker) {
        self.inflight_tracker = Some(tracker);
    }

    /// The inflight slot tracker attached with [`Cmd::set_inflight_tracker`], if any.
    #[cfg(feature = "cluster-async")]
    pub(crate) fn inflight_tracker(&self) -> Option<&crate::cluster_async::InflightRequestTracker> {
        self.inflight_tracker.as_ref()
    }

    /// Drop the inflight tracker, if any, releasing its slot once no other clone
    /// of this command holds it. For a sender that holds the slot itself rather
    /// than on the command, so a reused command does not keep a stale slot.
    #[cfg(feature = "cluster-async")]
    pub fn clear_inflight_tracker(&mut self) {
        self.inflight_tracker = None;
    }

    /// Record a failed attempt on this command. It does not change the phase:
    /// the cluster connection sets it back to queued only when it keeps the
    /// command for a retry, so a failure that is not retried still reads as sent.
    #[inline]
    pub fn mark_retry(&self) {
        self.watchdog_retry_count.fetch_add(1, Ordering::Relaxed);
    }
}

impl fmt::Debug for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let res = self
            .args_iter()
            .map(|arg| {
                let bytes = match arg {
                    Arg::Cursor => b"<scan_cursor>",
                    Arg::Simple(val) => val,
                };
                std::str::from_utf8(bytes).unwrap_or_default()
            })
            .collect::<Vec<_>>();
        f.debug_struct("Cmd").field("args", &res).finish()
    }
}

/// Shortcut function to creating a command with a single argument.
///
/// The first argument of a redis command is always the name of the command
/// which needs to be a string.  This is the recommended way to start a
/// command pipe.
///
/// ```rust
/// redis::cmd("PING");
/// ```
pub fn cmd(name: &str) -> Cmd {
    let mut rv = Cmd::new();
    rv.arg(name);
    rv
}

/// Shortcut function to creating a fenced command with a single argument.
///
/// /// ```rust
/// redis::fenced_cmd("PING");
/// ```
pub fn fenced_cmd(name: &str) -> Cmd {
    let mut rv = Cmd::new();
    rv.arg(name);
    rv.is_fenced = true;
    rv
}

/// Packs a bunch of commands into a request.  This is generally a quite
/// useless function as this functionality is nicely wrapped through the
/// `Cmd` object, but in some cases it can be useful.  The return value
/// of this can then be send to the low level `ConnectionLike` methods.
///
/// Example:
///
/// ```rust
/// # use redis::ToRedisArgs;
/// let mut args = vec![];
/// args.extend("SET".to_redis_args());
/// args.extend("my_key".to_redis_args());
/// args.extend(42.to_redis_args());
/// let cmd = redis::pack_command(&args);
/// assert_eq!(cmd, b"*3\r\n$3\r\nSET\r\n$6\r\nmy_key\r\n$2\r\n42\r\n".to_vec());
/// ```
pub fn pack_command(args: &[Vec<u8>]) -> Vec<u8> {
    encode_command(args.iter().map(|x| Arg::Simple(&x[..])), 0)
}

/// Shortcut for creating a new pipeline.
pub fn pipe() -> Pipeline {
    Pipeline::new()
}

#[cfg(test)]
#[cfg(feature = "cluster")]
mod tests {
    use super::Cmd;
    use std::time::Duration;

    #[test]
    fn test_cmd_arg_idx() {
        let mut c = Cmd::new();
        assert_eq!(c.arg_idx(0), None);

        c.arg("SET");
        assert_eq!(c.arg_idx(0), Some(&b"SET"[..]));
        assert_eq!(c.arg_idx(1), None);

        c.arg("foo").arg("42");
        assert_eq!(c.arg_idx(1), Some(&b"foo"[..]));
        assert_eq!(c.arg_idx(2), Some(&b"42"[..]));
        assert_eq!(c.arg_idx(3), None);
        assert_eq!(c.arg_idx(4), None);

        // An empty bulk-string argument is present, not missing: it must
        // return Some(b"") so cluster routing matches the packed RESP form.
        let mut e = Cmd::new();
        e.arg("GET").arg(b"");
        assert_eq!(e.arg_idx(1), Some(&b""[..]));
        assert_eq!(e.arg_idx(2), None);

        // Verify random-access indexing without sequential dependency
        let mut multi = Cmd::new();
        multi.arg("MSET").arg("k1").arg("v1").arg("k2").arg("v2");
        assert_eq!(multi.arg_idx(3), Some(&b"k2"[..]));
        assert_eq!(multi.arg_idx(1), Some(&b"k1"[..]));
        assert_eq!(multi.arg_idx(4), Some(&b"v2"[..]));
        assert_eq!(multi.arg_idx(0), Some(&b"MSET"[..]));
        assert_eq!(multi.arg_idx(2), Some(&b"v1"[..]));
        assert_eq!(multi.arg_idx(5), None);
    }

    #[test]
    fn test_cursor_updates_and_clones_preserve_scan_arguments() {
        let mut scan = crate::cmd("SCAN");
        scan.cursor_arg(7).arg("COUNT").arg(10);
        let mut cloned = scan.clone();
        cloned.set_cursor(11);

        assert_eq!(scan.cursor(), Some(7));
        assert_eq!(cloned.cursor(), Some(11));
        assert_eq!(
            cloned.get_packed_command(),
            scan.get_packed_command_with_cursor(11).unwrap()
        );
        assert_eq!(
            cloned.get_packed_segments().to_contiguous(),
            cloned.get_packed_command()
        );
        #[cfg(feature = "rdma")]
        {
            let address = cloned.cursor.as_deref().unwrap() as *const u64;
            cloned.set_cursor(12);
            assert_eq!(address, cloned.cursor.as_deref().unwrap() as *const u64);
            assert!(crate::cmd("GET").cursor.is_none());
        }
    }

    #[test]
    fn test_cmd_arg_idx_is_constant_time() {
        let mut cmd = Cmd::new();
        for i in 0..50_000 {
            cmd.arg(i);
        }

        // Time lookup only. Repeated scans from the first argument make this
        // quadratic; direct indexing has ample headroom under this limit.
        let start = std::time::Instant::now();
        for i in 0..50_000 {
            assert!(std::hint::black_box(&cmd)
                .arg_idx(std::hint::black_box(i))
                .is_some());
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "50,000 indexed argument lookups took {elapsed:?}; expected under 250 ms"
        );
    }

    /// The multiplexed connection's write sink queues a packed command as
    /// `Bytes::from(Vec)` without allocating only when the Vec has no spare
    /// capacity (otherwise it falls back to `Bytes::from_owner`). This pins
    /// down that `get_packed_command` reserves the exact packed length.
    #[test]
    fn test_packed_command_has_exact_capacity() {
        // The >SHARED_ARG_INLINE_MAX arg below goes through buf_pool's
        // shared shards.
        let _g = crate::buf_pool::TEST_POOL_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut get = Cmd::new();
        get.arg("GET").arg("key");
        let mut set = Cmd::new();
        set.arg("SET").arg("key").arg(vec![b'v'; 1000]);
        let mut set_large = Cmd::new();
        set_large
            .arg("SET")
            .arg("key")
            .arg(&vec![b'w'; 2 * super::SHARED_ARG_INLINE_MAX][..]);
        let mut scan = Cmd::new();
        scan.arg("SCAN").cursor_arg(1234567).arg("COUNT").arg(10);
        let mut fenced = super::fenced_cmd("MULTI");
        fenced.arg("x");
        let mut empty_arg = Cmd::new();
        empty_arg.arg("GET").arg(b"");
        for cmd in [get, set, set_large, scan, fenced, empty_arg] {
            let packed = cmd.get_packed_command();
            assert_eq!(
                packed.len(),
                packed.capacity(),
                "packed command {:?} has spare capacity",
                String::from_utf8_lossy(&packed)
            );
        }
    }

    #[test]
    fn test_response_timeout_defaults_to_none() {
        let cmd = Cmd::new();
        assert_eq!(cmd.response_timeout(), None);
    }

    #[test]
    fn test_response_timeout_override() {
        let mut cmd = Cmd::new();
        cmd.arg("GET").arg("key");

        cmd.set_response_timeout(Some(Duration::from_millis(100)));
        assert_eq!(cmd.response_timeout(), Some(Duration::from_millis(100)));

        cmd.set_response_timeout(None);
        assert_eq!(cmd.response_timeout(), None);
    }

    #[test]
    fn test_is_blocking_defaults_to_false() {
        let cmd = Cmd::new();
        assert!(
            !cmd.is_blocking(),
            "new Cmd must default to is_blocking=false"
        );
    }

    #[test]
    fn test_set_is_blocking_round_trip() {
        let mut cmd = Cmd::new();
        cmd.arg("XREAD").arg("BLOCK").arg("5000");

        assert!(!cmd.is_blocking());
        cmd.set_is_blocking(true);
        assert!(cmd.is_blocking());

        cmd.set_is_blocking(false);
        assert!(!cmd.is_blocking());
    }

    #[test]
    fn test_allow_partial_results_defaults_and_clone() {
        let mut cmd = Cmd::new();
        assert!(!cmd.allow_partial_results());

        cmd.set_allow_partial_results(true);
        assert!(cmd.clone().allow_partial_results());
    }

    #[test]
    #[cfg(all(feature = "cluster-async", target_pointer_width = "64"))]
    fn test_cmd_stays_within_104_bytes() {
        // Every command is cloned into an `Arc`. Past 104 bytes that allocation moves to
        // a larger size class, and 64-task SET/GET throughput drops by about 5%.
        let size = std::mem::size_of::<Cmd>();
        assert!(size <= 104, "Cmd is {size} bytes");
    }

    #[test]
    fn test_typed_graph_call_defaults_to_false_and_round_trips() {
        let mut cmd = Cmd::new();
        cmd.arg("GRAPH.QUERY");
        assert!(!cmd.is_typed_graph_call());
        cmd.set_typed_graph_call(true);
        assert!(cmd.is_typed_graph_call());
        assert!(
            cmd.clone().is_typed_graph_call(),
            "clone must keep the typed-call flag"
        );
        cmd.set_typed_graph_call(false);
        assert!(!cmd.is_typed_graph_call());
        assert!(!crate::cmd("GRAPH.QUERY").is_typed_graph_call());
    }

    #[test]
    fn test_is_blocking_preserved_on_clone() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("mylist").arg("0");
        cmd.set_is_blocking(true);

        let cloned = cmd.clone();
        assert!(cloned.is_blocking(), "clone must preserve is_blocking=true");
    }

    mod segmented_packing {
        use super::super::*;

        fn assert_segments_match_packed(cmd: &Cmd) {
            assert_eq!(
                cmd.get_packed_segments().to_contiguous(),
                cmd.get_packed_command(),
                "segmented packing must be byte-identical to contiguous packing"
            );
        }

        #[test]
        fn simple_command() {
            assert_segments_match_packed(&crate::cmd("PING"));
            assert_segments_match_packed(crate::cmd("SET").arg("key").arg("value"));
            assert_segments_match_packed(crate::cmd("SET").arg("key").arg(42));
        }

        #[test]
        fn shared_arg_small_is_inlined() {
            let mut cmd = crate::cmd("SET");
            cmd.arg("key")
                .arg_shared(bytes::Bytes::from(vec![b'v'; 128]));
            assert_segments_match_packed(&cmd);
            // Small shared args coalesce: exactly one segment.
            assert_eq!(cmd.get_packed_segments().segments().count(), 1);
        }

        #[test]
        fn shared_arg_large_is_own_segment() {
            let payload = bytes::Bytes::from(vec![b'v'; SHARED_ARG_INLINE_MAX + 1]);
            let mut cmd = crate::cmd("SET");
            cmd.arg("key").arg_shared(payload.clone());
            assert_segments_match_packed(&cmd);
            let packed = cmd.get_packed_segments();
            // [framing][payload][trailing crlf]
            assert_eq!(packed.segments().count(), 3);
            // The payload segment shares the caller's allocation (zero-copy).
            let seg = packed.segments().nth(1).unwrap();
            assert_eq!(seg.as_ptr(), payload.as_ptr());
        }

        #[test]
        fn shared_args_interleaved_with_args_iter_and_arg_idx() {
            let payload = bytes::Bytes::from(vec![b'v'; SHARED_ARG_INLINE_MAX + 1]);
            let mut cmd = crate::cmd("MSET");
            cmd.arg("k1")
                .arg_shared(payload.clone())
                .arg("k2")
                .arg("small");
            assert_segments_match_packed(&cmd);
            let args: Vec<_> = cmd
                .args_iter()
                .map(|a| match a {
                    Arg::Simple(s) => s.to_vec(),
                    Arg::Cursor => b"<cursor>".to_vec(),
                })
                .collect();
            assert_eq!(args[0], b"MSET");
            assert_eq!(args[1], b"k1");
            assert_eq!(args[2], payload.to_vec());
            assert_eq!(args[3], b"k2");
            assert_eq!(args[4], b"small");
            #[cfg(feature = "cluster")]
            {
                assert_eq!(cmd.arg_idx(1), Some(&b"k1"[..]));
                assert_eq!(cmd.arg_idx(2), Some(&payload[..]));
                assert_eq!(cmd.arg_idx(3), Some(&b"k2"[..]));
            }
        }

        #[test]
        fn cursor_command() {
            let mut cmd = crate::cmd("SCAN");
            cmd.cursor_arg(1234).arg("MATCH").arg("prefix:*");
            assert_segments_match_packed(&cmd);
        }

        #[test]
        fn fenced_command() {
            let mut cmd = crate::cmd("GET");
            cmd.arg("key");
            cmd.set_fenced(true);
            assert_segments_match_packed(&cmd);
        }

        /// Pipeline-level parity: MULTI/EXEC interleaving and the scratch
        /// buffer carried across commands must still be byte-identical to
        /// the contiguous pipeline packer, with and without shared payloads.
        #[test]
        fn pipeline_segments_match_packed() {
            let payload = bytes::Bytes::from(vec![b'v'; SHARED_ARG_INLINE_MAX + 1]);
            for transaction in [false, true] {
                let mut pl = crate::pipe();
                if transaction {
                    pl.atomic();
                }
                let mut c1 = crate::cmd("SET");
                c1.arg("k1").arg_shared(payload.clone());
                let mut c2 = crate::cmd("GET");
                c2.arg("k2");
                let mut c3 = crate::cmd("SET");
                c3.arg("k3").arg_shared(payload.clone());
                pl.add_command(c1).add_command(c2).add_command(c3);
                assert_eq!(
                    pl.get_packed_pipeline_segments().to_contiguous(),
                    pl.get_packed_pipeline(),
                    "segmented pipeline packing must be byte-identical (transaction={transaction})"
                );
            }
        }

        /// A command with the `asking` flag packs `ASKING` first, then the command, then the
        /// fence's `PING` when fenced, in every packing.
        #[cfg(feature = "aio")]
        #[test]
        fn asking_command_packs_asking_first() {
            let payload = bytes::Bytes::from(vec![b'v'; SHARED_ARG_INLINE_MAX + 1]);
            for fenced in [false, true] {
                for shared in [false, true] {
                    let mut plain = crate::cmd("SET");
                    plain.arg("k");
                    if shared {
                        plain.arg_shared(payload.clone());
                    } else {
                        plain.arg("v");
                    }
                    plain.set_fenced(fenced);
                    let mut asking = plain.clone();
                    asking.set_asking(true);

                    let mut expected = b"*1\r\n$6\r\nASKING\r\n".to_vec();
                    expected.extend(plain.get_packed_command());
                    assert_eq!(asking.get_packed_command(), expected);
                    assert_eq!(asking.get_packed_segments().to_contiguous(), expected);
                    let mut preallocated = Vec::new();
                    asking.write_packed_command_preallocated(&mut preallocated);
                    assert_eq!(preallocated, expected);
                    assert!(expected.starts_with(b"*1\r\n$6\r\nASKING\r\n*3\r\n$3\r\nSET\r\n"));
                    assert_eq!(expected.ends_with(b"*1\r\n$4\r\nPING\r\n"), fenced);
                    assert_eq!(
                        cmd_len(&asking),
                        cmd_len(&plain) + b"*1\r\n$6\r\nASKING\r\n".len()
                    );
                }
            }
        }

        /// `ASKING` goes first, before `MULTI` in atomic mode, in both packings.
        #[cfg(feature = "cluster-async")]
        #[test]
        fn pipeline_with_asking_packs_asking_first() {
            for transaction in [false, true] {
                let mut pl = crate::pipe();
                if transaction {
                    pl.atomic();
                }
                pl.cmd("GET").arg("k");
                let asking = pl.with_asking();
                let mut expected = crate::cmd("ASKING").get_packed_command();
                expected.extend(pl.get_packed_pipeline());
                assert_eq!(asking.get_packed_pipeline(), expected);
                assert_eq!(
                    asking.get_packed_pipeline_segments().to_contiguous(),
                    expected
                );
            }
        }
    }
}
