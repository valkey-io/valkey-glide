use super::{ConnectionLike, Runtime};
use crate::aio::setup_connection;
use crate::aio::DisconnectNotifier;
use crate::cache::glide_cache::{GlideCache, MGetCacheExt};
use crate::client::GlideConnectionOptions;
use crate::cmd::Cmd;
#[cfg(feature = "tokio-comp")]
use crate::parser::ValueCodec;
use crate::pipeline::PipelineRetryStrategy;
use crate::push_manager::PushManager;
use crate::types::{RedisError, RedisFuture, RedisResult, Value};
use crate::{cmd, ConnectionInfo, ProtocolVersion, PushKind};
use ::tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
};
use arc_swap::ArcSwap;
use futures_util::{
    future::{AbortHandle, Abortable, Future, FutureExt},
    ready,
    sink::Sink,
    stream::{self, Stream, StreamExt},
};
use glide_logger::log_error;
use pin_project_lite::pin_project;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Debug;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{self, Poll};
use std::time::Duration;

// Default connection timeout in ms
const DEFAULT_CONNECTION_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(2000);

/// Flush-directly threshold for the vectored sink's queued bytes. Above this,
/// `poll_ready` applies backpressure by flushing before accepting more items.
const VECTORED_SINK_HIGH_WATERMARK: usize = 512 * 1024;
/// Max iovec entries per `write_vectored` call (typical kernel UIO_MAXIOV is
/// 1024; 64 keeps the stack array small while amortizing syscalls well).
const MAX_WRITE_SLICES: usize = 64;
/// Reply-driven gather (`PipelineSink::poll_flush`): a flush of fewer requests than this, made
/// while callers just woken by replies have not sent their next request yet, first yields once.
const GATHER_MAX_BATCH: usize = 16;

pin_project! {
    /// Send-side zero-copy sink: queues the segments of packed commands and
    /// writes them with vectored I/O. Large shared payloads
    /// ([`crate::cmd::SegmentedBytes`]) go from the caller's allocation
    /// straight to the socket without ever being copied into a write buffer.
    struct VectoredSink<W> {
        #[pin]
        writer: W,
        queue: VecDeque<bytes::Bytes>,
        queued_bytes: usize,
    }
}

impl<W> VectoredSink<W> {
    fn new(writer: W) -> Self {
        VectoredSink {
            writer,
            queue: VecDeque::new(),
            queued_bytes: 0,
        }
    }
}

impl<W: AsyncWrite> VectoredSink<W> {
    /// Drive queued segments into the writer. Completes when the queue is
    /// empty and the writer is flushed.
    fn poll_flush_queue(
        self: Pin<&mut Self>,
        cx: &mut task::Context,
    ) -> Poll<Result<(), RedisError>> {
        let mut this = self.project();
        loop {
            if this.queue.is_empty() {
                return this
                    .writer
                    .as_mut()
                    .poll_flush(cx)
                    .map_err(RedisError::from);
            }
            let mut slices = [std::io::IoSlice::new(&[]); MAX_WRITE_SLICES];
            let mut n = 0;
            for seg in this.queue.iter().take(MAX_WRITE_SLICES) {
                slices[n] = std::io::IoSlice::new(seg);
                n += 1;
            }
            match ready!(this.writer.as_mut().poll_write_vectored(cx, &slices[..n])) {
                Ok(0) => {
                    return Poll::Ready(Err(RedisError::from(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write queued segments to socket",
                    ))));
                }
                Ok(mut written) => {
                    *this.queued_bytes -= written;
                    while written > 0 {
                        let front = this.queue.front_mut().expect("queue can't be empty");
                        if written >= front.len() {
                            written -= front.len();
                            this.queue.pop_front();
                        } else {
                            bytes::Buf::advance(front, written);
                            written = 0;
                        }
                    }
                }
                Err(err) => return Poll::Ready(Err(err.into())),
            }
        }
    }
}

impl<W: AsyncWrite> Sink<crate::cmd::SendBuf> for VectoredSink<W> {
    type Error = RedisError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Result<(), Self::Error>> {
        if self.queued_bytes <= VECTORED_SINK_HIGH_WATERMARK {
            return Poll::Ready(Ok(()));
        }
        // Backpressure: drain before accepting more.
        self.poll_flush_queue(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: crate::cmd::SendBuf) -> Result<(), Self::Error> {
        let this = self.project();
        match item {
            crate::cmd::SendBuf::Contiguous(buf) => {
                if !buf.is_empty() {
                    *this.queued_bytes += buf.len();
                    // `Cmd::get_packed_command` reserves the exact packed
                    // length, so its Vec has no spare capacity and
                    // `Bytes::from` takes it over as a boxed slice: no
                    // allocation. `from_owner` would allocate an owner box per
                    // command. A Vec with spare capacity costs one header box
                    // either way (`Bytes::from` allocates a `Shared` header
                    // for it), so it keeps the existing `from_owner` path.
                    let queued = if buf.len() == buf.capacity() {
                        bytes::Bytes::from(buf)
                    } else {
                        bytes::Bytes::from_owner(buf)
                    };
                    this.queue.push_back(queued);
                }
            }
            crate::cmd::SendBuf::Segmented(segments) => {
                for segment in segments.into_segments() {
                    if !segment.is_empty() {
                        *this.queued_bytes += segment.len();
                        this.queue.push_back(segment);
                    }
                }
            }
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Result<(), Self::Error>> {
        self.poll_flush_queue(cx)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context,
    ) -> Poll<Result<(), Self::Error>> {
        ready!(self.as_mut().poll_flush_queue(cx))?;
        self.project()
            .writer
            .poll_shutdown(cx)
            .map_err(RedisError::from)
    }
}

pin_project! {
    /// Combines the decode stream (read half) and the vectored sink (write
    /// half) back into one `Stream + Sink` object for [`Pipeline::new`].
    struct SplitSinkStream<R, W> {
        #[pin]
        read: R,
        #[pin]
        write: W,
    }
}

impl<R, W> Stream for SplitSinkStream<R, W>
where
    R: Stream,
{
    type Item = R::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Option<Self::Item>> {
        self.project().read.poll_next(cx)
    }
}

impl<R, W> Sink<crate::cmd::SendBuf> for SplitSinkStream<R, W>
where
    W: Sink<crate::cmd::SendBuf, Error = RedisError>,
{
    type Error = RedisError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Result<(), Self::Error>> {
        self.project().write.poll_ready(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: crate::cmd::SendBuf) -> Result<(), Self::Error> {
        self.project().write.start_send(item)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Result<(), Self::Error>> {
        self.project().write.poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Result<(), Self::Error>> {
        self.project().write.poll_close(cx)
    }
}

/// An item of a connection's read stream, with the codec's two error layers
/// kept apart: an outer `Err` is a read or codec error and ends the stream,
/// while an inner `Err` is a reply the codec returns as an error (a reply
/// nested too deeply), which fails only its request.
type ReadItem = RedisResult<RedisResult<Value>>;

/// The codec a multiplexed connection reads and writes `stream` through:
/// replies decoded by [`ValueCodec`], commands written by [`VectoredSink`].
/// Tests build their connections with it too, so they decode exactly as
/// production does.
fn codec_over<C>(
    stream: C,
) -> impl Sink<crate::cmd::SendBuf, Error = RedisError> + Stream<Item = ReadItem> + Send + 'static
where
    C: Unpin + AsyncRead + AsyncWrite + Send + 'static,
{
    let (read_half, write_half) = ::tokio::io::split(stream);
    SplitSinkStream {
        read: tokio_util::codec::FramedRead::new(read_half, ValueCodec::default()),
        write: VectoredSink::new(write_half),
    }
}

// Senders which the result of a single request are sent through
type PipelineOutput = oneshot::Sender<RedisResult<Value>>;

enum ResponseAggregate {
    SingleCommand,
    Pipeline {
        expected_response_count: usize, // = offset + count, pipelines offset is 0
        current_response_count: usize,
        buffer: Vec<Value>,
        first_err: Option<RedisError>,
        is_transaction: bool,
    },
}

impl ResponseAggregate {
    fn new(pipeline_response_count: Option<usize>, is_transaction: bool) -> Self {
        match pipeline_response_count {
            Some(response_count) => ResponseAggregate::Pipeline {
                expected_response_count: response_count,
                current_response_count: 0,
                buffer: Vec::new(),
                first_err: None,
                is_transaction,
            },
            None => ResponseAggregate::SingleCommand,
        }
    }
}

struct InFlight {
    output: PipelineOutput,
    response_aggregate: ResponseAggregate,
    is_fenced: bool,
    fenced_result: Option<RedisResult<Value>>,
    /// The request was written after `ASKING`, whose reply comes first and is discarded.
    asking: bool,
}

// A single message sent through the pipeline
struct PipelineMessage<S> {
    input: S,
    output: PipelineOutput,
    // If `None`, this is a single request, not a pipeline of multiple requests.
    pipeline_response_count: Option<usize>,
    is_transaction: bool,
    is_fenced: bool,
    asking: bool,
}

/// Wrapper around a `Stream + Sink` where each item sent through the `Sink` results in one or more
/// items being output by the `Stream` (the number is specified at time of sending). With the
/// interface provided by `Pipeline` an easy interface of request to response, hiding the `Stream`
/// and `Sink`.
#[derive(Clone)]
pub(crate) struct Pipeline<SinkItem> {
    sender: mpsc::Sender<PipelineMessage<SinkItem>>,
    push_manager: Arc<ArcSwap<PushManager>>,
    is_stream_closed: Arc<AtomicBool>,
    /// Monotonic liveness counter bumped by the writer task on each unit of
    /// progress: when it drains a message from the channel into the sink (a freed
    /// slot, in `start_send`) and when it receives a server response (in
    /// `poll_read`). Producers use it while waiting for a free channel slot: a
    /// connection that keeps making progress is alive (slow), not dead, so the
    /// send must wait rather than fail. The `start_send` bump is the load-bearing
    /// one — under sustained backpressure the `Forward` combinator starves
    /// response reading, so a response-only signal would freeze. See
    /// [`Self::send_recv`].
    progress: Arc<AtomicU64>,
    /// Aborts the driver task that owns the socket. See [`Pipeline::kill`].
    abort_handle: AbortHandle,
    /// Set once the server tracks keys for the client-side cache on this connection
    /// (`CLIENT TRACKING ON`). Shared with the `PipelineSink`, which flushes the cache
    /// when the connection closes.
    tracking_on: Arc<AtomicBool>,
}

impl<SinkItem> Debug for Pipeline<SinkItem>
where
    SinkItem: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Pipeline").field(&self.sender).finish()
    }
}

/// Flushes the server-assisted cache when a connection that turned on tracking closes.
/// Invalidations for it stop when it closes, and the ones the server sends before the client
/// reconnects are lost, so anything cached until now may already be stale. This runs for any
/// closed tracking connection, including one glide replaces on purpose, and the cache may be
/// shared with other clients. Skipping it while another tracking connection to the node is
/// open isn't safe: that one only has the invalidations sent since it turned tracking on, and
/// glide can connect a replacement before the old connection is dropped.
///
/// It clears the flag, so it flushes once per connection. The read loop calls it on EOF,
/// before glide is told the connection is gone and reconnects, and the drop then leaves alone
/// what the new connection has cached since. The drop covers a connection that closes without
/// an EOF: killed, or its last handle dropped.
fn flush_if_tracking(tracking_on: &AtomicBool, cache: Option<&dyn GlideCache>) {
    if tracking_on.swap(false, Ordering::AcqRel) {
        if let Some(cache) = cache {
            cache.flush_all_server_assisted();
        }
    }
}

pin_project! {
    struct PipelineSink<T> {
        #[pin]
        sink_stream: T,
        in_flight: VecDeque<InFlight>,
        error: Option<RedisError>,
        push_manager: Arc<ArcSwap<PushManager>>,
        disconnect_notifier: Option<Box<dyn DisconnectNotifier>>,
        is_stream_closed: Arc<AtomicBool>,
        response_sync_lost: bool,
        cache: Option<Arc<dyn GlideCache>>,
        tracking_on: Arc<AtomicBool>,
        progress: Arc<AtomicU64>,
        // Reply-driven gather (see `PipelineSink::poll_flush`): requests queued on the socket
        // since the last completed flush; requests completed by `poll_read` since then, less the
        // messages pulled since; and whether this flush already yielded.
        unflushed: usize,
        woken: usize,
        gather_yielded: bool,
    }

        impl<T> PinnedDrop for PipelineSink<T> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();

            // Before the fields drop: dropping `in_flight` fails every pending
            // request, and a caller woken by that must not read `false`.
            this.is_stream_closed.store(true, Ordering::Relaxed);

            // The read loop flushes on EOF. This covers a connection that closes without one:
            // killed, or its last handle dropped.
            flush_if_tracking(this.tracking_on, this.cache.as_deref());

            let push_manager = this.push_manager.load();
            let address = push_manager.get_address();

            if let Some(address) = address {
                if let Some(sync) = push_manager.get_synchronizer() {
                    let addresses = std::collections::HashSet::from([address.clone()]);
                    sync.remove_current_subscriptions_for_addresses(&addresses);
                }
            }
        }
    }
}

impl<T> PipelineSink<T>
where
    T: Stream<Item = ReadItem> + 'static,
{
    fn new<SinkItem>(
        sink_stream: T,
        push_manager: Arc<ArcSwap<PushManager>>,
        disconnect_notifier: Option<Box<dyn DisconnectNotifier>>,
        is_stream_closed: Arc<AtomicBool>,
        cache: Option<Arc<dyn GlideCache>>,
        tracking_on: Arc<AtomicBool>,
        progress: Arc<AtomicU64>,
    ) -> Self
    where
        T: Sink<SinkItem, Error = RedisError> + Stream<Item = ReadItem> + 'static,
    {
        PipelineSink {
            sink_stream,
            in_flight: VecDeque::new(),
            error: None,
            push_manager,
            disconnect_notifier,
            is_stream_closed,
            response_sync_lost: false,
            cache,
            tracking_on,
            progress,
            unflushed: 0,
            woken: 0,
            gather_yielded: false,
        }
    }

    // Read messages from the stream and send them back to the caller
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Result<(), ()>> {
        loop {
            let item = match ready!(self.as_mut().project().sink_stream.poll_next(cx)) {
                Some(result) => result,
                // The redis response stream is not going to produce any more items so we `Err`
                // to break out of the `forward` combinator and stop handling requests
                None => {
                    // Flush before glide hears about the disconnect and reconnects.
                    let this = self.as_mut().project();
                    flush_if_tracking(this.tracking_on, this.cache.as_deref());
                    // Before the notification and before `Err` is returned, which
                    // drops the in-flight senders: neither the notified checker nor a
                    // woken caller may read `false`.
                    self.is_stream_closed.store(true, Ordering::Relaxed);
                    // this is the right place to notify about the passive TCP disconnect
                    // In other places we cannot distinguish between the active destruction of MultiplexedConnection and passive disconnect
                    if let Some(disconnect_notifier) = self.as_mut().project().disconnect_notifier {
                        disconnect_notifier.notify_disconnect();
                    }
                    return Poll::Ready(Err(()));
                }
            };
            // A read error (the outer `Err`) is fatal to the stream (server
            // errors arrive as `Value::ServerError`, not `Err`), and `FramedRead`
            // yields `None` on the next poll. Store before the error reaches a
            // caller, as at EOF. A reply the codec returns as an error (the inner
            // `Err`, for a reply nested past the parser's limit) leaves the
            // stream in sync: the connection stays open and only that reply's
            // request fails.
            let item = match item {
                Ok(reply) => reply,
                Err(read_error) => {
                    self.is_stream_closed.store(true, Ordering::Relaxed);
                    Err(read_error)
                }
            };
            // A response (or push) arrived from the server: record liveness so
            // producers blocked on a full channel can tell "slow" from "dead".
            self.progress.fetch_add(1, Ordering::Relaxed);
            // A request leaves `in_flight` only when its last reply arrives: count it as a
            // caller woken by this read (see `poll_flush`). Pushes and partial pipeline
            // replies leave the length unchanged.
            let in_flight = self.in_flight.len();
            self.as_mut().send_result(item);
            if self.in_flight.len() < in_flight {
                *self.as_mut().project().woken += 1;
            }
        }
    }

    fn send_result(self: Pin<&mut Self>, result: RedisResult<Value>) {
        let self_ = self.project();

        // If response synchronization is lost, fail all requests
        if *self_.response_sync_lost {
            if let Some(entry) = self_.in_flight.pop_front() {
                let err = RedisError::from((
                    crate::ErrorKind::ProtocolDesync,
                    "Response synchronization lost - connection must be reestablished",
                ));
                entry.output.send(Err(err)).ok();
            }
            return;
        }

        if let Ok(res) = &result {
            if let Value::Push { kind, data: _data } = res {
                self_.push_manager.load().try_send_raw(res);
                if kind == &PushKind::Invalidate {
                    if let Some(cache) = self_.cache {
                        match _data.first() {
                            Some(Value::Array(keys)) => {
                                for key in keys {
                                    if let Value::BulkString(k) = key {
                                        cache.invalidate_server_assisted(k);
                                    } else if let Value::VerbatimString { text, .. } = key {
                                        cache.invalidate_server_assisted(text.as_bytes());
                                    }
                                }
                            }
                            Some(Value::Nil) => {
                                cache.flush_all_server_assisted();
                            }
                            None => { /* malformed push, ignore */ }
                            _ => {}
                        }
                    }
                }
                if !kind.has_reply() {
                    return;
                }
            }
        }

        let mut entry = match self_.in_flight.pop_front() {
            Some(entry) => entry,
            None => return,
        };

        // The first reply of a request (a command or a pipeline) sent after `ASKING` answers
        // `ASKING`; drop it before any aggregation, also when it is an error, as the request's
        // own replies follow.
        if entry.asking {
            entry.asking = false;
            self_.in_flight.push_front(entry);
            return;
        }

        // Handle fenced commands
        if entry.is_fenced {
            Self::handle_fenced_command(entry, result, self_.in_flight, self_.response_sync_lost);
            return;
        }

        match &mut entry.response_aggregate {
            ResponseAggregate::SingleCommand => {
                entry
                    .output
                    .send(result.and_then(|v| v.extract_error()))
                    .ok();
            }
            ResponseAggregate::Pipeline {
                expected_response_count,
                current_response_count,
                buffer,
                first_err,
                is_transaction,
            } => {
                match result {
                    Ok(Value::ServerError(err)) if *is_transaction => {
                        // In transactions, `count` is always 1 because the final result is a single array (`offset + count = expected_response_count`).
                        // If we receive a `ServerError` here, it means the error occurred between `MULTI` and `EXEC`.
                        // After `EXEC`, the response is always a single array of results, so any error at this stage must have happened before `EXEC` was sent.
                        // As a result, the entire transaction will be discarded (and can be retried).

                        // TODO #7654: Return an `ExecAbortError` with this error in its message.
                        if first_err.is_none() {
                            *first_err = Some(err.into());
                        }
                    }
                    Ok(item) => {
                        buffer.push(item);
                    }
                    Err(err) => {
                        if first_err.is_none() {
                            *first_err = Some(err);
                        }
                    }
                }

                *current_response_count += 1;
                if current_response_count < expected_response_count {
                    // Need to gather more response values
                    self_.in_flight.push_front(entry);
                    return;
                }

                let response = match first_err.take() {
                    Some(err) => Err(err),
                    None => Ok(Value::Array(std::mem::take(buffer))),
                };

                // `Err` means that the receiver was dropped in which case it does not
                // care about the output and we can continue by just dropping the value
                // and sender
                entry.output.send(response).ok();
            }
        }
    }
    /// Handles fenced command responses.
    ///
    /// Fenced commands are commands followed by a PING to ensure ordering.
    /// They receive two responses:
    /// 1. The actual command response (or error, or nothing in case there is no returned response)
    /// 2. PONG from the trailing PING
    ///
    /// This function is only called for commands where `is_fenced` is true.
    fn handle_fenced_command(
        mut entry: InFlight,
        result: RedisResult<Value>,
        in_flight: &mut VecDeque<InFlight>,
        response_sync_lost: &mut bool,
    ) {
        // Check if we already have a stored result (this is the second response - PONG)
        if let Some(stored_result) = entry.fenced_result.take() {
            Self::handle_fenced_second_response(entry, result, stored_result, response_sync_lost);
        } else {
            // This is the first response from the fenced command
            Self::handle_fenced_first_response(entry, result, in_flight);
        }
    }

    /// Handles the first response of a fenced command.
    fn handle_fenced_first_response(
        mut entry: InFlight,
        result: RedisResult<Value>,
        in_flight: &mut VecDeque<InFlight>,
    ) {
        match result {
            // Case 1: First response is PONG
            // This means the fenced command had no response
            Ok(Value::SimpleString(ref s)) if s == "PONG" || s == "pong" => {
                // Return Ok(Nil) to indicate success with no data
                entry.output.send(Ok(Value::Nil)).ok();
            }

            // Case 2: First response is an error
            // Store it and wait for PONG
            Err(err) => {
                entry.fenced_result = Some(Err(err));
                in_flight.push_front(entry);
            }

            // Case 3: First response is a value (not PONG)
            // Store it and wait for PONG
            Ok(value) => {
                entry.fenced_result = Some(Ok(value));
                in_flight.push_front(entry);
            }
        }
    }

    /// Handles the second response of a fenced command (should be PONG).
    fn handle_fenced_second_response(
        entry: InFlight,
        pong_result: RedisResult<Value>,
        stored_result: RedisResult<Value>,
        response_sync_lost: &mut bool,
    ) {
        // Verify we got PONG
        let is_pong = matches!(
            &pong_result,
            Ok(Value::SimpleString(s)) if s == "PONG"
        );

        if !is_pong {
            // Set the flag - all future commands will fail
            *response_sync_lost = true;

            log_error(
                "Fenced command",
                "CRITICAL: Expected PONG for fenced command but got unexpected response.
                Response synchronization lost. All commands will fail until reconnection.",
            );

            // Fail the current command
            let err = RedisError::from((
                crate::ErrorKind::ProtocolDesync,
                "Expected PONG for fenced command but received different response",
                format!("Response synchronization lost. Got: {:?}", pong_result),
            ));
            entry.output.send(Err(err)).ok();
            return;
        }

        // ✅ Got PONG as expected, return the stored result
        let final_result = stored_result.and_then(|v| v.extract_error());
        entry.output.send(final_result).ok();
    }
}

impl<SinkItem, T> Sink<PipelineMessage<SinkItem>> for PipelineSink<T>
where
    T: Sink<SinkItem, Error = RedisError> + Stream<Item = ReadItem> + 'static,
{
    type Error = ();

    // Retrieve incoming messages and write them to the sink
    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context,
    ) -> Poll<Result<(), Self::Error>> {
        match self.as_mut().project().sink_stream.poll_ready(cx) {
            Poll::Ready(Ok(())) => Ok(()).into(),
            Poll::Ready(Err(err)) => {
                *self.project().error = Some(err);
                Ok(()).into()
            }
            Poll::Pending => {
                // Write side is blocked (TCP send buffer full). Drain incoming
                // responses so the server can free its send buffer and unblock
                // our writes. Without this, a TCP deadlock occurs with large
                // payloads. See https://github.com/redis-rs/redis-rs/issues/1955.
                //
                // Note: upstream redis-rs calls poll_read unconditionally at the
                // top (before checking poll_ready). We only call it in the Pending
                // path because unconditional poll_read registers the read waker,
                // causing spurious wakeups that starve concurrent request
                // processing and exhaust the inflight request limit.
                if matches!(self.as_mut().poll_read(cx), Poll::Ready(Err(()))) {
                    return Poll::Ready(Err(()));
                }
                Poll::Pending
            }
        }
    }

    fn start_send(
        mut self: Pin<&mut Self>,
        PipelineMessage {
            input,
            output,
            pipeline_response_count,
            is_transaction,
            is_fenced,
            asking,
        }: PipelineMessage<SinkItem>,
    ) -> Result<(), Self::Error> {
        // A message was pulled from the channel into the sink, so a channel slot
        // just freed: the writer is making progress. Producers waiting on a full
        // channel use this as a liveness signal to tell backpressure from a dead
        // connection (see `send_recv`). It is recorded here — for every pulled
        // message, including the load-shed and error paths below, since a slot
        // frees regardless of outcome — as well as on response receipt, because
        // under sustained backpressure the `Forward` combinator keeps draining the
        // channel and starves the response-reading path.
        self.as_mut()
            .project()
            .progress
            .fetch_add(1, Ordering::Relaxed);
        // One of the callers woken by replies has sent its next request (see `poll_flush`).
        let woken = self.as_mut().project().woken;
        *woken = woken.saturating_sub(1);

        // If there is nothing to receive our output we do not need to send the message as it is
        // ambiguous whether the message will be sent anyway. Helps shed some load on the
        // connection.
        if output.is_closed() {
            return Ok(());
        }

        let self_ = self.as_mut().project();

        // A sink error, parked by `poll_ready` or returned by `start_send` below,
        // ends the driver. The flag is stored before the request is failed, so the
        // caller it wakes cannot read `false`.
        if let Some(err) = self_.error.take() {
            self_.is_stream_closed.store(true, Ordering::Relaxed);
            let _ = output.send(Err(err));
            return Err(());
        }

        // The flag is left to the destructor, which runs when this `Err` ends the
        // driver, so the caller woken here may read `false` until then.
        if *self_.response_sync_lost {
            let err = RedisError::from((
                crate::ErrorKind::ProtocolDesync,
                "Response synchronization lost - connection must be reestablished",
            ));
            let _ = output.send(Err(err));
            return Err(());
        }

        match self_.sink_stream.start_send(input) {
            Ok(()) => {
                let response_aggregate =
                    ResponseAggregate::new(pipeline_response_count, is_transaction);
                let entry = InFlight {
                    output,
                    response_aggregate,
                    is_fenced,
                    fenced_result: None,
                    asking,
                };

                // TODO #7666: Stop a request that never gets a reply (e.g. an empty command)
                // from shifting every later reply, e.g. by closing the connection when a request
                // times out.
                self_.in_flight.push_back(entry);
                *self_.unflushed += 1;
                Ok(())
            }
            Err(err) => {
                self_.is_stream_closed.store(true, Ordering::Relaxed);
                let _ = output.send(Err(err));
                Err(())
            }
        }
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context,
    ) -> Poll<Result<(), Self::Error>> {
        // Reply-driven gather. `Forward` flushes as soon as the channel is empty, so a flush
        // carries only the requests already queued when this task runs. On a multi-thread
        // runtime, when `poll_read` hands replies to N callers, the last one woken runs next
        // from the worker's LIFO slot, and its send puts this task in that slot, so this task
        // runs before the other N - 1 callers and flushes one request. At zero RTT that repeats:
        // about one request per write, and a server that answers each read at once keeps the
        // connection in that mode (measured locally: 0.7 server reads per GET instead of 0.03,
        // and 5x lower throughput, on one TLS connection with 128 tasks on 8 workers).
        // So while callers woken by the last replies have not sent their next request yet
        // (`woken`), a small flush first yields once: the self-wake puts this task at the back of
        // the worker's queue (tokio reschedules a task woken during its own poll as a yield), so
        // those callers usually run and send first, and the next poll drains the channel and
        // flushes. One yield per flush at most; a batch of `GATHER_MAX_BATCH` flushes at once.
        // A sequential caller gets one reply and sends one request, so `woken` is back at 0 and
        // it never yields; nor does a connection whose replies have not come (a blocking command,
        // pubsub). On a current-thread runtime the woken callers are queued ahead of this task
        // anyway and have sent by the time it runs. Cluster node connections get their requests
        // in batches from the cluster event loop, so `woken` rarely stays above 0 there.
        // A count left over from callers that do not send again (they gave up, or are done)
        // costs at most this one yield, before the next flush resets it.
        let this = self.as_mut().project();
        if *this.unflushed > 0
            && *this.unflushed < GATHER_MAX_BATCH
            && *this.woken > 0
            && !*this.gather_yielded
        {
            *this.gather_yielded = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let flush_result = self
            .as_mut()
            .project()
            .sink_stream
            .poll_flush(cx)
            .map_err(|err| {
                self.is_stream_closed.store(true, Ordering::Relaxed);
                self.as_mut().send_result(Err(err));
            })?;
        if flush_result.is_ready() {
            // The gather window ends with a flush that wrote requests. A flush with nothing to
            // write (the task woke to read) keeps the count of callers still to send.
            let this = self.as_mut().project();
            if *this.unflushed > 0 {
                *this.unflushed = 0;
                *this.woken = 0;
                *this.gather_yielded = false;
            }
            self.poll_read(cx)
        } else {
            // Flush is blocked (TCP send buffer full). Drain incoming responses
            // so the server can free its send buffer and unblock our writes.
            // Without this, a TCP deadlock occurs with large payloads.
            // See https://github.com/redis-rs/redis-rs/issues/1955.
            //
            // Note: upstream redis-rs calls poll_read unconditionally at the top
            // and removes the ready!/poll_read-after-flush pattern. We keep
            // poll_read only in the Pending path (and retain the post-flush
            // poll_read for throughput) because unconditional poll_read registers
            // the read waker on every call, causing spurious wakeups that starve
            // concurrent request processing and exhaust the inflight request
            // limit unique to valkey-glide.
            if matches!(self.as_mut().poll_read(cx), Poll::Ready(Err(()))) {
                return Poll::Ready(Err(()));
            }
            Poll::Pending
        }
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context,
    ) -> Poll<Result<(), Self::Error>> {
        // No new requests will come in after the first call to `close` but we need to complete any
        // in progress requests before closing
        if !self.in_flight.is_empty() {
            // `poll_flush` reads replies until the socket has nothing more to give, so it
            // returns Pending right after the last owed reply arrives, and nothing wakes
            // this task again. Only wait while replies are still owed.
            if self.as_mut().poll_flush(cx)?.is_pending() && !self.in_flight.is_empty() {
                return Poll::Pending;
            }
        }
        let this = self.as_mut().project();
        this.sink_stream.poll_close(cx).map_err(|err| {
            self.send_result(Err(err));
        })
    }
}

impl<SinkItem> Pipeline<SinkItem>
where
    SinkItem: Send + 'static,
{
    /// Default capacity of the bounded channel connecting request producers to the
    /// single pipeline writer task. Sized to the Little's Law steady-state inflight
    /// estimate (~50 requests; see the derivation above `DEFAULT_MAX_INFLIGHT_REQUESTS`
    /// in glide-core/src/client/mod.rs). The inflight limit itself
    /// (`DEFAULT_MAX_INFLIGHT_REQUESTS` = 1000) sits above this channel and provides
    /// burst headroom.
    const DEFAULT_BUFFER_SIZE: usize = 50;

    fn new<T>(
        sink_stream: T,
        disconnect_notifier: Option<Box<dyn DisconnectNotifier>>,
        cache: Option<Arc<dyn GlideCache>>,
    ) -> (Self, impl Future<Output = ()>)
    where
        T: Sink<SinkItem, Error = RedisError> + Stream<Item = ReadItem> + 'static,
        T: Send + 'static,
        T::Item: Send,
        T::Error: Send,
        T::Error: ::std::fmt::Debug,
    {
        Self::new_with_buffer_size(
            sink_stream,
            disconnect_notifier,
            cache,
            Self::DEFAULT_BUFFER_SIZE,
        )
    }

    /// Like [`Self::new`] but with an explicit capacity for the bounded channel
    /// connecting request producers to the writer task.
    ///
    /// This channel only becomes a bottleneck when the writer drains it more
    /// slowly than producers fill it — i.e. when the socket write path is blocked
    /// (full TCP send buffer), which happens under high latency and/or large
    /// payloads. A larger capacity raises burst headroom before producers block,
    /// at the cost of more memory held in the channel (≈ capacity × payload size)
    /// and weaker backpressure pacing of the writer task.
    fn new_with_buffer_size<T>(
        sink_stream: T,
        disconnect_notifier: Option<Box<dyn DisconnectNotifier>>,
        cache: Option<Arc<dyn GlideCache>>,
        buffer_size: usize,
    ) -> (Self, impl Future<Output = ()>)
    where
        T: Sink<SinkItem, Error = RedisError> + Stream<Item = ReadItem> + 'static,
        T: Send + 'static,
        T::Item: Send,
        T::Error: Send,
        T::Error: ::std::fmt::Debug,
    {
        let (sender, mut receiver) = mpsc::channel(buffer_size);
        let push_manager: Arc<ArcSwap<PushManager>> =
            Arc::new(ArcSwap::new(Arc::new(PushManager::default())));
        let is_stream_closed = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let tracking_on = Arc::new(AtomicBool::new(false));
        let sink = PipelineSink::new::<SinkItem>(
            sink_stream,
            push_manager.clone(),
            disconnect_notifier,
            is_stream_closed.clone(),
            cache,
            tracking_on.clone(),
            progress.clone(),
        );
        let (abort_handle, abort_registration) = AbortHandle::new_pair();
        let f = stream::poll_fn(move |cx| receiver.poll_recv(cx))
            .map(Ok)
            .forward(sink);
        let f = Abortable::new(f, abort_registration).map(|_| ());
        (
            Pipeline {
                sender,
                push_manager,
                is_stream_closed,
                progress,
                abort_handle,
                tracking_on,
            },
            f,
        )
    }

    // `None` means that the stream was out of items causing that poll loop to shut down.
    // `send_packed_command` calls `send_recv` directly, to pass the command's `asking` flag.
    #[cfg(test)]
    async fn send_single(
        &self,
        item: SinkItem,
        timeout: Duration,
        is_fenced: bool,
        is_blocking: bool,
    ) -> RedisResult<Value> {
        self.send_recv(item, None, timeout, true, is_fenced, is_blocking, false)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_recv(
        &self,
        input: SinkItem,
        // If `None`, this is a single request, not a pipeline of multiple requests.
        pipeline_response_count: Option<usize>,
        timeout: Duration,
        is_atomic: bool,
        is_fenced: bool,
        is_blocking: bool,
        // The input starts with `ASKING`, whose reply is discarded.
        asking: bool,
    ) -> Result<Value, RedisError> {
        let (sender, receiver) = oneshot::channel();

        // Acquire a slot in the bounded pipeline channel, distinguishing a
        // slow-but-live connection from a dead one. We poll for capacity in short
        // "liveness ticks" and watch the writer's progress counter (bumped when it
        // drains a message into the sink or receives a response). If consecutive
        // ticks elapse with the channel still full and NO progress, the writer is
        // stuck and the connection is treated as dead (FatalSendError), preserving
        // fast dead-connection detection (#5715). While progress continues the
        // channel is merely under backpressure, so we keep waiting up to the request
        // `timeout` rather than failing a live command (#5446).
        let liveness_tick = std::cmp::max(
            std::cmp::min(timeout, std::time::Duration::from_millis(100)),
            std::time::Duration::from_millis(1),
        );
        // Require consecutive no-progress ticks before declaring death, so a single
        // scheduling gap (e.g. the writer task not yet polled at startup) cannot
        // kill a live connection.
        const DEAD_TICKS: u32 = 2;
        let send_start = std::time::Instant::now();
        let mut no_progress_ticks = 0u32;
        // Fast path: if a channel slot is immediately available (the common,
        // non-contended case) take it without arming the liveness-timeout
        // machinery — no per-send timeout future, no atomic progress load. The
        // dead-connection/backpressure detection below is only required when the
        // channel is actually full, so keep the hot path bare.
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Closed(())) => {
                return Err(RedisError::from((
                    crate::ErrorKind::FatalSendError,
                    "Failed to send the request to the server",
                    "the pipeline writer task has terminated".to_string(),
                )));
            }
            // Channel full: fall back to the liveness-aware slow path (unchanged).
            Err(mpsc::error::TrySendError::Full(())) => loop {
                let progress_before = self.progress.load(Ordering::Relaxed);
                match tokio::time::timeout(liveness_tick, self.sender.reserve()).await {
                    Ok(Ok(permit)) => break permit,
                    Ok(Err(_closed)) => {
                        return Err(RedisError::from((
                            crate::ErrorKind::FatalSendError,
                            "Failed to send the request to the server",
                            "the pipeline writer task has terminated".to_string(),
                        )));
                    }
                    Err(_elapsed) => {
                        if send_start.elapsed() >= timeout {
                            // Backpressure outlasted the request's own timeout budget.
                            // Report a genuine timeout (NoRetry, is_timeout()), matching
                            // the receive-side timeout — not a fatal/reconnect send error.
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "Timed out waiting for pipeline send capacity",
                            )
                            .into());
                        }
                        if self.progress.load(Ordering::Relaxed) == progress_before {
                            no_progress_ticks += 1;
                            if no_progress_ticks >= DEAD_TICKS {
                                // No progress across consecutive ticks while the channel
                                // stays full: the writer is stuck, not merely slow.
                                return Err(RedisError::from((
                                    crate::ErrorKind::FatalSendError,
                                    "Pipeline channel full — connection likely dead",
                                )));
                            }
                        } else {
                            // A slot freed or a response arrived: backpressure, not
                            // death. Reset the dead-tick counter and keep waiting.
                            no_progress_ticks = 0;
                        }
                    }
                }
            },
        };
        permit.send(PipelineMessage {
            input,
            pipeline_response_count,
            output: sender,
            is_transaction: is_atomic,
            is_fenced,
            asking,
        });
        let send_elapsed = send_start.elapsed();
        let send_warn_threshold = std::cmp::min(timeout / 4, std::time::Duration::from_millis(500));
        if send_elapsed > send_warn_threshold {
            glide_logger::log_warn_rate_limited!(
                "pipeline",
                5,
                format!(
                    "pipeline.send() blocked for {:?} (threshold={:?}, response_timeout={:?})",
                    send_elapsed, send_warn_threshold, timeout
                )
            );
        }
        let recv_start = std::time::Instant::now();
        let recv_result = Runtime::locate().timeout(timeout, receiver).await;
        let recv_elapsed = recv_start.elapsed();
        // For blocking commands (e.g. XREAD BLOCK, BLPOP) the client intentionally
        // waits for a server-side event, so a long receive time is expected and not
        // indicative of a slow connection.  Since recv_elapsed cannot exceed the
        // request timeout, simply skip the warning for blocking commands rather than
        // padding the threshold.  For non-blocking commands, keep the original
        // heuristic (min(timeout/2, 5s)).
        let recv_warn_threshold = std::cmp::min(timeout / 2, std::time::Duration::from_secs(5));
        if !is_blocking && recv_elapsed > recv_warn_threshold {
            glide_logger::log_warn_rate_limited!(
                "pipeline",
                5,
                format!(
                    "Response wait took {:?} (threshold={:?}, response_timeout={:?})",
                    recv_elapsed, recv_warn_threshold, timeout
                )
            );
        }
        match recv_result {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => {
                // The `sender` was dropped, likely indicating a failure in the stream.
                // This error suggests that it's unclear whether the server received the request before the connection failed,
                // making it unsafe to retry. For example, retrying an INCR request could result in double increments.
                Err(RedisError::from((
                    crate::ErrorKind::FatalReceiveError,
                    "Failed to receive a response due to a fatal error",
                    err.to_string(),
                )))
            }
            Err(elapsed) => Err(elapsed.into()),
        }
    }

    /// Sets `PushManager` of Pipeline
    fn set_push_manager(&mut self, push_manager: PushManager) {
        self.push_manager.store(Arc::new(push_manager));
    }

    /// Whether the pipeline can no longer carry a request.
    ///
    /// Set by the sink before it fails a request on a write error, a read error
    /// or EOF, and before it notifies the EOF disconnect; by the sink's destructor
    /// before its in-flight requests are dropped (a driver that exits, is aborted
    /// or is dropped unfinished); and by [`Self::kill`].
    pub fn is_closed(&self) -> bool {
        self.is_stream_closed.load(Ordering::Relaxed)
    }

    /// Tears the connection down immediately by aborting the driver task.
    ///
    /// Dropping all `Pipeline` clones is not enough to close the socket: the driver's
    /// `poll_close` waits for every in-flight request to be answered first, so a blocking
    /// command (`XREADGROUP ... BLOCK`, `BLPOP`, ...) keeps the socket open until the server
    /// replies. Aborting the driver drops the sink and the underlying stream, which closes
    /// the socket and fails every pending request with a `FatalReceiveError`.
    pub fn kill(&self) {
        self.is_stream_closed.store(true, Ordering::Relaxed);
        self.abort_handle.abort();
    }

    /// Records that the server tracks keys for the client-side cache on this connection.
    fn set_tracking_on(&self) {
        self.tracking_on.store(true, Ordering::Release);
    }
}

/// A connection object which can be cloned, allowing requests to be be sent concurrently
/// on the same underlying connection (tcp/unix socket).
#[derive(Clone)]
pub struct MultiplexedConnection {
    pipeline: Pipeline<crate::cmd::SendBuf>,
    db: i64,
    response_timeout: Duration,
    protocol: ProtocolVersion,
    push_manager: PushManager,
    availability_zone: Option<String>,
    password: Option<String>,
    cache: Option<Arc<dyn GlideCache>>,
}

impl Debug for MultiplexedConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultiplexedConnection")
            .field("pipeline", &self.pipeline)
            .field("db", &self.db)
            .finish()
    }
}

impl MultiplexedConnection {
    /// Constructs a new `MultiplexedConnection` out of a `AsyncRead + AsyncWrite` object
    /// and a `ConnectionInfo`
    pub async fn new<C>(
        connection_info: &ConnectionInfo,
        stream: C,
        glide_connection_options: GlideConnectionOptions,
    ) -> RedisResult<(Self, impl Future<Output = ()>)>
    where
        C: Unpin + AsyncRead + AsyncWrite + Send + 'static,
    {
        Self::new_with_response_timeout(
            connection_info,
            stream,
            std::time::Duration::MAX,
            glide_connection_options,
        )
        .await
    }

    /// Constructs a new `MultiplexedConnection` out of a `AsyncRead + AsyncWrite` object
    /// and a `ConnectionInfo`. The new object will wait on operations for the given `response_timeout`.
    pub async fn new_with_response_timeout<C>(
        connection_info: &ConnectionInfo,
        stream: C,
        response_timeout: std::time::Duration,
        glide_connection_options: GlideConnectionOptions,
    ) -> RedisResult<(Self, impl Future<Output = ()>)>
    where
        C: Unpin + AsyncRead + AsyncWrite + Send + 'static,
    {
        let (mut pipeline, driver) = Pipeline::new(
            codec_over(stream),
            glide_connection_options.disconnect_notifier,
            connection_info.redis.cache.clone(),
        );
        let driver = Box::pin(driver);
        let pm = PushManager::new(
            glide_connection_options.push_sender,
            glide_connection_options.pubsub_synchronizer,
            Some(connection_info.addr.to_string()),
        );

        pipeline.set_push_manager(pm.clone());

        let mut con = MultiplexedConnection::builder(pipeline)
            .with_db(connection_info.redis.db)
            .with_response_timeout(response_timeout)
            .with_push_manager(pm)
            .with_protocol(connection_info.redis.protocol)
            .with_password(connection_info.redis.password.clone())
            .with_availability_zone(None)
            .with_cache(connection_info.redis.cache.clone())
            .build()
            .await?;

        let driver = {
            let auth = setup_connection(
                &connection_info.redis,
                &mut con,
                glide_connection_options.discover_az,
            );

            futures_util::pin_mut!(auth);

            match futures_util::future::select(auth, driver).await {
                futures_util::future::Either::Left((result, driver)) => {
                    result?;
                    driver
                }
                futures_util::future::Either::Right(((), _)) => {
                    return Err(RedisError::from((
                        crate::ErrorKind::IoError,
                        "Multiplexed connection driver unexpectedly terminated",
                    )));
                }
            }
        };
        // Setup succeeded, so it turned tracking on. A failed setup may have turned tracking
        // on too (it can fail later, on the AZ `INFO`), but that connection was never handed
        // out, so nothing in the cache came from it and closing it needn't flush.
        if connection_info.redis.server_assisted_cache {
            con.pipeline.set_tracking_on();
        }

        Ok((con, driver))
    }

    /// Sets the time that the multiplexer will wait for responses on operations before failing.
    pub fn set_response_timeout(&mut self, timeout: std::time::Duration) {
        self.response_timeout = timeout;
    }

    /// Closes the socket immediately, without waiting for in-flight requests to complete.
    ///
    /// Pending requests fail with `FatalReceiveError`; later requests fail with `FatalSendError`.
    /// The server sees the TCP close and discards any command that is blocked on this connection.
    pub fn kill(&self) {
        self.pipeline.kill();
    }

    /// Sends an already encoded (packed) command into the TCP socket and
    /// reads the single response from it.
    ///
    /// Takes `&self`: nothing here mutates the connection (the pipeline sender is
    /// shared by every clone), so a caller can send through a shared
    /// `Arc<MultiplexedConnection>` without cloning it.
    pub async fn send_packed_command(&self, cmd: &Cmd) -> RedisResult<Value> {
        let cache = self.cache.clone();

        if let Some(cache) = &cache {
            if let Some(lookup) = cache.get_cached_mget(cmd) {
                if lookup.is_complete() {
                    return lookup.into_value();
                }

                let mut misses_cmd = Cmd::with_capacity(lookup.missing_count() + 1, 4);
                misses_cmd.arg("MGET");
                for key in lookup.missing_keys() {
                    misses_cmd.arg(key);
                }
                misses_cmd
                    .set_span(cmd.span())
                    .set_fenced(cmd.is_fenced())
                    .set_asking(cmd.is_asking())
                    .set_is_blocking(cmd.is_blocking());
                misses_cmd.set_response_timeout(cmd.response_timeout());

                let response = self.send_packed_command_inner(&misses_cmd).await?;
                return cache.complete_cached_mget(lookup, response);
            }
        }

        // First try to get from cache. A cache miss registers a fill for this
        // key before the request is sent, so only that key's invalidation can
        // prevent the response from populating the cache.
        let cache_fill = if let Some(cache) = &cache {
            let (value, fill) = cache.get_cached_cmd_with_fill(cmd);
            if let Some(value) = value {
                return Ok(value);
            }
            fill
        } else {
            None
        };

        let result = self.send_packed_command_inner(cmd).await;

        // Store in cache if applicable
        if let (Some(cache), Some(fill)) = (&cache, cache_fill) {
            if let Ok(value) = &result {
                if *value != Value::Nil {
                    cache.complete_cached_cmd(cmd, value.clone(), fill);
                }
            }
        }
        result
    }

    async fn send_packed_command_inner(&self, cmd: &Cmd) -> RedisResult<Value> {
        let timeout = cmd.response_timeout().unwrap_or(self.response_timeout);
        let result = self
            .pipeline
            .send_recv(
                // Commands with no out-of-line payloads skip the segmented
                // representation entirely (see SendBuf::Contiguous).
                if cmd.has_out_of_line_args() {
                    crate::cmd::SendBuf::Segmented(cmd.get_packed_segments())
                } else {
                    crate::cmd::SendBuf::Contiguous(cmd.get_packed_command())
                },
                None,
                timeout,
                true,
                cmd.is_fenced(),
                cmd.is_blocking(),
                cmd.is_asking(),
            )
            .await;
        if self.protocol != ProtocolVersion::RESP2 {
            if let Err(e) = &result {
                if e.is_connection_dropped() {
                    // Notify the PushManager that the connection was lost
                    self.push_manager.try_send_raw(&Value::Push {
                        kind: PushKind::Disconnection,
                        data: vec![],
                    });
                }
            }
        }
        result
    }

    /// Sends multiple already encoded (packed) command into the TCP socket
    /// and reads `count` responses from it.  This is used to implement
    /// pipelining.
    ///
    /// A pipeline that starts with `ASKING` (`Pipeline::with_asking`) gets the reply to
    /// `ASKING` discarded before its replies are aggregated, as a single command sent after
    /// `ASKING` does, so `offset` and `count` do not count it and an `ASKING` error does not
    /// become the pipeline's error.
    pub async fn send_packed_commands(
        &mut self,
        cmd: &crate::Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<Value>> {
        let result = self
            .pipeline
            .send_recv(
                crate::cmd::SendBuf::Segmented(cmd.get_packed_pipeline_segments()),
                Some(offset + count),
                self.response_timeout,
                cmd.is_atomic(),
                false,
                false,
                cmd.is_asking(),
            )
            .await;

        if self.protocol != ProtocolVersion::RESP2 {
            if let Err(e) = &result {
                if e.is_connection_dropped() {
                    // Notify the PushManager that the connection was lost
                    self.push_manager.try_send_raw(&Value::Push {
                        kind: PushKind::Disconnection,
                        data: vec![],
                    });
                }
            }
        }
        let value = result?;
        match value {
            Value::Array(mut values) => {
                values.drain(..offset);
                Ok(values)
            }
            _ => Ok(vec![value]),
        }
    }

    /// Sets `PushManager` of connection
    pub async fn set_push_manager(&mut self, push_manager: PushManager) {
        self.push_manager = push_manager.clone();
        self.pipeline.set_push_manager(push_manager);
    }

    /// For external visibility (glide-core)
    pub fn get_availability_zone(&self) -> Option<String> {
        self.availability_zone.clone()
    }

    /// Replace the password used to authenticate with the server.
    /// If `None` is provided, the password will be removed.
    pub async fn update_connection_password(
        &mut self,
        password: Option<String>,
    ) -> RedisResult<Value> {
        self.password = password;
        Ok(Value::Okay)
    }

    /// Creates a new `MultiplexedConnectionBuilder` for constructing a `MultiplexedConnection`.
    pub(crate) fn builder(pipeline: Pipeline<crate::cmd::SendBuf>) -> MultiplexedConnectionBuilder {
        MultiplexedConnectionBuilder::new(pipeline)
    }

    /// Update the node address used for PubSub tracking.
    /// This updates both the Pipeline's shared PushManager and the local copy.
    pub fn update_push_manager_node_address(&mut self, address: String) {
        let updated_pm = self.push_manager.with_address(address);
        self.pipeline.set_push_manager(updated_pm.clone());
        self.push_manager = updated_pm;
    }
}

/// A builder for creating `MultiplexedConnection` instances.
pub struct MultiplexedConnectionBuilder {
    pipeline: Pipeline<crate::cmd::SendBuf>,
    db: Option<i64>,
    response_timeout: Option<Duration>,
    push_manager: Option<PushManager>,
    protocol: Option<ProtocolVersion>,
    password: Option<String>,
    /// Represents the node's availability zone
    availability_zone: Option<String>,
    /// Client-side cache
    cache: Option<Arc<dyn GlideCache>>,
}

impl MultiplexedConnectionBuilder {
    /// Creates a new builder with the required pipeline
    pub(crate) fn new(pipeline: Pipeline<crate::cmd::SendBuf>) -> Self {
        Self {
            pipeline,
            db: None,
            response_timeout: None,
            push_manager: None,
            protocol: None,
            password: None,
            availability_zone: None,
            cache: None,
        }
    }

    /// Sets the database index for the `MultiplexedConnectionBuilder`.
    pub fn with_db(mut self, db: i64) -> Self {
        self.db = Some(db);
        self
    }

    /// Sets the response timeout for the `MultiplexedConnectionBuilder`.
    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = Some(timeout);
        self
    }

    /// Sets the push manager for the `MultiplexedConnectionBuilder`.
    pub fn with_push_manager(mut self, push_manager: PushManager) -> Self {
        self.push_manager = Some(push_manager);
        self
    }

    /// Sets the protocol version for the `MultiplexedConnectionBuilder`.
    pub fn with_protocol(mut self, protocol: ProtocolVersion) -> Self {
        self.protocol = Some(protocol);
        self
    }

    /// Sets the password for the `MultiplexedConnectionBuilder`.
    pub fn with_password(mut self, password: Option<String>) -> Self {
        self.password = password;
        self
    }

    /// Sets the avazilability zone for the `MultiplexedConnectionBuilder`.
    pub fn with_availability_zone(mut self, az: Option<String>) -> Self {
        self.availability_zone = az;
        self
    }

    /// Sets the cache for the `MultiplexedConnectionBuilder`.
    pub fn with_cache(mut self, cache: Option<Arc<dyn GlideCache>>) -> Self {
        self.cache = cache;
        self
    }

    /// Builds and returns a new `MultiplexedConnection` instance using the configured settings.
    pub async fn build(self) -> RedisResult<MultiplexedConnection> {
        let db = self.db.unwrap_or_default();
        let response_timeout = self
            .response_timeout
            .unwrap_or(DEFAULT_CONNECTION_ATTEMPT_TIMEOUT);
        let push_manager = self.push_manager.unwrap_or_default();
        let protocol = self.protocol.unwrap_or_default();
        let password = self.password;

        let con = MultiplexedConnection {
            pipeline: self.pipeline,
            db,
            response_timeout,
            push_manager,
            protocol,
            password,
            availability_zone: self.availability_zone,
            cache: self.cache,
        };

        Ok(con)
    }
}

impl ConnectionLike for MultiplexedConnection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        (async move { self.send_packed_command(cmd).await }).boxed()
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a crate::Pipeline,
        offset: usize,
        count: usize,
        _pipeline_retry_strategy: Option<PipelineRetryStrategy>,
    ) -> RedisFuture<'a, Vec<Value>> {
        (async move { self.send_packed_commands(cmd, offset, count).await }).boxed()
    }

    fn get_db(&self) -> i64 {
        self.db
    }

    fn is_closed(&self) -> bool {
        self.pipeline.is_closed()
    }

    /// Get the node's availability zone
    fn get_az(&self) -> Option<String> {
        self.availability_zone.clone()
    }

    /// Set the node's availability zone
    fn set_az(&mut self, az: Option<String>) {
        self.availability_zone = az;
    }

    fn update_push_manager_node_address(&mut self, address: String) {
        MultiplexedConnection::update_push_manager_node_address(self, address);
    }
}
impl MultiplexedConnection {
    /// Subscribes to a new channel.
    pub async fn subscribe(&mut self, channel_name: String) -> RedisResult<()> {
        if self.protocol == ProtocolVersion::RESP2 {
            return Err(RedisError::from((
                crate::ErrorKind::InvalidClientConfig,
                "RESP3 is required for this command",
            )));
        }
        let mut cmd = cmd("SUBSCRIBE");
        cmd.arg(channel_name.clone());
        cmd.query_async::<_, ()>(self).await?;
        Ok(())
    }

    /// Unsubscribes from channel.
    pub async fn unsubscribe(&mut self, channel_name: String) -> RedisResult<()> {
        if self.protocol == ProtocolVersion::RESP2 {
            return Err(RedisError::from((
                crate::ErrorKind::InvalidClientConfig,
                "RESP3 is required for this command",
            )));
        }
        let mut cmd = cmd("UNSUBSCRIBE");
        cmd.arg(channel_name);
        cmd.query_async::<_, ()>(self).await?;
        Ok(())
    }

    /// Subscribes to a new channel with pattern.
    pub async fn psubscribe(&mut self, channel_pattern: String) -> RedisResult<()> {
        if self.protocol == ProtocolVersion::RESP2 {
            return Err(RedisError::from((
                crate::ErrorKind::InvalidClientConfig,
                "RESP3 is required for this command",
            )));
        }
        let mut cmd = cmd("PSUBSCRIBE");
        cmd.arg(channel_pattern.clone());
        cmd.query_async::<_, ()>(self).await?;
        Ok(())
    }

    /// Unsubscribes from channel pattern.
    pub async fn punsubscribe(&mut self, channel_pattern: String) -> RedisResult<()> {
        if self.protocol == ProtocolVersion::RESP2 {
            return Err(RedisError::from((
                crate::ErrorKind::InvalidClientConfig,
                "RESP3 is required for this command",
            )));
        }
        let mut cmd = cmd("PUNSUBSCRIBE");
        cmd.arg(channel_pattern);
        cmd.query_async::<_, ()>(self).await?;
        Ok(())
    }

    /// Returns `PushManager` of Connection, this method is used to subscribe/unsubscribe from Push types
    pub fn get_push_manager(&self) -> PushManager {
        self.push_manager.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{glide_cache::CacheConfig, lru_cache::new_lru_cache};
    use futures::channel::mpsc as futures_mpsc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use std::time::Duration;

    /// Turns an item a test stream's channel carries into a read-stream item:
    /// a reply is `Ok(Ok(..))`, and an `Err` is a read error, which ends the
    /// stream, as from the codec.
    fn as_read(item: Option<RedisResult<Value>>) -> Option<ReadItem> {
        item.map(|reply| reply.map(Ok))
    }

    /// A Sink+Stream where poll_ready/poll_flush return Pending when stall flag is set,
    /// simulating a dead TCP connection where the send buffer is full.
    struct StallingSink {
        stall: Arc<AtomicBool>,
        inner_tx: futures_mpsc::Sender<Vec<u8>>,
        inner_rx: futures_mpsc::Receiver<RedisResult<Value>>,
    }

    impl Stream for StallingSink {
        type Item = ReadItem;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.inner_rx).poll_next(cx).map(as_read)
        }
    }

    impl Sink<Vec<u8>> for StallingSink {
        type Error = RedisError;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.stall.load(Ordering::Relaxed) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Pin::new(&mut self.get_mut().inner_tx)
                .poll_ready(cx)
                .map_err(|e| {
                    RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
                })
        }

        fn start_send(mut self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
            Pin::new(&mut self.inner_tx).start_send(item).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
            })
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.stall.load(Ordering::Relaxed) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Pin::new(&mut self.inner_tx).poll_flush(cx).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
            })
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Pin::new(&mut self.inner_tx).poll_close(cx).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
            })
        }
    }

    struct ResponseSink {
        command_tx: mpsc::UnboundedSender<crate::cmd::SendBuf>,
        response_rx: futures_mpsc::Receiver<RedisResult<Value>>,
    }

    impl Stream for ResponseSink {
        type Item = ReadItem;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.response_rx).poll_next(cx).map(as_read)
        }
    }

    impl Sink<crate::cmd::SendBuf> for ResponseSink {
        type Error = RedisError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: crate::cmd::SendBuf) -> Result<(), Self::Error> {
            self.command_tx.send(item).map_err(|error| {
                RedisError::from((
                    crate::ErrorKind::IoError,
                    "mock send error",
                    error.to_string(),
                ))
            })
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    async fn assert_response_followed_by_invalidation_does_not_cache(
        command: Cmd,
        response: Value,
        invalidated_key: &'static [u8],
        expected_entry_count: u64,
    ) {
        let cache = new_lru_cache(CacheConfig {
            max_memory_bytes: 10_000,
            ttl: None,
            enable_metrics: true,
        });
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let (mut response_tx, response_rx) = futures_mpsc::channel(2);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, None, Some(cache.clone()));
        let driver = tokio::spawn(driver);
        let connection = MultiplexedConnection::builder(pipeline)
            .with_cache(Some(cache.clone()))
            .build()
            .await
            .unwrap();

        let request = tokio::spawn(async move { connection.send_packed_command(&command).await });
        command_rx.recv().await.expect("command must be sent");

        // Queue both frames before waking the driver. `poll_read` drains them in
        // one turn, so this reproduces an invalidation processed before the
        // waiting command task can populate the cache.
        response_tx.try_send(Ok(response)).unwrap();
        response_tx
            .try_send(Ok(Value::Push {
                kind: PushKind::Invalidate,
                data: vec![Value::Array(vec![Value::BulkString(
                    invalidated_key.to_vec().into(),
                )])],
            }))
            .unwrap();

        request.await.unwrap().unwrap();
        assert_eq!(
            cache.entry_count(),
            expected_entry_count,
            "cache fill did not match the invalidation scope"
        );

        driver.abort();
    }

    fn sent_bytes(buf: crate::cmd::SendBuf) -> Vec<u8> {
        match buf {
            crate::cmd::SendBuf::Contiguous(bytes) => bytes,
            crate::cmd::SendBuf::Segmented(segments) => segments.to_contiguous(),
        }
    }

    /// A connection over `ResponseSink`, with the channels that see its writes and feed it
    /// replies.
    async fn connection_over_response_sink(
        response_timeout: Duration,
    ) -> (
        MultiplexedConnection,
        mpsc::UnboundedReceiver<crate::cmd::SendBuf>,
        futures_mpsc::Sender<RedisResult<Value>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (response_tx, response_rx) = futures_mpsc::channel(8);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, None, None);
        let driver = tokio::spawn(driver);
        let connection = MultiplexedConnection::builder(pipeline)
            .with_response_timeout(response_timeout)
            .build()
            .await
            .unwrap();
        (connection, command_rx, response_tx, driver)
    }

    /// A connection that decodes the bytes written to the returned stream end
    /// through production's codec ([`codec_over`]), without the connection
    /// setup.
    async fn connection_over_bytes() -> (
        MultiplexedConnection,
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<()>,
    ) {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let (pipeline, driver) = Pipeline::new(codec_over(client_end), None, None);
        let driver = tokio::spawn(driver);
        let connection = MultiplexedConnection::builder(pipeline)
            .with_response_timeout(Duration::from_secs(5))
            .build()
            .await
            .unwrap();
        (connection, server_end, driver)
    }

    /// Sends `GET key` on a clone of `connection`, fenced or not, and returns
    /// once `server` has read it (and the fence's `PING`), so requests reach
    /// the server in the order sent.
    async fn send_get(
        connection: &MultiplexedConnection,
        server: &mut tokio::io::DuplexStream,
        key: &str,
        fenced: bool,
    ) -> tokio::task::JoinHandle<RedisResult<Value>> {
        use tokio::io::AsyncReadExt;
        let mut command = crate::cmd("GET");
        command.arg(key).set_fenced(fenced);
        // The packed command includes a fenced command's `PING`.
        let mut sent = vec![0; command.get_packed_command().len()];
        let connection = connection.clone();
        let request = tokio::spawn(async move { connection.send_packed_command(&command).await });
        server.read_exact(&mut sent).await.unwrap();
        request
    }

    /// A reply nested past the parser's depth limit fails only its own
    /// request: the request after it gets its own reply, and the connection
    /// stays open. A reply exactly at the limit decodes.
    #[tokio::test]
    async fn test_too_deep_reply_fails_only_its_own_request() {
        use tokio::io::AsyncWriteExt;
        let limit = crate::parser::MAX_RECURSE_DEPTH;
        for agg in *b"*%~" {
            let (connection, mut server, driver) = connection_over_bytes().await;
            let deep = send_get(&connection, &mut server, "deep", false).await;
            let next = send_get(&connection, &mut server, "next", false).await;
            let at_limit = send_get(&connection, &mut server, "at_limit", false).await;

            let mut replies = crate::parser::complete_nested(agg, limit + 1);
            replies.extend_from_slice(b"+OK\r\n");
            replies.extend_from_slice(&crate::parser::complete_nested(agg, limit));
            server.write_all(&replies).await.unwrap();

            let err = deep.await.unwrap().unwrap_err();
            assert_eq!(
                err.kind(),
                crate::ErrorKind::ResponseError,
                "{:?}: {err:?}",
                agg as char
            );
            assert_eq!(next.await.unwrap(), Ok(Value::Okay), "{:?}", agg as char);
            assert!(at_limit.await.unwrap().is_ok(), "{:?}", agg as char);

            let after = send_get(&connection, &mut server, "after", false).await;
            server.write_all(b"$5\r\nafter\r\n").await.unwrap();
            assert_eq!(
                after.await.unwrap(),
                Ok(Value::BulkString(b"after".to_vec().into()))
            );
            assert!(!driver.is_finished(), "the connection must stay open");
            assert!(
                !connection.is_closed(),
                "the connection must not read closed"
            );
        }
    }

    /// A fenced command whose reply is too deep gets the error once the
    /// fence's `PONG` (which follows that reply) arrives, and the connection
    /// stays in sync.
    #[tokio::test]
    async fn test_too_deep_reply_to_a_fenced_command_keeps_the_connection_in_sync() {
        use tokio::io::AsyncWriteExt;
        let (connection, mut server, driver) = connection_over_bytes().await;
        let fenced = send_get(&connection, &mut server, "deep", true).await;
        let mut replies =
            crate::parser::complete_nested(b'*', crate::parser::MAX_RECURSE_DEPTH + 1);
        replies.extend_from_slice(b"+PONG\r\n");
        server.write_all(&replies).await.unwrap();
        let err = fenced.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResponseError, "{err:?}");

        let after = send_get(&connection, &mut server, "after", false).await;
        server.write_all(b"$5\r\nafter\r\n").await.unwrap();
        assert_eq!(
            after.await.unwrap(),
            Ok(Value::BulkString(b"after".to_vec().into()))
        );
        assert!(!driver.is_finished(), "the connection must stay open");
        assert!(
            !connection.is_closed(),
            "the connection must not read closed"
        );
    }

    /// A too-deep reply anywhere in a batch fails the whole batch, once all of
    /// its replies have arrived, and the next request gets its own reply: the
    /// batch takes exactly its own frames. A transaction whose `EXEC` reply is
    /// too deep fails the same way.
    #[tokio::test]
    async fn test_too_deep_reply_in_a_batch_fails_the_batch_and_keeps_the_connection_in_sync() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let deep = crate::parser::complete_nested(b'*', crate::parser::MAX_RECURSE_DEPTH + 1);
        let ok = b"+OK\r\n".to_vec();
        let queued = b"+QUEUED\r\n".to_vec();
        let mut pipeline = crate::pipe();
        pipeline.get("a").get("b").get("c");
        let mut transaction = crate::pipe();
        transaction.atomic().get("a").get("b");
        for (case, batch, offset, count, replies) in [
            ("middle", &pipeline, 0, 3, [&ok, &deep, &ok].as_slice()),
            ("last", &pipeline, 0, 3, &[&ok, &ok, &deep]),
            (
                "transaction",
                &transaction,
                3,
                1,
                &[&ok, &queued, &queued, &deep],
            ),
        ] {
            let (connection, mut server, driver) = connection_over_bytes().await;
            let mut sent = vec![0; batch.get_packed_pipeline().len()];
            let mut sender = connection.clone();
            let batch = batch.clone();
            let request =
                tokio::spawn(
                    async move { sender.send_packed_commands(&batch, offset, count).await },
                );
            server.read_exact(&mut sent).await.unwrap();
            for reply in replies {
                server.write_all(reply).await.unwrap();
            }
            let err = request.await.unwrap().expect_err(case);
            assert_eq!(
                err.kind(),
                crate::ErrorKind::ResponseError,
                "{case}: {err:?}"
            );

            let after = send_get(&connection, &mut server, "after", false).await;
            server.write_all(b"$5\r\nafter\r\n").await.unwrap();
            assert_eq!(
                after.await.unwrap(),
                Ok(Value::BulkString(b"after".to_vec().into())),
                "{case}"
            );
            assert!(
                !driver.is_finished(),
                "{case}: the connection must stay open"
            );
            assert!(
                !connection.is_closed(),
                "{case}: the connection must not read closed"
            );
        }
    }

    /// A connection whose driver exited on a protocol desync reads closed. The
    /// driver is spawned and awaited as a caller would, so this also covers the
    /// drop of the finished driver future.
    #[tokio::test]
    async fn desync_failure_marks_the_connection_closed_once_the_driver_exits() {
        let (connection, mut command_rx, mut response_tx, driver) =
            connection_over_response_sink(Duration::from_secs(5)).await;

        let fenced = tokio::spawn({
            let connection = connection.clone();
            async move {
                let mut command = crate::cmd("GET");
                command.arg("key").set_fenced(true);
                connection.send_packed_command(&command).await
            }
        });
        command_rx
            .recv()
            .await
            .expect("fenced command must be sent");
        response_tx
            .try_send(Ok(Value::BulkString(b"value".to_vec().into())))
            .unwrap();
        response_tx.try_send(Ok(Value::Okay)).unwrap();
        let desynced = fenced
            .await
            .unwrap()
            .expect_err("a fence answered with something other than PONG must fail");
        assert_eq!(desynced.kind(), crate::ErrorKind::ProtocolDesync);

        let next = connection
            .send_packed_command(&crate::cmd("PING"))
            .await
            .expect_err("a command after a desync must fail");
        assert_eq!(next.kind(), crate::ErrorKind::ProtocolDesync);
        tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("driver must exit after failing a command on a desynced connection")
            .expect("driver task must not panic");

        assert!(connection.is_closed());
    }

    /// A waker that records `flag` the first time it is woken. `oneshot::Sender::send`
    /// wakes the registered receiver synchronously, so the recorded value is what a
    /// caller woken by the request's failure would read.
    struct FlagAtWake {
        flag: Arc<AtomicBool>,
        seen: std::sync::Mutex<Option<bool>>,
    }

    impl std::task::Wake for FlagAtWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.seen
                .lock()
                .unwrap()
                .get_or_insert_with(|| self.flag.load(Ordering::Relaxed));
        }
    }

    fn noop_context() -> Context<'static> {
        Context::from_waker(futures_util::task::noop_waker_ref())
    }

    /// One request sent to a `PipelineSink` driven by hand, with `FlagAtWake`
    /// registered on its reply.
    struct SentRequest {
        sent: Result<(), ()>,
        reply: oneshot::Receiver<RedisResult<Value>>,
        at_wake: Arc<FlagAtWake>,
    }

    impl SentRequest {
        fn new<T, SinkItem>(sink_stream: T, input: SinkItem) -> (Pin<Box<PipelineSink<T>>>, Self)
        where
            T: Sink<SinkItem, Error = RedisError> + Stream<Item = ReadItem> + 'static,
        {
            let is_stream_closed = Arc::new(AtomicBool::new(false));
            let mut sink = Box::pin(PipelineSink::new::<SinkItem>(
                sink_stream,
                Arc::new(ArcSwap::new(Arc::new(PushManager::default()))),
                None,
                is_stream_closed.clone(),
                None,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicU64::new(0)),
            ));
            assert!(matches!(
                sink.as_mut().poll_ready(&mut noop_context()),
                Poll::Ready(Ok(()))
            ));

            let (output, mut reply) = oneshot::channel();
            let at_wake = Arc::new(FlagAtWake {
                flag: is_stream_closed,
                seen: std::sync::Mutex::new(None),
            });
            let reply_waker = std::task::Waker::from(at_wake.clone());
            assert!(
                Pin::new(&mut reply)
                    .poll(&mut Context::from_waker(&reply_waker))
                    .is_pending(),
                "the reply waker must be registered before the request is failed"
            );

            let sent = sink.as_mut().start_send(PipelineMessage {
                input,
                output,
                pipeline_response_count: None,
                is_transaction: false,
                is_fenced: false,
                asking: false,
            });
            (
                sink,
                Self {
                    sent,
                    reply,
                    at_wake,
                },
            )
        }

        fn assert_closed_at_wake(&self) {
            assert_eq!(
                *self.at_wake.seen.lock().unwrap(),
                Some(true),
                "the caller woken by the failure must read is_closed() == true"
            );
        }

        fn assert_failed_after_closed(mut self) {
            assert!(
                matches!(self.reply.try_recv(), Ok(Err(_))),
                "the request must be answered with an error"
            );
            self.assert_closed_at_wake();
        }

        fn assert_dropped_after_closed(mut self) {
            assert!(
                matches!(
                    self.reply.try_recv(),
                    Err(oneshot::error::TryRecvError::Closed)
                ),
                "the request's reply sender must be dropped unanswered"
            );
            self.assert_closed_at_wake();
        }
    }

    fn ping() -> crate::cmd::SendBuf {
        crate::cmd::SendBuf::from(crate::cmd("PING").get_packed_command())
    }

    /// A driver dropped unfinished fails its in-flight requests by dropping their
    /// reply senders, with no error path run first.
    #[test]
    fn dropped_sink_marks_closed_before_in_flight_requests_are_failed() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (_response_tx, response_rx) = futures_mpsc::channel(1);
        let (sink, request) = SentRequest::new(
            ResponseSink {
                command_tx,
                response_rx,
            },
            ping(),
        );
        assert!(request.sent.is_ok(), "the request must be in flight");

        drop(sink);

        request.assert_dropped_after_closed();
    }

    /// `ResponseSink::poll_ready` is always ready, so the failure comes from
    /// `start_send`.
    #[test]
    fn start_send_failure_marks_closed_before_the_request_is_failed() {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (_response_tx, response_rx) = futures_mpsc::channel(1);
        drop(command_rx);
        let (_sink, request) = SentRequest::new(
            ResponseSink {
                command_tx,
                response_rx,
            },
            ping(),
        );

        assert!(request.sent.is_err(), "the sink error must end the driver");
        request.assert_failed_after_closed();
    }

    /// `StallingSink::poll_ready` fails once its receiver is gone, so the error is
    /// parked in `PipelineSink::error` and taken by `start_send`.
    #[test]
    fn poll_ready_failure_marks_closed_before_the_request_is_failed() {
        let (inner_tx, inner_rx) = futures_mpsc::channel(1);
        let (_response_tx, response_rx) = futures_mpsc::channel(1);
        drop(inner_rx);
        let (_sink, request) = SentRequest::new(
            StallingSink {
                stall: Arc::new(AtomicBool::new(false)),
                inner_tx,
                inner_rx: response_rx,
            },
            crate::cmd("PING").get_packed_command(),
        );

        assert!(request.sent.is_err(), "the sink error must end the driver");
        request.assert_failed_after_closed();
    }

    /// The write fails in `poll_flush`, when `VectoredSink` drains its queue into
    /// a stream whose peer is gone, so the request is in flight by then.
    #[test]
    fn flush_failure_marks_closed_before_the_request_is_failed() {
        let (ours, peer) = tokio::io::duplex(64);
        drop(peer);
        let (mut sink, request) = SentRequest::new(
            SplitSinkStream {
                read: stream::pending(),
                write: VectoredSink::new(ours),
            },
            ping(),
        );
        assert!(request.sent.is_ok(), "the request must be in flight");

        let flushed = sink.as_mut().poll_flush(&mut noop_context());

        assert!(
            matches!(flushed, Poll::Ready(Err(()))),
            "the flush error must end the driver"
        );
        request.assert_failed_after_closed();
    }

    /// `ResponseSink`'s stream does not end after an `Err` item, so the only store
    /// that can run here is the one in `poll_read`'s error arm.
    #[test]
    fn read_error_marks_closed_before_the_request_is_failed() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (mut response_tx, response_rx) = futures_mpsc::channel(1);
        let (mut sink, request) = SentRequest::new(
            ResponseSink {
                command_tx,
                response_rx,
            },
            ping(),
        );
        assert!(request.sent.is_ok(), "the request must be in flight");
        response_tx
            .try_send(Err(RedisError::from(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))))
            .unwrap();

        assert!(sink.as_mut().poll_read(&mut noop_context()).is_pending());

        request.assert_failed_after_closed();
    }

    fn asking_get(key: &str, fenced: bool) -> Cmd {
        let mut command = crate::cmd("GET");
        command.arg(key).set_fenced(fenced).set_asking(true);
        command
    }

    /// A command sent with `ASKING` is one write; the reply to `ASKING` (and the fence's
    /// `PONG`) are discarded, and the next request gets the next reply.
    #[tokio::test]
    async fn test_asking_command_discards_exactly_the_asking_reply() {
        let asking_replies = [
            Ok(Value::Okay),
            Err(RedisError::from((
                crate::ErrorKind::ResponseError,
                "asking failed",
            ))),
            Ok(Value::ServerError(
                crate::types::ServerError::ExtensionError {
                    code: "ERR".to_string(),
                    detail: Some("asking failed".to_string()),
                },
            )),
        ];
        for (fenced, asking_reply) in [false, true]
            .into_iter()
            .flat_map(|fenced| asking_replies.iter().map(move |reply| (fenced, reply)))
        {
            let (connection, mut command_rx, mut response_tx, driver) =
                connection_over_response_sink(Duration::from_secs(5)).await;

            let asked = connection.clone();
            let first = tokio::spawn(async move {
                asked
                    .send_packed_command(&asking_get("asked", fenced))
                    .await
            });
            let sent = sent_bytes(command_rx.recv().await.expect("first write"));
            assert_eq!(sent, asking_get("asked", fenced).get_packed_command());
            assert!(sent.starts_with(b"*1\r\n$6\r\nASKING\r\n*2\r\n$3\r\nGET\r\n"));

            let plain = connection.clone();
            let second = tokio::spawn(async move {
                let mut command = crate::cmd("GET");
                command.arg("plain");
                plain.send_packed_command(&command).await
            });
            let sent = sent_bytes(command_rx.recv().await.expect("second write"));
            assert!(sent.starts_with(b"*2\r\n$3\r\nGET\r\n"));

            response_tx
                .try_send(match asking_reply {
                    Ok(value) => Ok(value.clone()),
                    Err(error) => Err(error.clone_mostly("asking failed")),
                })
                .unwrap();
            response_tx
                .try_send(Ok(Value::BulkString(b"asked".to_vec().into())))
                .unwrap();
            if fenced {
                response_tx
                    .try_send(Ok(Value::SimpleString("PONG".into())))
                    .unwrap();
            }
            response_tx
                .try_send(Ok(Value::BulkString(b"plain".to_vec().into())))
                .unwrap();

            assert_eq!(
                first.await.unwrap(),
                Ok(Value::BulkString(b"asked".to_vec().into())),
                "fenced={fenced} asking_reply={asking_reply:?}"
            );
            assert_eq!(
                second.await.unwrap(),
                Ok(Value::BulkString(b"plain".to_vec().into())),
                "fenced={fenced} asking_reply={asking_reply:?}"
            );
            driver.abort();
        }
    }

    /// The replies `ASKING` may get: OK, an error, or a server error (e.g. `NOPERM`).
    #[cfg(feature = "cluster-async")]
    const ASKING_REPLY_KINDS: usize = 3;

    #[cfg(feature = "cluster-async")]
    fn asking_reply(index: usize) -> RedisResult<Value> {
        match index {
            0 => Ok(Value::Okay),
            1 => Err(RedisError::from((
                crate::ErrorKind::ResponseError,
                "asking failed",
            ))),
            _ => Ok(Value::ServerError(crate::types::ServerError::KnownError {
                kind: crate::types::ServerErrorKind::PermissionDenied,
                detail: Some("asking failed".to_string()),
            })),
        }
    }

    /// `MULTI`, `SET k v`, `GET k`, `EXEC`, with `ASKING` packed first; the caller reads the
    /// `EXEC` reply at `offset` 3, as without `ASKING`.
    #[cfg(feature = "cluster-async")]
    fn asking_transaction() -> crate::Pipeline {
        let mut pipeline = crate::pipe();
        pipeline.atomic().set("k", "v").get("k");
        pipeline.with_asking()
    }

    #[cfg(feature = "cluster-async")]
    fn queued() -> RedisResult<Value> {
        Ok(Value::SimpleString("QUEUED".into()))
    }

    /// A transaction sent with `ASKING` is one write. The reply to `ASKING` is discarded
    /// before aggregation, whether it is OK, an error or a server error, with a push frame
    /// after it or not, and also when the caller has gone away; the caller gets the `EXEC`
    /// reply, and the next request gets the next reply.
    #[cfg(feature = "cluster-async")]
    #[tokio::test]
    async fn test_asking_transaction_discards_exactly_the_asking_reply() {
        for index in 0..ASKING_REPLY_KINDS {
            for (push, caller_gone) in [(false, false), (true, false), (false, true)] {
                let case = format!("asking_reply={index} push={push} caller_gone={caller_gone}");
                let (connection, mut command_rx, mut response_tx, driver) =
                    connection_over_response_sink(Duration::from_secs(5)).await;

                let mut asked = connection.clone();
                let first = tokio::spawn(async move {
                    asked
                        .send_packed_commands(&asking_transaction(), 3, 1)
                        .await
                });
                let sent = sent_bytes(command_rx.recv().await.expect("first write"));
                assert_eq!(sent, asking_transaction().get_packed_pipeline(), "{case}");
                assert!(
                    sent.starts_with(b"*1\r\n$6\r\nASKING\r\n*1\r\n$5\r\nMULTI\r\n"),
                    "{case}"
                );

                let plain = connection.clone();
                let second = tokio::spawn(async move {
                    let mut command = crate::cmd("GET");
                    command.arg("plain");
                    plain.send_packed_command(&command).await
                });
                let sent = sent_bytes(command_rx.recv().await.expect("second write"));
                assert!(sent.starts_with(b"*2\r\n$3\r\nGET\r\n"), "{case}");

                // The caller of the transaction goes away after the write, before any reply.
                let first = if caller_gone {
                    first.abort();
                    assert!(first.await.unwrap_err().is_cancelled(), "{case}");
                    None
                } else {
                    Some(first)
                };

                let exec = Value::Array(vec![Value::Okay, Value::BulkString(b"v".to_vec().into())]);
                let mut replies = vec![asking_reply(index)];
                if push {
                    replies.push(Ok(Value::Push {
                        kind: PushKind::Invalidate,
                        data: vec![Value::Array(vec![Value::BulkString(b"x".to_vec().into())])],
                    }));
                }
                replies.extend([
                    Ok(Value::Okay),
                    queued(),
                    queued(),
                    Ok(exec.clone()),
                    Ok(Value::BulkString(b"plain".to_vec().into())),
                ]);
                for reply in replies {
                    response_tx.try_send(reply).unwrap();
                }

                if let Some(first) = first {
                    assert_eq!(first.await.unwrap(), Ok(vec![exec]), "{case}");
                }
                assert_eq!(
                    second.await.unwrap(),
                    Ok(Value::BulkString(b"plain".to_vec().into())),
                    "{case}"
                );
                driver.abort();
            }
        }
    }

    /// Sends a plain `GET` on `connection` after a transaction has ended, feeds it one reply,
    /// and checks it gets that reply, so the transaction consumed exactly its own replies.
    #[cfg(feature = "cluster-async")]
    async fn assert_next_request_gets_its_own_reply(
        connection: &mut MultiplexedConnection,
        command_rx: &mut mpsc::UnboundedReceiver<crate::cmd::SendBuf>,
        response_tx: &mut futures_mpsc::Sender<RedisResult<Value>>,
        case: &str,
    ) {
        let next = connection.clone();
        let request = tokio::spawn(async move {
            let mut command = crate::cmd("GET");
            command.arg("next");
            next.send_packed_command(&command).await
        });
        let sent = sent_bytes(command_rx.recv().await.expect("next write"));
        assert!(sent.starts_with(b"*2\r\n$3\r\nGET\r\n"), "{case}");
        response_tx
            .try_send(Ok(Value::BulkString(b"next".to_vec().into())))
            .unwrap();
        assert_eq!(
            request.await.unwrap(),
            Ok(Value::BulkString(b"next".to_vec().into())),
            "{case}"
        );
    }

    /// With the reply to `ASKING` discarded, an error between `MULTI` and `EXEC` (including
    /// a `-ASK` or `-MOVED` redirect, which the cluster client acts on), or `EXECABORT`,
    /// still reaches the caller, rather than the `ASKING` reply, and the next request on the
    /// connection gets its own reply.
    #[cfg(feature = "cluster-async")]
    #[tokio::test]
    async fn test_asking_transaction_still_reports_the_transaction_error() {
        use crate::types::ServerErrorKind;
        fn server_error(kind: ServerErrorKind, detail: &str) -> RedisResult<Value> {
            Ok(Value::ServerError(crate::types::ServerError::KnownError {
                kind,
                detail: Some(detail.to_string()),
            }))
        }
        fn execabort() -> RedisResult<Value> {
            server_error(
                ServerErrorKind::ExecAbortError,
                "Transaction discarded because of previous errors.",
            )
        }
        // The first queued command answers `error`; the transaction is aborted.
        fn queued_error(error: RedisResult<Value>) -> Vec<RedisResult<Value>> {
            vec![Ok(Value::Okay), error, queued(), execabort()]
        }
        // The replies after `ASKING`'s, the error the caller must get, and the redirect it
        // carries, if any.
        type ErrorCase = (
            Vec<RedisResult<Value>>,
            crate::ErrorKind,
            &'static str,
            Option<(&'static str, u16)>,
        );
        let cases: [ErrorCase; 4] = [
            // An error between `MULTI` and `EXEC`: the first error is returned.
            (
                queued_error(server_error(
                    ServerErrorKind::ResponseError,
                    "unknown command",
                )),
                crate::ErrorKind::ResponseError,
                "unknown command",
                None,
            ),
            // A redirect between `MULTI` and `EXEC`.
            (
                queued_error(server_error(ServerErrorKind::Ask, "3999 127.0.0.1:6381")),
                crate::ErrorKind::Ask,
                "3999 127.0.0.1:6381",
                Some(("127.0.0.1:6381", 3999)),
            ),
            (
                queued_error(server_error(ServerErrorKind::Moved, "3999 127.0.0.1:6380")),
                crate::ErrorKind::Moved,
                "3999 127.0.0.1:6380",
                Some(("127.0.0.1:6380", 3999)),
            ),
            // `EXEC` itself answers `EXECABORT`.
            (
                vec![Ok(Value::Okay), queued(), queued(), execabort()],
                crate::ErrorKind::ExecAbortError,
                "Transaction discarded",
                None,
            ),
        ];
        for index in 0..ASKING_REPLY_KINDS {
            for (replies, kind, detail, redirect) in &cases {
                let case = format!("asking_reply={index} expected={kind:?}");
                let (connection, mut command_rx, mut response_tx, driver) =
                    connection_over_response_sink(Duration::from_secs(5)).await;
                let mut asked = connection.clone();
                let request = tokio::spawn(async move {
                    asked
                        .send_packed_commands(&asking_transaction(), 3, 1)
                        .await
                });
                command_rx.recv().await.expect("write");
                response_tx.try_send(asking_reply(index)).unwrap();
                for reply in replies {
                    response_tx
                        .try_send(match reply {
                            Ok(value) => Ok(value.clone()),
                            Err(error) => Err(error.clone_mostly("reply")),
                        })
                        .unwrap();
                }
                let error = request.await.unwrap().unwrap_err();
                assert_eq!(error.kind(), *kind, "{case}: {error:?}");
                assert!(error.to_string().contains(detail), "{case}: {error:?}");
                assert_eq!(error.redirect_node(), *redirect, "{case}: {error:?}");
                assert!(
                    !error.to_string().contains("asking failed"),
                    "{case}: {error:?}"
                );
                let mut connection = connection;
                assert_next_request_gets_its_own_reply(
                    &mut connection,
                    &mut command_rx,
                    &mut response_tx,
                    &case,
                )
                .await;
                driver.abort();
            }
        }
    }

    /// With the reply to `ASKING` discarded, an `EXEC` that returns Nil (a `WATCH` abort)
    /// reaches the caller as Nil, whatever `ASKING` was answered, and the next request on
    /// the connection gets its own reply.
    #[cfg(feature = "cluster-async")]
    #[tokio::test]
    async fn test_asking_transaction_returns_a_watch_abort() {
        for index in 0..ASKING_REPLY_KINDS {
            let case = format!("asking_reply={index}");
            let (mut connection, mut command_rx, mut response_tx, driver) =
                connection_over_response_sink(Duration::from_secs(5)).await;
            let mut asked = connection.clone();
            let request = tokio::spawn(async move {
                asked
                    .send_packed_commands(&asking_transaction(), 3, 1)
                    .await
            });
            command_rx.recv().await.expect("write");
            for reply in [
                asking_reply(index),
                Ok(Value::Okay),
                queued(),
                queued(),
                Ok(Value::Nil),
            ] {
                response_tx.try_send(reply).unwrap();
            }
            assert_eq!(request.await.unwrap(), Ok(vec![Value::Nil]), "{case}");
            assert_next_request_gets_its_own_reply(
                &mut connection,
                &mut command_rx,
                &mut response_tx,
                &case,
            )
            .await;
            driver.abort();
        }
    }

    /// A blocking command sent with `ASKING` keeps its own response timeout rather than the
    /// connection's.
    #[tokio::test]
    async fn test_asking_blocking_command_keeps_its_response_timeout() {
        let (connection, mut command_rx, _response_tx, driver) =
            connection_over_response_sink(Duration::from_secs(60)).await;
        let mut command = crate::cmd("BLPOP");
        command.arg("list").arg(1).set_asking(true);
        command.set_is_blocking(true);
        command.set_response_timeout(Some(Duration::from_millis(200)));

        let started = std::time::Instant::now();
        let request = tokio::spawn(async move { connection.send_packed_command(&command).await });
        let sent = sent_bytes(command_rx.recv().await.expect("write"));
        assert!(sent.starts_with(b"*1\r\n$6\r\nASKING\r\n*3\r\n$5\r\nBLPOP\r\n"));
        let error = tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .expect("the command's own timeout applies")
            .unwrap()
            .unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        driver.abort();
    }

    #[tokio::test]
    async fn test_get_response_followed_by_invalidation_does_not_cache_stale_value() {
        let mut command = crate::cmd("GET");
        command.arg("key");
        assert_response_followed_by_invalidation_does_not_cache(
            command,
            Value::BulkString(b"stale".to_vec().into()),
            b"key",
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn test_mget_response_followed_by_invalidation_does_not_cache_stale_value() {
        let mut command = crate::cmd("MGET");
        command.arg("key");
        assert_response_followed_by_invalidation_does_not_cache(
            command,
            Value::Array(vec![Value::BulkString(b"stale".to_vec().into())]),
            b"key",
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn test_get_response_followed_by_unrelated_invalidation_caches_value() {
        let mut command = crate::cmd("GET");
        command.arg("key");
        assert_response_followed_by_invalidation_does_not_cache(
            command,
            Value::BulkString(b"current".to_vec().into()),
            b"other-key",
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn test_mget_response_followed_by_unrelated_invalidation_caches_value() {
        let mut command = crate::cmd("MGET");
        command.arg("key");
        assert_response_followed_by_invalidation_does_not_cache(
            command,
            Value::Array(vec![Value::BulkString(b"current".to_vec().into())]),
            b"other-key",
            1,
        )
        .await;
    }

    /// How a test connection closes.
    enum Close {
        /// The server closes it, so the read loop gets an EOF.
        Server,
        /// `Pipeline::kill` aborts the driver, with no EOF.
        Kill,
        /// Its last handle is dropped, so the driver closes the sink and ends, with no EOF.
        LastHandle,
    }

    /// Closes a connection under a cache holding one entry, and returns how many entries
    /// are left once the driver has stopped.
    async fn entries_left_after_connection_closes(tracking_on: bool, close: Close) -> u64 {
        let cache = new_lru_cache(CacheConfig {
            max_memory_bytes: 10_000,
            ttl: None,
            enable_metrics: false,
        });
        let mut cached = crate::cmd("GET");
        cached.arg("key");
        cache.set_cached_cmd(&cached, Value::BulkString(b"value".to_vec().into()));
        assert_eq!(cache.entry_count(), 1);

        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (response_tx, response_rx) = futures_mpsc::channel(1);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, None, Some(cache.clone()));
        if tracking_on {
            pipeline.set_tracking_on();
        }
        let driver = tokio::spawn(driver);

        match close {
            Close::Server => drop(response_tx),
            Close::Kill => pipeline.kill(),
            Close::LastHandle => drop(pipeline),
        }
        driver.await.unwrap();
        cache.entry_count()
    }

    #[tokio::test]
    async fn test_cache_flushed_when_tracking_connection_closes() {
        assert_eq!(
            entries_left_after_connection_closes(true, Close::Server).await,
            0
        );
    }

    #[tokio::test]
    async fn test_cache_kept_when_connection_without_tracking_closes() {
        // A TTL-only cache, or a connection whose setup failed before tracking was on.
        assert_eq!(
            entries_left_after_connection_closes(false, Close::Server).await,
            1
        );
    }

    #[tokio::test]
    async fn test_cache_flushed_when_tracking_connection_is_killed() {
        assert_eq!(
            entries_left_after_connection_closes(true, Close::Kill).await,
            0
        );
    }

    #[tokio::test]
    async fn test_cache_flushed_when_last_handle_of_tracking_connection_is_dropped() {
        assert_eq!(
            entries_left_after_connection_closes(true, Close::LastHandle).await,
            0
        );
    }

    /// Records how many entries the cache holds when the disconnect is notified, then caches a
    /// new entry, as the reconnected connection would.
    #[derive(Clone)]
    struct RefillOnDisconnect {
        cache: Arc<dyn GlideCache>,
        entries_at_notify: Arc<std::sync::Mutex<Option<u64>>>,
    }

    #[async_trait::async_trait]
    impl DisconnectNotifier for RefillOnDisconnect {
        fn notify_disconnect(&mut self) {
            *self.entries_at_notify.lock().unwrap() = Some(self.cache.entry_count());
            let mut cmd = crate::cmd("GET");
            cmd.arg("new-key");
            self.cache
                .set_cached_cmd(&cmd, Value::BulkString(b"new".to_vec().into()));
        }

        async fn wait_for_disconnect_with_timeout(&self, _max_wait: &Duration) {}

        fn clone_box(&self) -> Box<dyn DisconnectNotifier> {
            Box::new(self.clone())
        }
    }

    /// Records the closed flag at the moment the disconnect is notified.
    #[derive(Clone)]
    struct ClosedAtNotify {
        flag: Arc<std::sync::OnceLock<Arc<AtomicBool>>>,
        seen: Arc<std::sync::Mutex<Option<bool>>>,
    }

    #[async_trait::async_trait]
    impl DisconnectNotifier for ClosedAtNotify {
        fn notify_disconnect(&mut self) {
            let closed = self.flag.get().unwrap().load(Ordering::Relaxed);
            *self.seen.lock().unwrap() = Some(closed);
        }

        async fn wait_for_disconnect_with_timeout(&self, _max_wait: &Duration) {}

        fn clone_box(&self) -> Box<dyn DisconnectNotifier> {
            Box::new(self.clone())
        }
    }

    /// The notification wakes glide's connection checker, which reconnects only if
    /// it reads the connection as closed.
    #[tokio::test]
    async fn closed_flag_is_set_before_the_disconnect_is_notified() {
        let flag = Arc::new(std::sync::OnceLock::new());
        let seen = Arc::new(std::sync::Mutex::new(None));
        let notifier: Box<dyn DisconnectNotifier> = Box::new(ClosedAtNotify {
            flag: flag.clone(),
            seen: seen.clone(),
        });
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (response_tx, response_rx) = futures_mpsc::channel(1);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, Some(notifier), None);
        flag.set(pipeline.is_stream_closed.clone()).unwrap();
        let driver = tokio::spawn(driver);

        // The server closes the connection.
        drop(response_tx);
        driver.await.unwrap();

        assert_eq!(*seen.lock().unwrap(), Some(true));
    }

    #[tokio::test]
    async fn test_cache_flushed_before_disconnect_is_notified() {
        let cache = new_lru_cache(CacheConfig {
            max_memory_bytes: 10_000,
            ttl: None,
            enable_metrics: false,
        });
        let mut cached = crate::cmd("GET");
        cached.arg("key");
        cache.set_cached_cmd(&cached, Value::BulkString(b"old".to_vec().into()));

        let entries_at_notify = Arc::new(std::sync::Mutex::new(None));
        let notifier: Box<dyn DisconnectNotifier> = Box::new(RefillOnDisconnect {
            cache: cache.clone(),
            entries_at_notify: entries_at_notify.clone(),
        });
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (response_tx, response_rx) = futures_mpsc::channel(1);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, Some(notifier), Some(cache.clone()));
        pipeline.set_tracking_on();
        let driver = tokio::spawn(driver);

        // The server closes the connection.
        drop(response_tx);
        driver.await.unwrap();

        // The notification starts glide's reconnect, so the entry the closed connection can
        // no longer invalidate must be gone by then.
        assert_eq!(*entries_at_notify.lock().unwrap(), Some(0));
        // The drop doesn't flush again, so what the reconnected connection cached stays.
        assert_eq!(cache.entry_count(), 1);
    }

    #[tokio::test]
    async fn test_response_read_before_tracking_connection_closes_is_not_cached() {
        let cache = new_lru_cache(CacheConfig {
            max_memory_bytes: 10_000,
            ttl: None,
            enable_metrics: false,
        });
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let (mut response_tx, response_rx) = futures_mpsc::channel(1);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, None, Some(cache.clone()));
        pipeline.set_tracking_on();
        let driver = tokio::spawn(driver);
        let connection = MultiplexedConnection::builder(pipeline)
            .with_cache(Some(cache.clone()))
            .build()
            .await
            .unwrap();

        let request = tokio::spawn(async move {
            let mut command = crate::cmd("GET");
            command.arg("key");
            connection.send_packed_command(&command).await
        });
        command_rx.recv().await.expect("command must be sent");

        // The reply and the close reach the driver together. Whichever runs first, the
        // fill or the flush, no entry may be left.
        response_tx
            .try_send(Ok(Value::BulkString(b"value".to_vec().into())))
            .unwrap();
        drop(response_tx);

        assert_eq!(
            request.await.unwrap().unwrap(),
            Value::BulkString(b"value".to_vec().into())
        );
        driver.await.unwrap();
        assert_eq!(cache.entry_count(), 0);
    }

    /// A mock connection used to benchmark the pipeline buffer in isolation,
    /// without real sockets or a server.
    ///
    /// It models a real connection over the network:
    /// - every written command produces one `+OK` response after `latency` (the RTT);
    /// - `poll_ready` returns `Pending` once `window` commands are outstanding
    ///   (written but not yet responded to), modelling a bounded TCP send buffer.
    ///
    /// Backpressure from `window` is what makes the pipeline's internal channel
    /// fill, so the configured buffer size only affects behaviour when `window` is
    /// small relative to the offered concurrency. With `window == usize::MAX`
    /// there is no backpressure and the buffer size is irrelevant.
    struct MockServerSink {
        cmd_tx: mpsc::UnboundedSender<Vec<u8>>,
        resp_rx: mpsc::UnboundedReceiver<RedisResult<Value>>,
        shared: Arc<MockShared>,
        window: usize,
    }

    struct MockShared {
        outstanding: std::sync::atomic::AtomicUsize,
        max_outstanding: std::sync::atomic::AtomicUsize,
        ready_waker: futures::task::AtomicWaker,
    }

    impl MockServerSink {
        /// Builds the mock sink plus the server future that produces delayed
        /// responses. The caller must spawn the returned future on the runtime.
        fn new(latency: Duration, window: usize) -> (Self, impl Future<Output = ()>) {
            let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let (resp_tx, resp_rx) = mpsc::unbounded_channel::<RedisResult<Value>>();
            let shared = Arc::new(MockShared {
                outstanding: std::sync::atomic::AtomicUsize::new(0),
                max_outstanding: std::sync::atomic::AtomicUsize::new(0),
                ready_waker: futures::task::AtomicWaker::new(),
            });

            let server_shared = shared.clone();
            let server = async move {
                // One delayed responder per command models a pipelined server,
                // where many RTTs overlap rather than being serialised.
                while let Some(bytes) = cmd_rx.recv().await {
                    let resp_tx = resp_tx.clone();
                    let shared = server_shared.clone();
                    tokio::spawn(async move {
                        if !latency.is_zero() {
                            tokio::time::sleep(latency).await;
                        }
                        // Hold the payload for the "RTT" to model data in flight,
                        // then drop it before acking.
                        drop(bytes);
                        let _ = resp_tx.send(Ok(Value::Okay));
                        shared.outstanding.fetch_sub(1, Ordering::SeqCst);
                        shared.ready_waker.wake();
                    });
                }
            };

            (
                MockServerSink {
                    cmd_tx,
                    resp_rx,
                    shared,
                    window,
                },
                server,
            )
        }
    }

    impl Stream for MockServerSink {
        type Item = ReadItem;
        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.get_mut().resp_rx.poll_recv(cx).map(as_read)
        }
    }

    impl Sink<Vec<u8>> for MockServerSink {
        type Error = RedisError;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.shared.outstanding.load(Ordering::SeqCst) < self.window {
                return Poll::Ready(Ok(()));
            }
            // Window full: register for wakeup when a response frees a slot, then
            // re-check to avoid a lost wakeup race.
            self.shared.ready_waker.register(cx.waker());
            if self.shared.outstanding.load(Ordering::SeqCst) < self.window {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
            let cur = self.shared.outstanding.fetch_add(1, Ordering::SeqCst) + 1;
            self.shared.max_outstanding.fetch_max(cur, Ordering::SeqCst);
            self.cmd_tx.send(item).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "mock send error", e.to_string()))
            })
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn test_pipeline_send_timeout_when_sink_stalls() {
        // Test for #5715: Pipeline send blocks forever on dead shard
        // See: https://github.com/valkey-io/valkey-glide/issues/5715
        //
        // When a TCP connection becomes half-open (e.g., network partition without RST),
        // the send buffer fills and AsyncWrite::poll_write blocks indefinitely. This
        // causes the pipeline's internal channel to fill, and any subsequent send()
        // call blocks forever waiting for a slot.
        //
        // The liveness-aware send loop detects this: with the channel full and the
        // writer making no progress (no slot freed, no response) across consecutive
        // liveness ticks, it fails with FatalSendError instead of hanging. This test
        // creates a pipeline with no driver (never drains, never makes progress),
        // fills the channel, and asserts the next send fails fast with FatalSendError.

        let stall_flag = Arc::new(AtomicBool::new(false));
        let (sink_tx, _sink_rx) = futures_mpsc::channel(100);
        let (_resp_tx, resp_rx) = futures_mpsc::channel(100);

        let stalling_sink = StallingSink {
            stall: stall_flag.clone(),
            inner_tx: sink_tx,
            inner_rx: resp_rx,
        };

        // Create pipeline but don't drive it, the channel will fill and send() will block
        let (pipeline, driver) = Pipeline::new(stalling_sink, None, None);
        std::mem::forget(driver);

        // Fill the 50-slot pipeline channel
        for _ in 0..50 {
            let pipeline_clone = pipeline.clone();
            tokio::spawn(async move {
                let _ = pipeline_clone
                    .send_single(
                        crate::cmd("PING").get_packed_command(),
                        Duration::from_secs(60),
                        false,
                        false,
                    )
                    .await;
            });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The request timeout is generous (2s) so that the dead-connection path
        // (fired after DEAD_TICKS no-progress liveness ticks, ~2 × 100ms) is what
        // trips — not the overall request-timeout budget. Without the fix this send
        // would block forever.
        let timeout = Duration::from_secs(2);
        let start = std::time::Instant::now();
        let result = pipeline
            .send_single(
                crate::cmd("PING").get_packed_command(),
                timeout,
                false,
                false,
            )
            .await;
        let elapsed = start.elapsed();

        assert!(result.is_err(), "Expected error when sink is stalled");
        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            crate::ErrorKind::FatalSendError,
            "dead connection must fail fast via the no-progress dead path, got: {:?}",
            err.kind()
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "Send took {:?}, expected to fail fast (~2 liveness ticks), well under \
             the 2s request timeout. Without the fix, this hangs forever.",
            elapsed,
        );
    }

    /// A Sink+Stream that simulates the TCP deadlock condition:
    /// - The write side (poll_ready/poll_flush) returns Pending (simulating full TCP send buffer)
    /// - The read side (poll_next) has responses available that must be drained
    ///
    /// If poll_read is NOT called during poll_ready/poll_flush, the responses will never
    /// be delivered to the caller, causing a deadlock.
    struct DeadlockProneStream {
        /// When true, poll_ready and poll_flush return Pending (simulating TCP backpressure)
        write_blocked: Arc<AtomicBool>,
        /// Channel for sending bytes (the write/sink side)
        inner_tx: futures_mpsc::Sender<Vec<u8>>,
        /// Channel for receiving responses (the read/stream side)
        inner_rx: futures_mpsc::Receiver<RedisResult<Value>>,
        /// Waker storage so we can wake the task when unblocking
        waker: Option<task::Waker>,
    }

    impl Stream for DeadlockProneStream {
        type Item = ReadItem;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.inner_rx).poll_next(cx).map(as_read)
        }
    }

    impl Sink<Vec<u8>> for DeadlockProneStream {
        type Error = RedisError;

        fn poll_ready(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.write_blocked.load(Ordering::SeqCst) {
                // Store waker so we can be woken when unblocked
                self.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            Pin::new(&mut self.get_mut().inner_tx)
                .poll_ready(cx)
                .map_err(|e| {
                    RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
                })
        }

        fn start_send(mut self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
            Pin::new(&mut self.inner_tx).start_send(item).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
            })
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.write_blocked.load(Ordering::SeqCst) {
                self.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            Pin::new(&mut self.inner_tx).poll_flush(cx).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
            })
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Pin::new(&mut self.inner_tx).poll_close(cx).map_err(|e| {
                RedisError::from((crate::ErrorKind::IoError, "sink error", e.to_string()))
            })
        }
    }

    /// Reproduces the TCP deadlock from https://github.com/redis-rs/redis-rs/issues/1955
    ///
    /// Scenario:
    /// 1. Client sends command #1 (GET) — goes through fine
    /// 2. Server queues response for command #1
    /// 3. Client sends command #2 (large SET) — write side becomes blocked (TCP backpressure)
    /// 4. BUG: poll_ready returns Pending without calling poll_read
    ///    → response for command #1 is never delivered
    ///    → command #1's caller hangs forever
    ///
    /// With the fix: poll_ready calls poll_read before blocking, so the response
    /// for command #1 is delivered even while the write side is blocked.
    #[tokio::test]
    async fn test_tcp_deadlock_read_blocked_by_write() {
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (sink_tx, _sink_rx) = futures_mpsc::channel::<Vec<u8>>(100);
        let (mut resp_tx, resp_rx) = futures_mpsc::channel::<RedisResult<Value>>(100);

        let stream = DeadlockProneStream {
            write_blocked: write_blocked.clone(),
            inner_tx: sink_tx,
            inner_rx: resp_rx,
            waker: None,
        };

        let (pipeline, driver) = Pipeline::new(stream, None, None);
        let driver_handle = tokio::spawn(driver);

        // Send first command — this should go through fine
        let pipeline1 = pipeline.clone();
        let cmd1_handle = tokio::spawn(async move {
            pipeline1
                .send_single(
                    crate::cmd("GET").arg("key1").get_packed_command(),
                    Duration::from_secs(5),
                    false,
                    false,
                )
                .await
        });

        // Give the driver time to process the send
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Now block the write side — simulating TCP send buffer full
        write_blocked.store(true, Ordering::SeqCst);

        // Send second command — this will block in poll_ready because write is blocked
        let pipeline2 = pipeline.clone();
        let cmd2_handle = tokio::spawn(async move {
            pipeline2
                .send_single(
                    crate::cmd("SET")
                        .arg("key2")
                        .arg("value")
                        .get_packed_command(),
                    Duration::from_secs(5),
                    false,
                    false,
                )
                .await
        });

        // Give the driver time to attempt the second send and get blocked
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Now inject the response for command #1 on the read side.
        // If poll_read is called during poll_ready (the fix), this response will be
        // delivered to cmd1_handle. If not (the bug), cmd1_handle will hang.
        resp_tx
            .try_send(Ok(Value::BulkString(b"response1".to_vec().into())))
            .expect("Failed to inject response");

        // Wait for command #1 to complete — with the bug, this times out
        let result = tokio::time::timeout(Duration::from_secs(2), cmd1_handle).await;

        // Cleanup
        write_blocked.store(false, Ordering::SeqCst);
        driver_handle.abort();
        cmd2_handle.abort();

        match result {
            Ok(Ok(Ok(value))) => {
                assert_eq!(value, Value::BulkString(b"response1".to_vec().into()));
            }
            Ok(Ok(Err(e))) => {
                panic!("Command 1 returned error: {:?}", e);
            }
            Ok(Err(e)) => {
                panic!("Command 1 task panicked: {:?}", e);
            }
            Err(_) => {
                panic!(
                    "TEST FAILED: TCP deadlock detected!\n\
                     Command #1's response was available on the read side, but the \
                     multiplexer never delivered it because poll_ready/poll_flush blocked \
                     on the write side without calling poll_read first.\n\
                     \n\
                     Fix: Call self.poll_read(cx) at the beginning of poll_ready() and \
                     poll_flush() before checking the write side, so responses are always \
                     drained even when writes are blocked.\n\
                     \n\
                     See: https://github.com/redis-rs/redis-rs/issues/1955\n\
                     Fix: https://github.com/redis-rs/redis-rs/pull/2070"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_new_with_buffer_size_respects_capacity() {
        // The internal pipeline channel capacity must equal the configured buffer
        // size rather than the hardcoded default of 50. With a buffer of 3 and no
        // driver draining the channel, the first 3 sends fill it and the 4th must
        // hit the send timeout. If the parameter were ignored (capacity stayed 50),
        // the 4th send would succeed instead — so this asserts the value is wired
        // through, not merely that the constructor exists.
        let stall_flag = Arc::new(AtomicBool::new(false));
        let (sink_tx, _sink_rx) = futures_mpsc::channel(100);
        let (_resp_tx, resp_rx) = futures_mpsc::channel(100);

        let sink = StallingSink {
            stall: stall_flag,
            inner_tx: sink_tx,
            inner_rx: resp_rx,
        };

        let (pipeline, driver) = Pipeline::new_with_buffer_size(sink, None, None, 3);
        std::mem::forget(driver); // never drain, so the channel stays full

        // Fill the 3 buffer slots with sends that then park awaiting responses.
        for _ in 0..3 {
            let pipeline_clone = pipeline.clone();
            tokio::spawn(async move {
                let _ = pipeline_clone
                    .send_single(
                        crate::cmd("PING").get_packed_command(),
                        Duration::from_secs(60),
                        false,
                        false,
                    )
                    .await;
            });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The 4th send must time out because the 3-slot channel is full.
        let timeout = Duration::from_millis(200);
        let start = std::time::Instant::now();
        let result = pipeline
            .send_single(
                crate::cmd("PING").get_packed_command(),
                timeout,
                false,
                false,
            )
            .await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "expected send to fail when the 3-slot buffer is full"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "send should time out quickly once the buffer is full, took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_mock_server_sink_responds_to_all_commands() {
        // Validates the benchmark harness itself: with zero latency and an
        // unbounded in-flight window (no writer-side backpressure), every command
        // sent through the pipeline must receive its OK response, regardless of
        // buffer size. If this baseline ever fails, the sweep numbers are
        // meaningless — so this is the harness's self-check.
        let (sink, server) = MockServerSink::new(Duration::ZERO, usize::MAX);
        let server_handle = tokio::spawn(server);

        let (pipeline, driver) = Pipeline::new_with_buffer_size(sink, None, None, 50);
        let driver_handle = tokio::spawn(driver);

        let mut handles = Vec::new();
        for _ in 0..200 {
            let p = pipeline.clone();
            handles.push(tokio::spawn(async move {
                p.send_single(
                    crate::cmd("PING").get_packed_command(),
                    Duration::from_secs(5),
                    false,
                    false,
                )
                .await
            }));
        }
        for h in handles {
            let res = h.await.unwrap();
            assert!(res.is_ok(), "command failed: {:?}", res);
        }

        drop(pipeline);
        let _ = driver_handle.await;
        server_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_backpressure_does_not_fail_live_commands() {
        // Issue #5446: under sustained backpressure (slow drain — here a narrow
        // 2-command in-flight window plus 10ms latency), the 50-slot channel fills
        // while the connection is alive and responses keep flowing. Commands must
        // wait for a slot, not fail. The fixed 100ms send-timeout fails most of
        // them with FatalSendError; a liveness-aware send-timeout must not.
        let (sink, server) = MockServerSink::new(Duration::from_millis(10), 2);
        let server_handle = tokio::spawn(server);
        let (pipeline, driver) = Pipeline::new_with_buffer_size(sink, None, None, 50);
        let driver_handle = tokio::spawn(driver);

        let mut handles = Vec::new();
        for _ in 0..200 {
            let p = pipeline.clone();
            handles.push(tokio::spawn(async move {
                p.send_single(
                    crate::cmd("PING").get_packed_command(),
                    Duration::from_secs(30),
                    false,
                    false,
                )
                .await
            }));
        }
        let mut ok = 0usize;
        let mut failed = 0usize;
        for h in handles {
            match h.await.unwrap() {
                Ok(_) => ok += 1,
                Err(_) => failed += 1,
            }
        }

        drop(pipeline);
        let _ = driver_handle.await;
        server_handle.abort();

        assert_eq!(
            failed, 0,
            "live-but-slow connection must not fail commands under backpressure: \
             {ok} ok, {failed} failed"
        );
        assert_eq!(ok, 200, "all commands should eventually succeed");
        // Note: this test also guards the `start_send` liveness signal. Under this
        // sustained backpressure the `Forward` combinator starves `poll_read`, so
        // the response-receipt bump never fires; the test passes only because
        // `start_send` records drain progress. Removing that bump regresses this.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_backpressure_timeout_is_classified_as_timeout() {
        // When backpressure outlasts the request's own timeout budget (the
        // connection is alive and draining, just slower than the deadline), the
        // failure must be a genuine timeout — `is_timeout()` true, retry method
        // NoRetry — not a fatal/reconnect send error and not an immediately
        // retryable error against the already-overloaded connection.
        let (sink, server) = MockServerSink::new(Duration::from_millis(10), 2);
        let server_handle = tokio::spawn(server);
        let (pipeline, driver) = Pipeline::new_with_buffer_size(sink, None, None, 50);
        let driver_handle = tokio::spawn(driver);

        let timeout = Duration::from_millis(150);
        let mut handles = Vec::new();
        for _ in 0..300 {
            let p = pipeline.clone();
            handles.push(tokio::spawn(async move {
                p.send_single(
                    crate::cmd("PING").get_packed_command(),
                    timeout,
                    false,
                    false,
                )
                .await
            }));
        }

        let mut ok = 0usize;
        let mut timed_out = 0usize;
        let mut other_err = 0usize;
        for h in handles {
            match h.await.unwrap() {
                Ok(_) => ok += 1,
                Err(e) if e.is_timeout() => timed_out += 1,
                Err(_) => other_err += 1,
            }
        }

        // Teardown: abort the driver rather than awaiting a graceful shutdown.
        // The 150ms timeout makes some sends abandon their request while their
        // InFlight entries are still queued (their responses were starved by the
        // `Forward` combinator under backpressure — see #6110). `PipelineSink::
        // poll_close` drains those in-flight responses but then parks on the
        // response stream; a real socket would unblock it with EOF on close, but
        // the mock's response channel never reaches EOF, so awaiting the driver
        // would hang. This test asserts only the classification of the sends
        // already collected above, so graceful driver shutdown is neither needed
        // nor available here.
        drop(pipeline);
        driver_handle.abort();
        server_handle.abort();

        assert!(
            timed_out > 0,
            "expected some commands to exceed the timeout budget under backpressure \
             (ok={ok}, timed_out={timed_out}, other_err={other_err})"
        );
        assert_eq!(
            other_err, 0,
            "backpressure failures must be timeouts, not fatal/other errors: \
             {other_err} non-timeout failures"
        );
    }

    #[tokio::test]
    async fn test_send_fails_when_writer_terminated() {
        // If the writer task has gone away (its channel receiver dropped), a
        // producer's send must fail promptly with FatalSendError rather than spin
        // in the liveness loop waiting for capacity that will never free.
        let (sink, _server) = MockServerSink::new(Duration::ZERO, usize::MAX);
        let (pipeline, driver) = Pipeline::new_with_buffer_size(sink, None, None, 50);
        drop(driver); // writer/receiver gone -> channel closed

        let start = std::time::Instant::now();
        let result = pipeline
            .send_single(
                crate::cmd("PING").get_packed_command(),
                Duration::from_secs(5),
                false,
                false,
            )
            .await;
        let elapsed = start.elapsed();

        let err = result.expect_err("send must fail when the writer is gone");
        assert_eq!(
            err.kind(),
            crate::ErrorKind::FatalSendError,
            "got: {:?}",
            err.kind()
        );
        // Prove it took the closed-channel branch (`reserve()` returns Err
        // immediately) rather than the no-progress dead path, which only trips
        // after DEAD_TICKS liveness ticks (~200ms). Both return FatalSendError,
        // so the kind alone cannot distinguish them — the elapsed time can.
        assert!(
            elapsed < Duration::from_millis(100),
            "closed channel must fail immediately, not via the ~200ms no-progress \
             path; took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn test_driver_stops_when_last_owed_reply_arrives_after_close() {
        // With every handle gone the driver waits for the replies it still owes. It must
        // stop once the last one is read, while the server keeps the connection open.
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let (mut response_tx, response_rx) = futures_mpsc::channel(1);
        let sink = ResponseSink {
            command_tx,
            response_rx,
        };
        let (pipeline, driver) = Pipeline::new(sink, None, None);
        let driver = tokio::spawn(driver);
        let connection = MultiplexedConnection::builder(pipeline)
            .build()
            .await
            .unwrap();

        // The caller gives up before the reply arrives, like a timed-out request.
        let request = tokio::spawn(async move {
            let mut command = crate::cmd("GET");
            command.arg("key");
            connection.send_packed_command(&command).await
        });
        command_rx.recv().await.expect("command must be sent");
        request.abort();
        let _ = request.await;

        response_tx
            .try_send(Ok(Value::BulkString(b"value".to_vec().into())))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), driver)
            .await
            .expect("the driver must stop once the last owed reply arrives")
            .unwrap();
    }

    /// Runs `total` concurrent commands of `payload` bytes through a pipeline with
    /// the given internal `buffer` capacity, against a mock server with `latency`
    /// RTT and a `window`-command in-flight limit. Returns total wall-clock time.
    async fn run_buffer_sweep_case(
        buffer: usize,
        payload: usize,
        latency: Duration,
        window: usize,
        total: usize,
    ) -> SweepResult {
        let (sink, server) = MockServerSink::new(latency, window);
        let shared = sink.shared.clone();
        let server_handle = tokio::spawn(server);
        let (pipeline, driver) = Pipeline::new_with_buffer_size(sink, None, None, buffer);
        let driver_handle = tokio::spawn(driver);

        // Build the command once (SET k <payload-bytes>); clone the packed bytes
        // per send so each occupies ~`payload` bytes in the pipeline channel.
        let value = vec![b'x'; payload];
        let mut command = crate::cmd("SET");
        command.arg("k").arg(value.as_slice());
        let packed = command.get_packed_command();

        let start = std::time::Instant::now();
        let mut handles = Vec::with_capacity(total);
        for _ in 0..total {
            let p = pipeline.clone();
            let packed = packed.clone();
            handles.push(tokio::spawn(async move {
                p.send_single(packed, Duration::from_secs(60), false, false)
                    .await
            }));
        }
        let mut ok = 0usize;
        let mut failed = 0usize;
        let mut error_kind = String::new();
        for h in handles {
            match h.await.unwrap() {
                Ok(_) => ok += 1,
                Err(e) => {
                    failed += 1;
                    if error_kind.is_empty() {
                        error_kind = format!("{:?}", e.kind());
                    }
                }
            }
        }
        let elapsed = start.elapsed();

        let max_outstanding = shared.max_outstanding.load(Ordering::SeqCst);
        drop(pipeline);
        let _ = driver_handle.await;
        server_handle.abort();
        SweepResult {
            elapsed,
            max_outstanding,
            ok,
            failed,
            error_kind,
        }
    }

    struct SweepResult {
        elapsed: Duration,
        max_outstanding: usize,
        ok: usize,
        failed: usize,
        error_kind: String,
    }

    fn mean_stddev(samples: &[f64]) -> (f64, f64) {
        let n = samples.len() as f64;
        let mean = samples.iter().sum::<f64>() / n;
        let var = samples.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
        (mean, var.sqrt())
    }

    /// Investigation harness for issue #5446: does the pipeline buffer size affect
    /// throughput, and if so, in which regime?
    ///
    /// Sweeps buffer size × payload × latency. The in-flight `window` is derived
    /// from a byte budget (a TCP send buffer is bounded in bytes, not commands),
    /// so large payloads get a small window. Run manually:
    ///
    ///   cargo test --lib bench_pipeline_buffer_sweep -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "benchmark: run manually with --ignored --nocapture"]
    async fn bench_pipeline_buffer_sweep() {
        const REPS: usize = 10;
        const SOCKET_BUFFER_BYTES: usize = 2 * 1024 * 1024; // models TCP send buffer
        const TOTAL_COMMANDS: usize = 500;
        let buffer_sizes = [50usize, 200, 1000, 4000];
        let payload_sizes = [64usize, 4096, 1_048_576];
        let latencies = [Duration::from_millis(0), Duration::from_millis(10)];

        println!(
            "\n=== Pipeline buffer sweep (cmds={TOTAL_COMMANDS}, reps={REPS}, \
             socket_buf={SOCKET_BUFFER_BYTES}B, runtime=multi_thread/4) ===\n\
             payload  latency  window  buffer   mean_ms  stddev_ms  max_inflight  ok  failed"
        );

        for &payload in &payload_sizes {
            let window = std::cmp::max(1, SOCKET_BUFFER_BYTES / payload);
            for &latency in &latencies {
                for &buffer in &buffer_sizes {
                    let mut samples = Vec::with_capacity(REPS);
                    let mut max_inflight = 0usize;
                    let mut last_ok = 0usize;
                    let mut last_failed = 0usize;
                    let mut last_err_kind = String::new();
                    for _ in 0..REPS {
                        let r =
                            run_buffer_sweep_case(buffer, payload, latency, window, TOTAL_COMMANDS)
                                .await;
                        samples.push(r.elapsed.as_secs_f64() * 1000.0);
                        max_inflight = max_inflight.max(r.max_outstanding);
                        last_ok = r.ok;
                        last_failed = r.failed;
                        last_err_kind = r.error_kind;
                    }
                    let (mean, stddev) = mean_stddev(&samples);
                    println!(
                        "{payload:>7}  {:>5}ms  {window:>6}  {buffer:>6}  {mean:>8.2}  {stddev:>8.2}  {max_inflight:>6}  {last_ok:>4}  {last_failed:>4}  {last_err_kind}",
                        latency.as_millis()
                    );
                }
                println!();
            }
        }
    }

    /// A sink whose write side is never ready, so the pipeline's bounded channel
    /// never drains: a producer waiting for capacity stays parked in the
    /// `send_recv` liveness loop, and the writer never records a `start_send`
    /// (drain) progress bump. The read side yields exactly the responses the test
    /// injects via its `resp_tx`, so the ONLY thing that can advance the liveness
    /// `progress` counter is the `poll_read` bump on response receipt. This lets
    /// the tests below drive the liveness signal deterministically under
    /// `start_paused` virtual time.
    struct ReadProgressSink {
        resp_rx: futures_mpsc::Receiver<RedisResult<Value>>,
    }

    impl Stream for ReadProgressSink {
        type Item = ReadItem;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.resp_rx).poll_next(cx).map(as_read)
        }
    }

    impl Sink<Vec<u8>> for ReadProgressSink {
        type Error = RedisError;
        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            // Never ready: the writer can never pull from the channel, so it stays
            // full (the producer keeps waiting for capacity) and no drain progress
            // bump is ever recorded. The `Forward` driver is re-polled via the
            // read waker that `PipelineSink::poll_ready`'s Pending path registers
            // through `poll_read`, so returning a bare Pending here is correct.
            Poll::Pending
        }
        fn start_send(self: Pin<&mut Self>, _item: Vec<u8>) -> Result<(), Self::Error> {
            unreachable!("poll_ready never returns Ready, so start_send is never called")
        }
        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Yields repeatedly so spawned pipeline tasks (the producer under test, the
    /// filler, and the `Forward` driver) can run to their next park point without
    /// advancing the (paused) clock.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    /// Spawns a `ReadProgressSink`-backed pipeline (buffer = 1) plus enough filler
    /// producers to saturate it, so the returned `subject` producer blocks in the
    /// slot-acquire liveness loop. The `Forward` combinator buffers one pulled
    /// message in addition to the channel's `buffer_size`, so `buffer_size + 1`
    /// producers are absorbed before a producer blocks on capacity — hence two
    /// fillers for buffer = 1. All producers use an effectively-infinite timeout,
    /// so the only way the subject can resolve early is the dead path
    /// (`FatalSendError`). Returns (subject, fillers, driver, resp_tx).
    #[allow(clippy::type_complexity)]
    async fn spawn_blocked_producer() -> (
        tokio::task::JoinHandle<RedisResult<Value>>,
        Vec<tokio::task::JoinHandle<RedisResult<Value>>>,
        tokio::task::JoinHandle<()>,
        futures_mpsc::Sender<RedisResult<Value>>,
    ) {
        let (resp_tx, resp_rx) = futures_mpsc::channel::<RedisResult<Value>>(64);
        let (pipeline, driver) =
            Pipeline::new_with_buffer_size(ReadProgressSink { resp_rx }, None, None, 1);
        let driver_handle = tokio::spawn(driver);

        // buffer_size (1) in the channel + 1 buffered by `Forward` = 2 absorbed.
        let mut fillers = Vec::new();
        for _ in 0..2 {
            let f = pipeline.clone();
            fillers.push(tokio::spawn(async move {
                f.send_single(
                    crate::cmd("PING").get_packed_command(),
                    Duration::from_secs(3600),
                    false,
                    false,
                )
                .await
            }));
            settle().await; // let the writer absorb this filler before the next
        }

        let subject = pipeline.clone();
        let subject_handle = tokio::spawn(async move {
            subject
                .send_single(
                    crate::cmd("PING").get_packed_command(),
                    Duration::from_secs(3600),
                    false,
                    false,
                )
                .await
        });
        settle().await; // subject parks in the liveness loop

        (subject_handle, fillers, driver_handle, resp_tx)
    }

    #[tokio::test(start_paused = true)]
    async fn test_single_no_progress_tick_does_not_kill_live_connection() {
        // Guards the `DEAD_TICKS = 2` debounce: a *single* no-progress liveness
        // tick must NOT declare a live connection dead. The subject is parked in
        // the slot-acquire loop; we feed a response on every *other* tick, so each
        // gap is exactly one no-progress tick (`no_progress_ticks` reaches 1, then
        // resets when the next tick observes the injected progress). With
        // `DEAD_TICKS = 2` the subject stays alive; with `DEAD_TICKS = 1` it would
        // be killed (`FatalSendError`) on the very first no-progress tick, failing
        // the in-loop assertion below.
        let (subject, fillers, driver, mut resp_tx) = spawn_blocked_producer().await;

        for _ in 0..6 {
            tokio::time::advance(Duration::from_millis(100)).await; // one no-progress tick
            settle().await;
            assert!(
                !subject.is_finished(),
                "a single no-progress tick must not kill a live connection \
                 (DEAD_TICKS must be >= 2); the producer was declared dead"
            );
            resp_tx.try_send(Ok(Value::Okay)).expect("inject response");
            settle().await; // Forward drains it -> poll_read progress bump
            tokio::time::advance(Duration::from_millis(100)).await; // next tick observes progress -> reset
            settle().await;
        }

        assert!(
            !subject.is_finished(),
            "producer must remain alive across repeated single no-progress ticks"
        );

        subject.abort();
        for f in fillers {
            f.abort();
        }
        driver.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn test_poll_read_progress_alone_keeps_connection_alive() {
        // Isolates the response-receipt (`poll_read`) liveness signal from the
        // drain (`start_send`) signal. `ReadProgressSink` never accepts a drain,
        // so `start_send` never bumps progress; the only liveness signal available
        // is the `poll_read` bump when an injected response is drained. A producer
        // parked in the slot-acquire loop must therefore stay alive (never
        // `FatalSendError`) as long as responses keep flowing. Deleting the
        // `poll_read` progress bump regresses this: with no progress at all the
        // producer would be declared dead after `DEAD_TICKS` ticks.
        let (subject, fillers, driver, mut resp_tx) = spawn_blocked_producer().await;

        for _ in 0..10 {
            resp_tx.try_send(Ok(Value::Okay)).expect("inject response");
            settle().await; // Forward drains it -> poll_read progress bump
            tokio::time::advance(Duration::from_millis(100)).await; // one liveness tick (sees progress)
            settle().await;
        }

        assert!(
            !subject.is_finished(),
            "a producer must stay alive while poll_read keeps recording progress; \
             it resolved early (likely FatalSendError) — is the poll_read liveness \
             bump still present?"
        );

        subject.abort();
        for f in fillers {
            f.abort();
        }
        driver.abort();
    }

    /// `VectoredSink` queues an exact-capacity `Contiguous` buffer through
    /// `Bytes::from` (no allocation) and one with spare capacity through
    /// `Bytes::from_owner`. Both must reach the writer byte-identical and in
    /// order, interleaved with segmented sends.
    #[tokio::test]
    async fn test_vectored_sink_contiguous_exact_and_spare_capacity() {
        let exact = crate::cmd("GET").arg("key").get_packed_command();
        assert_eq!(exact.len(), exact.capacity());
        let mut spare = Vec::with_capacity(64);
        spare.extend_from_slice(b"*1\r\n$4\r\nPING\r\n");
        assert!(spare.len() < spare.capacity());
        let mut segmented_cmd = crate::cmd("SET");
        segmented_cmd
            .arg("k")
            .arg_shared(bytes::Bytes::from(vec![b'v'; 8 * 1024]));
        let segmented = segmented_cmd.get_packed_segments();

        let mut expected = exact.clone();
        expected.extend_from_slice(&spare);
        expected.extend_from_slice(&segmented_cmd.get_packed_command());
        expected.extend_from_slice(&exact);

        let mut sink = VectoredSink::new(Vec::<u8>::new());
        Pin::new(&mut sink)
            .start_send(crate::cmd::SendBuf::Contiguous(exact.clone()))
            .unwrap();
        // The exact-capacity branch hands the Vec to `Bytes::from` (a unique,
        // promotable `Bytes`); `from_owner` buffers never report unique.
        assert!(sink.queue.back().unwrap().is_unique());
        Pin::new(&mut sink)
            .start_send(crate::cmd::SendBuf::Contiguous(spare))
            .unwrap();
        assert!(!sink.queue.back().unwrap().is_unique());
        Pin::new(&mut sink)
            .start_send(crate::cmd::SendBuf::Segmented(segmented))
            .unwrap();
        Pin::new(&mut sink)
            .start_send(crate::cmd::SendBuf::Contiguous(exact))
            .unwrap();
        assert_eq!(sink.queued_bytes, expected.len());

        futures_util::future::poll_fn(|cx| Pin::new(&mut sink).poll_flush(cx))
            .await
            .unwrap();
        assert!(sink.queue.is_empty());
        assert_eq!(sink.queued_bytes, 0);
        assert_eq!(sink.writer, expected);
    }

    /// The socket under a [`GatherHarness`]: returns the replies the test queues, and records
    /// how many commands each flush that wrote something carried.
    #[derive(Default)]
    struct GatherSink {
        replies: VecDeque<RedisResult<Value>>,
        unflushed: usize,
        flushes: Vec<usize>,
        /// The next this many flushes return `Pending` (a full socket send buffer).
        pending_flushes: usize,
    }

    impl Stream for GatherSink {
        type Item = RedisResult<Value>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.get_mut().replies.pop_front() {
                Some(reply) => Poll::Ready(Some(reply)),
                None => Poll::Pending,
            }
        }
    }

    impl Sink<Vec<u8>> for GatherSink {
        type Error = RedisError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Vec<u8>) -> Result<(), Self::Error> {
            self.get_mut().unflushed += 1;
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            let this = self.get_mut();
            if this.pending_flushes > 0 {
                this.pending_flushes -= 1;
                return Poll::Pending;
            }
            if this.unflushed > 0 {
                this.flushes.push(std::mem::take(&mut this.unflushed));
            }
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Counts the wakes of the waker it backs.
    #[derive(Default)]
    struct WakeCount(std::sync::atomic::AtomicUsize);

    impl futures::task::ArcWake for WakeCount {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Drives a `PipelineSink` by hand, as `Forward` does: `send` is a message pulled from the
    /// channel, `flush` is the call `Forward` makes when the channel is empty. No runtime, so
    /// the order of events is the test's.
    struct GatherHarness {
        sink: Pin<Box<PipelineSink<GatherSink>>>,
        wakes: Arc<WakeCount>,
        waker: std::task::Waker,
    }

    impl GatherHarness {
        fn new() -> Self {
            let sink = PipelineSink::new::<Vec<u8>>(
                GatherSink::default(),
                Arc::new(ArcSwap::new(Arc::new(PushManager::default()))),
                None,
                Arc::new(AtomicBool::new(false)),
                None,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicU64::new(0)),
            );
            let wakes = Arc::new(WakeCount::default());
            let waker = futures::task::waker(wakes.clone());
            Self {
                sink: Box::pin(sink),
                wakes,
                waker,
            }
        }

        fn send(&mut self) -> oneshot::Receiver<RedisResult<Value>> {
            self.send_expecting(None)
        }

        /// A pipeline of `replies` commands, answered by one reply each.
        fn send_pipeline(&mut self, replies: usize) -> oneshot::Receiver<RedisResult<Value>> {
            self.send_expecting(Some(replies))
        }

        fn send_expecting(
            &mut self,
            pipeline_response_count: Option<usize>,
        ) -> oneshot::Receiver<RedisResult<Value>> {
            let (output, receiver) = oneshot::channel();
            self.sink
                .as_mut()
                .start_send(PipelineMessage {
                    input: crate::cmd("PING").get_packed_command(),
                    output,
                    pipeline_response_count,
                    is_transaction: false,
                    is_fenced: false,
                    asking: false,
                })
                .unwrap();
            receiver
        }

        fn set_pending_flushes(&mut self, count: usize) {
            self.sink
                .as_mut()
                .project()
                .sink_stream
                .get_mut()
                .pending_flushes = count;
        }

        /// `poll_flush`; it is `Pending` once the socket has no more replies to read.
        fn flush(&mut self) {
            let mut cx = Context::from_waker(&self.waker);
            assert!(self.sink.as_mut().poll_flush(&mut cx).is_pending());
        }

        fn queue_reply(&mut self, reply: Value) {
            self.sink
                .as_mut()
                .project()
                .sink_stream
                .get_mut()
                .replies
                .push_back(Ok(reply));
        }

        fn flushes(&mut self) -> Vec<usize> {
            self.sink
                .as_mut()
                .project()
                .sink_stream
                .get_mut()
                .flushes
                .clone()
        }

        fn wakes(&self) -> usize {
            self.wakes.0.load(Ordering::SeqCst)
        }
    }

    /// After replies reach two callers, the first one's request does not flush alone: the
    /// writer yields once, the second caller's request arrives, and one flush carries both.
    #[test]
    fn test_flush_after_replies_waits_for_the_woken_callers() {
        let mut h = GatherHarness::new();
        let mut first = h.send();
        let mut second = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![2]);

        // The socket becomes readable: the writer reads both replies, waking both callers.
        h.queue_reply(Value::Okay);
        h.queue_reply(Value::Okay);
        h.flush();
        assert_eq!(first.try_recv().unwrap(), Ok(Value::Okay));
        assert_eq!(second.try_recv().unwrap(), Ok(Value::Okay));
        // With nothing to write, the writer does not yield.
        h.flush();
        assert_eq!(h.wakes(), 0);

        // The first caller sends: the writer yields (a self-wake) instead of flushing.
        let _third = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![2]);
        assert_eq!(h.wakes(), 1);

        // The second caller sends before the writer runs again; one flush carries both.
        let _fourth = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![2, 2]);
        assert_eq!(h.wakes(), 1);
    }

    /// The gather yields at most once per flush, so a caller woken by a reply that never sends
    /// again does not hold back the others.
    #[test]
    fn test_flush_after_replies_yields_at_most_once() {
        let mut h = GatherHarness::new();
        let _requests: Vec<_> = (0..3).map(|_| h.send()).collect();
        h.flush();
        for _ in 0..3 {
            h.queue_reply(Value::Okay);
        }
        h.flush();

        // Three callers woken, one sends: one yield, then the flush goes out alone.
        let _next = h.send();
        h.flush();
        assert_eq!(h.wakes(), 1);
        h.flush();
        assert_eq!(h.flushes(), vec![3, 1]);
        assert_eq!(h.wakes(), 1);

        // That flush closed the window: the next request flushes at once.
        let _last = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![3, 1, 1]);
        assert_eq!(h.wakes(), 1);
    }

    /// A sequential caller (one request, its reply, the next request) never yields: each reply
    /// wakes one caller and its next request is what it was waiting for.
    #[test]
    fn test_sequential_caller_flushes_without_yielding() {
        let mut h = GatherHarness::new();
        let mut request = h.send();
        h.flush();
        for round in 1..=5 {
            h.queue_reply(Value::Okay);
            h.flush();
            assert_eq!(request.try_recv().unwrap(), Ok(Value::Okay));
            request = h.send();
            h.flush();
            assert_eq!(h.flushes(), vec![1; round + 1]);
        }
        assert_eq!(h.wakes(), 0);
    }

    /// With only a blocking command in flight, a request flushes at once: no reply reached a
    /// caller, so there is no one to wait for. Pushes that answer no request (pubsub messages)
    /// do not count as replies.
    #[test]
    fn test_flush_with_no_reply_delivered_does_not_yield() {
        let mut h = GatherHarness::new();
        let mut blocking = h.send(); // e.g. BLPOP, or a subscriber waiting for messages
        h.flush();
        h.queue_reply(Value::Push {
            kind: PushKind::Message,
            data: vec![],
        });
        h.flush();
        assert!(blocking.try_recv().is_err());

        let _request = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![1, 1]);
        assert_eq!(h.wakes(), 0);
    }

    /// Sends 17 requests and reads their 17 replies, so 17 callers are woken, then queues
    /// `queued` new requests and flushes. The literals pin the batch cap of 16: a different
    /// `GATHER_MAX_BATCH` fails one of the two tests below.
    fn flush_after_seventeen_replies(queued: usize) -> GatherHarness {
        let mut h = GatherHarness::new();
        let _requests: Vec<_> = (0..17).map(|_| h.send()).collect();
        h.flush();
        for _ in 0..17 {
            h.queue_reply(Value::Okay);
        }
        h.flush();
        let _batch: Vec<_> = (0..queued).map(|_| h.send()).collect();
        h.flush();
        h
    }

    /// Fifteen requests are one short of a full batch, so the writer still yields once for the
    /// woken callers that have not sent yet.
    #[test]
    fn test_batch_below_the_cap_still_yields() {
        let mut h = flush_after_seventeen_replies(15);
        assert_eq!(h.flushes(), vec![17]);
        assert_eq!(h.wakes(), 1);
    }

    /// A batch of 16 requests flushes at once even while woken callers have not all sent yet.
    #[test]
    fn test_full_batch_flushes_without_yielding() {
        let mut h = flush_after_seventeen_replies(16);
        assert_eq!(h.flushes(), vec![17, 16]);
        assert_eq!(h.wakes(), 0);
    }

    /// Replies read on two wakes with nothing to write in between both count: a flush that
    /// writes nothing does not end the gather window.
    #[test]
    fn test_replies_read_across_two_wakes_both_count() {
        let mut h = GatherHarness::new();
        let _requests: Vec<_> = (0..2).map(|_| h.send()).collect();
        h.flush();
        h.queue_reply(Value::Okay);
        h.flush();
        h.queue_reply(Value::Okay);
        h.flush();

        // Two callers woken, one sends: the writer waits for the other.
        let _next = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![2]);
        assert_eq!(h.wakes(), 1);
    }

    /// A pipeline counts as one caller woken, once its last reply arrives.
    #[test]
    fn test_pipeline_counts_once_its_last_reply_arrives() {
        let mut h = GatherHarness::new();
        let mut pipeline = h.send_pipeline(3);
        let mut single = h.send();
        h.flush();

        // Two of the pipeline's replies: no caller is woken, so a request flushes at once.
        h.queue_reply(Value::Okay);
        h.queue_reply(Value::Okay);
        h.flush();
        assert!(pipeline.try_recv().is_err());
        let _unrelated = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![2, 1]);
        assert_eq!(h.wakes(), 0);

        // Its last reply and the single command's reply wake two callers.
        h.queue_reply(Value::Okay);
        h.queue_reply(Value::Okay);
        h.flush();
        assert_eq!(
            pipeline.try_recv().unwrap(),
            Ok(Value::Array(vec![Value::Okay; 3]))
        );
        assert_eq!(single.try_recv().unwrap(), Ok(Value::Okay));
        let _next = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![2, 1]);
        assert_eq!(h.wakes(), 1);
    }

    /// A flush held back by a full send buffer after the yield does not yield again, and once
    /// it completes the next gather window yields again.
    #[test]
    fn test_flush_blocked_after_the_yield_does_not_yield_again() {
        let mut h = GatherHarness::new();
        let _requests: Vec<_> = (0..4).map(|_| h.send()).collect();
        h.flush();
        h.queue_reply(Value::Okay);
        h.queue_reply(Value::Okay);
        h.flush();

        let _third = h.send();
        h.set_pending_flushes(1);
        h.flush(); // yields
        h.flush(); // the send buffer is full
        assert_eq!(h.flushes(), vec![4]);
        h.flush();
        assert_eq!(h.flushes(), vec![4, 1]);
        assert_eq!(h.wakes(), 1);

        h.queue_reply(Value::Okay);
        h.queue_reply(Value::Okay);
        h.flush();
        let _fourth = h.send();
        h.flush();
        assert_eq!(h.flushes(), vec![4, 1]);
        assert_eq!(h.wakes(), 2);
    }
}
