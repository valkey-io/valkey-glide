#![allow(deprecated)]

use super::ConnectionLike;
use super::{setup_connection, AsyncStream, RedisRuntime};
use crate::cmd::{cmd, Cmd};
use crate::connection::{
    resp2_is_pub_sub_state_cleared, resp3_is_pub_sub_state_cleared, ConnectionAddr, ConnectionInfo,
    Msg, RedisConnectionInfo,
};
#[cfg(feature = "tokio-comp")]
use crate::parser::ValueCodec;
use crate::pipeline::PipelineRetryStrategy;
use crate::types::{ErrorKind, FromRedisValue, RedisError, RedisFuture, RedisResult, Value};
use crate::{from_owned_redis_value, ProtocolVersion, ToRedisArgs};
use ::tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
#[cfg(feature = "tokio-comp")]
use ::tokio::net::lookup_host;
use combine::{parser::combinator::AnySendSyncPartialState, stream::PointerOffset};
use futures_util::{
    future::FutureExt,
    stream::{FuturesUnordered, Stream, StreamExt},
};
use std::collections::VecDeque;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::time::Duration;

/// Write all segments of a packed command to an async stream using vectored
/// I/O, so large shared payloads ([`crate::cmd::SegmentedBytes`]) go straight
/// to the socket without being copied into an intermediate buffer. Handles
/// partial writes by advancing a `(segment, offset)` cursor (MSRV-compatible,
/// avoids the 1.81 `IoSlice::advance_slices`).
async fn write_all_segments_async<W>(
    con: &mut W,
    segments: &crate::cmd::SegmentedBytes,
) -> RedisResult<()>
where
    W: AsyncWrite + Unpin,
{
    use std::io::IoSlice;
    const MAX_SLICES: usize = 64;
    let segs = segments.segments().collect::<Vec<_>>();
    let mut idx = 0;
    let mut offset = 0;
    while idx < segs.len() {
        let end = std::cmp::min(idx + MAX_SLICES, segs.len());
        let mut slices: Vec<IoSlice> = Vec::with_capacity(end - idx);
        slices.push(IoSlice::new(&segs[idx][offset..]));
        for seg in &segs[idx + 1..end] {
            slices.push(IoSlice::new(seg));
        }
        let mut n = con.write_vectored(&slices).await?;
        if n == 0 {
            return Err(RedisError::from(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole command",
            )));
        }
        while n > 0 {
            let remaining = segs[idx].len() - offset;
            if n >= remaining {
                n -= remaining;
                idx += 1;
                offset = 0;
            } else {
                offset += n;
                n = 0;
            }
        }
    }
    Ok(())
}
#[cfg(feature = "tokio-comp")]
use tokio_util::codec::{Framed, FramedParts};

/// Represents a stateful redis TCP connection.
#[deprecated(note = "aio::Connection is deprecated. Use aio::MultiplexedConnection instead.")]
pub struct Connection<C = Pin<Box<dyn AsyncStream + Send + Sync>>> {
    con: C,
    buf: Vec<u8>,
    decoder: combine::stream::Decoder<AnySendSyncPartialState, PointerOffset<[u8]>>,
    db: i64,

    // Flag indicating whether the connection was left in the PubSub state after dropping `PubSub`.
    //
    // This flag is checked when attempting to send a command, and if it's raised, we attempt to
    // exit the pubsub state before executing the new request.
    pubsub: bool,

    // Field indicating which protocol to use for server communications.
    protocol: ProtocolVersion,
}

fn assert_sync<T: Sync>() {}

#[allow(unused)]
fn test() {
    assert_sync::<Connection>();
}

impl<C> Connection<C>
where
    C: Unpin + AsyncRead + AsyncWrite + Send,
{
    /// Constructs a new `Connection` out of a `AsyncRead + AsyncWrite` object
    /// and a `RedisConnectionInfo`
    pub async fn new(connection_info: &RedisConnectionInfo, con: C) -> RedisResult<Self> {
        let mut rv = Connection {
            con,
            buf: Vec::new(),
            decoder: combine::stream::Decoder::new(),
            db: connection_info.db,
            pubsub: false,
            protocol: connection_info.protocol,
        };
        setup_connection(connection_info, &mut rv, false).await?;
        Ok(rv)
    }

    /// Converts this [`Connection`] into [`PubSub`].
    pub fn into_pubsub(self) -> PubSub<C> {
        PubSub::new(self)
    }

    /// Converts this [`Connection`] into [`Monitor`]
    pub fn into_monitor(self) -> Monitor<C> {
        Monitor::new(self)
    }

    /// Fetches a single response from the connection.
    async fn read_response(&mut self) -> RedisResult<Value> {
        crate::parser::parse_redis_value_async(&mut self.decoder, &mut self.con).await
    }

    /// Takes out the bytes the decoder read past the last parsed response, leaving the
    /// decoder empty so those bytes are delivered exactly once.
    ///
    /// `combine`'s decoder has no in-place clear, so emptying it means replacing it,
    /// which is also how it is built in the first place. Replacing it is only safe
    /// because every caller runs after a complete response parse, so there is never a
    /// half-parsed frame whose progress would be thrown away.
    ///
    /// The caller owns the bytes from here on, so a stream built with them and then
    /// dropped without being read discards them rather than returning them here.
    fn take_decoder_buffer(&mut self) -> bytes::BytesMut {
        let leftover = read_buf_with_leftover(self.decoder.buffer());
        self.decoder = combine::stream::Decoder::new();
        leftover
    }

    /// Brings [`Connection`] out of `PubSub` mode.
    ///
    /// This will unsubscribe this [`Connection`] from all subscriptions.
    ///
    /// If this function returns error then on all command send tries will be performed attempt
    /// to exit from `PubSub` mode until it will be successful.
    async fn exit_pubsub(&mut self) -> RedisResult<()> {
        let res = self.clear_active_subscriptions().await;
        if res.is_ok() {
            self.pubsub = false;
        } else {
            // Raise the pubsub flag to indicate the connection is "stuck" in that state.
            self.pubsub = true;
        }

        res
    }

    /// Get the inner connection out of a PubSub
    ///
    /// Any active subscriptions are unsubscribed. In the event of an error, the connection is
    /// dropped.
    async fn clear_active_subscriptions(&mut self) -> RedisResult<()> {
        // Responses to unsubscribe commands return in a 3-tuple with values
        // ("unsubscribe" or "punsubscribe", name of subscription removed, count of remaining subs).
        // The "count of remaining subs" includes both pattern subscriptions and non pattern
        // subscriptions. Thus, to accurately drain all unsubscribe messages received from the
        // server, both commands need to be executed at once.
        {
            // Prepare both unsubscribe commands
            let unsubscribe = crate::Pipeline::new()
                .add_command(cmd("UNSUBSCRIBE"))
                .add_command(cmd("PUNSUBSCRIBE"))
                .get_packed_pipeline();

            // Execute commands
            self.con.write_all(&unsubscribe).await?;
        }

        // Receive responses
        //
        // There will be at minimum two responses - 1 for each of punsubscribe and unsubscribe
        // commands. There may be more responses if there are active subscriptions. In this case,
        // messages are received until the _subscription count_ in the responses reach zero.
        let mut received_unsub = false;
        let mut received_punsub = false;
        if self.protocol != ProtocolVersion::RESP2 {
            while let Value::Push { kind, data } =
                from_owned_redis_value(self.read_response().await?)?
            {
                if data.len() >= 2 {
                    if let Value::Int(num) = data[1] {
                        if resp3_is_pub_sub_state_cleared(
                            &mut received_unsub,
                            &mut received_punsub,
                            &kind,
                            num as isize,
                        ) {
                            break;
                        }
                    }
                }
            }
        } else {
            loop {
                let res: (Vec<u8>, (), isize) =
                    from_owned_redis_value(self.read_response().await?)?;
                if resp2_is_pub_sub_state_cleared(
                    &mut received_unsub,
                    &mut received_punsub,
                    &res.0,
                    res.2,
                ) {
                    break;
                }
            }
        }

        // Finally, the connection is back in its normal state since all subscriptions were
        // cancelled *and* all unsubscribe messages were received.
        Ok(())
    }
}

impl<C> ConnectionLike for Connection<C>
where
    C: Unpin + AsyncRead + AsyncWrite + Send,
{
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        (async move {
            if self.pubsub {
                self.exit_pubsub().await?;
            }
            self.buf.clear();
            if cmd.has_out_of_line_args() {
                write_all_segments_async(&mut self.con, &cmd.get_packed_segments()).await?;
            } else {
                cmd.write_packed_command(&mut self.buf);
                self.con.write_all(&self.buf).await?;
            }
            if cmd.is_no_response() {
                return Ok(Value::Nil);
            }
            loop {
                match self.read_response().await? {
                    Value::Push { .. } => continue,
                    val => return val.extract_error(),
                }
            }
        })
        .boxed()
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a crate::Pipeline,
        offset: usize,
        count: usize,
        _pipeline_retry_strategy: Option<PipelineRetryStrategy>,
    ) -> RedisFuture<'a, Vec<Value>> {
        (async move {
            if self.pubsub {
                self.exit_pubsub().await?;
            }

            self.buf.clear();
            if cmd.commands().iter().any(|c| c.has_out_of_line_args()) {
                write_all_segments_async(&mut self.con, &cmd.get_packed_pipeline_segments())
                    .await?;
            } else {
                cmd.write_packed_pipeline(&mut self.buf);
                self.con.write_all(&self.buf).await?;
            }

            let mut first_err = None;

            for _ in 0..offset {
                let response = self.read_response().await;
                match response {
                    Ok(Value::ServerError(err)) if first_err.is_none() && cmd.is_atomic() => {
                        // If we receive a `ServerError` here, it means the error occurred between `MULTI` and `EXEC`.
                        // As a result, the entire transaction will be discarded.
                        first_err = Some(err.into());
                    }
                    Err(err) if first_err.is_none() => {
                        first_err = Some(err);
                    }
                    _ => {}
                }
            }

            let mut rv = Vec::with_capacity(count);
            let mut count = count;
            let mut idx = 0;
            while idx < count {
                let response = self.read_response().await;
                match response {
                    Ok(item) => {
                        // RESP3 can insert push data between command replies
                        if let Value::Push { .. } = item {
                            // if that is the case we have to extend the loop and handle push data
                            count += 1;
                        } else {
                            rv.push(item);
                        }
                    }
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                idx += 1;
            }

            if let Some(err) = first_err {
                Err(err)
            } else {
                Ok(rv)
            }
        })
        .boxed()
    }

    fn get_db(&self) -> i64 {
        self.db
    }

    fn is_closed(&self) -> bool {
        // always false for AsyncRead + AsyncWrite (cant do better)
        false
    }
}

/// Represents a `PubSub` connection.
pub struct PubSub<C = Pin<Box<dyn AsyncStream + Send + Sync>>>(Connection<C>);

/// Represents a `Monitor` connection.
pub struct Monitor<C = Pin<Box<dyn AsyncStream + Send + Sync>>>(Connection<C>);

impl<C> PubSub<C>
where
    C: Unpin + AsyncRead + AsyncWrite + Send,
{
    fn new(con: Connection<C>) -> Self {
        Self(con)
    }

    /// Subscribes to a new channel.
    pub async fn subscribe<T: ToRedisArgs>(&mut self, channel: T) -> RedisResult<()> {
        let mut cmd = cmd("SUBSCRIBE");
        cmd.arg(channel);
        if self.0.protocol != ProtocolVersion::RESP2 {
            cmd.set_no_response(true);
        }
        cmd.query_async(&mut self.0).await
    }

    /// Subscribes to a new channel with a pattern.
    pub async fn psubscribe<T: ToRedisArgs>(&mut self, pchannel: T) -> RedisResult<()> {
        let mut cmd = cmd("PSUBSCRIBE");
        cmd.arg(pchannel);
        if self.0.protocol != ProtocolVersion::RESP2 {
            cmd.set_no_response(true);
        }
        cmd.query_async(&mut self.0).await
    }

    /// Unsubscribes from a channel.
    pub async fn unsubscribe<T: ToRedisArgs>(&mut self, channel: T) -> RedisResult<()> {
        let mut cmd = cmd("UNSUBSCRIBE");
        cmd.arg(channel);
        if self.0.protocol != ProtocolVersion::RESP2 {
            cmd.set_no_response(true);
        }
        cmd.query_async(&mut self.0).await
    }

    /// Unsubscribes from a channel with a pattern.
    pub async fn punsubscribe<T: ToRedisArgs>(&mut self, pchannel: T) -> RedisResult<()> {
        let mut cmd = cmd("PUNSUBSCRIBE");
        cmd.arg(pchannel);
        if self.0.protocol != ProtocolVersion::RESP2 {
            cmd.set_no_response(true);
        }
        cmd.query_async(&mut self.0).await
    }

    /// Returns [`Stream`] of [`Msg`]s from this [`PubSub`]s subscriptions.
    ///
    /// The message itself is still generic and can be converted into an appropriate type through
    /// the helper methods on it.
    pub fn on_message(&mut self) -> impl Stream<Item = Msg> + '_ {
        // Taking the bytes leaves the decoder empty, so a later call cannot deliver a
        // message this stream already delivered.
        let leftover = self.0.take_decoder_buffer();
        framed_with_leftover(&mut self.0.con, leftover)
            .filter_map(|msg| Box::pin(async move { Msg::from_value(&msg.ok()?.ok()?) }))
    }

    /// Returns [`Stream`] of [`Msg`]s from this [`PubSub`]s subscriptions consuming it.
    ///
    /// The message itself is still generic and can be converted into an appropriate type through
    /// the helper methods on it.
    /// This can be useful in cases where the stream needs to be returned or held by something other
    /// than the [`PubSub`].
    pub fn into_on_message(mut self) -> impl Stream<Item = Msg> {
        let leftover = self.0.take_decoder_buffer();
        framed_with_leftover(self.0.con, leftover)
            .filter_map(|msg| Box::pin(async move { Msg::from_value(&msg.ok()?.ok()?) }))
    }

    /// Exits from `PubSub` mode and converts [`PubSub`] into [`Connection`].
    #[deprecated(note = "aio::Connection is deprecated")]
    pub async fn into_connection(mut self) -> Connection<C> {
        self.0.exit_pubsub().await.ok();

        self.0
    }
}

impl<C> Monitor<C>
where
    C: Unpin + AsyncRead + AsyncWrite + Send,
{
    /// Create a [`Monitor`] from a [`Connection`]
    pub fn new(con: Connection<C>) -> Self {
        Self(con)
    }

    /// Deliver the MONITOR command to this [`Monitor`]ing wrapper.
    pub async fn monitor(&mut self) -> RedisResult<()> {
        cmd("MONITOR").query_async(&mut self.0).await
    }

    /// Returns [`Stream`] of [`FromRedisValue`] values from this [`Monitor`]ing connection
    pub fn on_message<T: FromRedisValue>(&mut self) -> impl Stream<Item = T> + '_ {
        // Taking the bytes leaves the decoder empty, so a later call cannot deliver a
        // line this stream already delivered.
        let leftover = self.0.take_decoder_buffer();
        framed_with_leftover(&mut self.0.con, leftover).filter_map(|value| {
            Box::pin(async move { T::from_owned_redis_value(value.ok()?.ok()?).ok() })
        })
    }

    /// Returns [`Stream`] of [`FromRedisValue`] values from this [`Monitor`]ing connection
    pub fn into_on_message<T: FromRedisValue>(mut self) -> impl Stream<Item = T> {
        let leftover = self.0.take_decoder_buffer();
        framed_with_leftover(self.0.con, leftover).filter_map(|value| {
            Box::pin(async move { T::from_owned_redis_value(value.ok()?.ok()?).ok() })
        })
    }
}

/// Original capacity of a stream codec's read buffer; the same as tokio's
/// `FramedRead` default.
const STREAM_READ_BUF_CAPACITY: usize = 8 * 1024;

/// Builds a stream's read buffer holding `leftover`.
///
/// Created with [`STREAM_READ_BUF_CAPACITY`] and then filled, rather than with
/// `BytesMut::from(leftover)`: `BytesMut` remembers the capacity it was
/// created with (growing it later does not change that), and `ValueCodec`
/// splits small frames off the read buffer, so each refill made while the
/// caller still holds such values allocates a new buffer of at least that
/// original capacity. A buffer created from a short leftover remembers no
/// capacity, and those refills would offer reads of a single byte and grow
/// from there; one created from a leftover of 16 KiB or more would make every
/// such refill that large (rounded down to a power of two, up to 64 KiB).
fn read_buf_with_leftover(leftover: &[u8]) -> bytes::BytesMut {
    let mut buf = bytes::BytesMut::with_capacity(STREAM_READ_BUF_CAPACITY);
    buf.extend_from_slice(leftover);
    buf
}

/// Builds a [`ValueCodec`] [`Framed`] over `con`, seeding its read buffer with
/// the `leftover` bytes the connection decoder read past the handshake.
///
/// A stream handshake (`MONITOR`, `SUBSCRIBE`, `PSUBSCRIBE`) is parsed through
/// `Connection::decoder`, which reads from the socket in small chunks. A busy server
/// sends the first stream payload in the same write as the handshake reply, so one
/// chunk holds both and the payload stays buffered inside the decoder. Building the
/// stream's codec over the bare socket would drop that buffer, and the damage
/// depends on how much was buffered: a complete frame is lost outright, while a
/// partial frame leaves the new codec resuming mid-frame, which fails to parse and
/// ends the stream before it delivers anything. Seeding the read buffer with the
/// leftover bytes avoids both.
///
/// The `Monitor` and `PubSub` stream constructors all route through here, over the
/// borrowed `&mut con` and the moved `con` alike, so every path stays in step.
fn framed_with_leftover<C>(con: C, leftover: bytes::BytesMut) -> Framed<C, ValueCodec>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    let mut parts = FramedParts::new::<Vec<u8>>(con, ValueCodec::default());
    parts.read_buf = leftover;
    Framed::from_parts(parts)
}

pub(crate) async fn get_socket_addrs(
    host: &str,
    port: u16,
) -> RedisResult<impl Iterator<Item = SocketAddr> + Send + '_> {
    #[cfg(feature = "tokio-comp")]
    let socket_addrs = lookup_host((host, port)).await?;

    let mut socket_addrs = socket_addrs.peekable();
    match socket_addrs.peek() {
        Some(_) => Ok(socket_addrs),
        None => Err(RedisError::from((
            ErrorKind::InvalidClientConfig,
            "No address found for host",
        ))),
    }
}

/// How long a connection attempt to one resolved address runs before the next address is also
/// tried. This is the default "Connection Attempt Delay" of RFC 8305 (Happy Eyeballs v2).
const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// The delay between connection attempts to `addr_count` addresses: [`CONNECTION_ATTEMPT_DELAY`],
/// shortened so that every address has been tried by half of `budget`, the time left for the
/// connect. Without the cap, a short connection timeout would expire before the next address is
/// tried, and an unresponsive first address would make every connection attempt fail. With
/// little time left, the delay tends to zero and the attempts start almost together.
fn connection_attempt_delay(budget: Option<Duration>, addr_count: usize) -> Duration {
    let Some(timeout) = budget else {
        return CONNECTION_ATTEMPT_DELAY;
    };
    let slots = u32::try_from(addr_count.max(1))
        .unwrap_or(u32::MAX)
        .saturating_mul(2);
    CONNECTION_ATTEMPT_DELAY.min(timeout / slots)
}

/// Orders resolved addresses for [`connect_staggered`]: the resolver's first address stays first,
/// then the address families alternate (RFC 8305, section 4), keeping the resolver's order within
/// each family. Addresses of a single family keep their order.
fn interleave_address_families(addrs: impl Iterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let addrs: Vec<SocketAddr> = addrs.collect();
    let Some(first_is_ipv6) = addrs.first().map(SocketAddr::is_ipv6) else {
        return addrs;
    };
    let (mut first_family, mut other_family): (VecDeque<_>, VecDeque<_>) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv6() == first_is_ipv6);
    let mut ordered = Vec::with_capacity(first_family.len() + other_family.len());
    while !first_family.is_empty() || !other_family.is_empty() {
        ordered.extend(first_family.pop_front());
        ordered.extend(other_family.pop_front());
    }
    ordered
}

/// Connects to the first of `addrs` that accepts, opening as few connections as possible.
///
/// Addresses are tried in order. The next address is tried as soon as the current attempt fails,
/// or once it has run for `delay` without finishing; earlier attempts keep running. An attempt
/// covers everything `connect` does, which for TLS includes the handshake, so a handshake slower
/// than `delay` also starts the next attempt. The first
/// attempt to succeed wins, and dropping the remaining attempts cancels them. When the first
/// address connects within `delay`, which is the common case, only one connection is opened.
///
/// When every attempt fails, returns the error of the last one to fail.
async fn connect_staggered<S, F, Fut>(
    addrs: Vec<SocketAddr>,
    delay: Duration,
    mut connect: F,
) -> RedisResult<S>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = RedisResult<S>>,
{
    let mut pending = addrs.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut last_error = None;
    loop {
        if in_flight.is_empty() {
            match pending.next() {
                Some(addr) => in_flight.push(connect(addr)),
                None => break,
            }
        }
        let finished = if pending.len() == 0 {
            in_flight.next().await
        } else {
            match ::tokio::time::timeout(delay, in_flight.next()).await {
                Ok(finished) => finished,
                Err(_elapsed) => {
                    if let Some(addr) = pending.next() {
                        in_flight.push(connect(addr));
                    }
                    continue;
                }
            }
        };
        match finished {
            Some(Ok(connection)) => return Ok(connection),
            Some(Err(err)) => {
                tracing::debug!("Connection attempt failed: {err}");
                last_error = Some(err);
                if let Some(addr) = pending.next() {
                    in_flight.push(connect(addr));
                }
            }
            None => {}
        }
    }
    Err(last_error.unwrap_or_else(|| {
        RedisError::from((ErrorKind::InvalidClientConfig, "No address found for host"))
    }))
}

/// Resolves `host` and returns its addresses in dial order, with the delay between attempts to
/// them; see [`dial_plan`].
async fn resolve_for_dial(
    host: &str,
    port: u16,
    connection_timeout: Option<Duration>,
) -> RedisResult<(Vec<SocketAddr>, Duration)> {
    dial_plan(get_socket_addrs(host, port), connection_timeout).await
}

/// Runs `resolve` and returns the addresses it gives in dial order, with the delay between
/// attempts to them. The time `resolve` takes counts against `connection_timeout`, so the delay
/// is computed from what is left of it. Time the caller spent before this call, such as earlier
/// retries under the same timeout, is not counted.
async fn dial_plan<I: Iterator<Item = SocketAddr>>(
    resolve: impl Future<Output = RedisResult<I>>,
    connection_timeout: Option<Duration>,
) -> RedisResult<(Vec<SocketAddr>, Duration)> {
    let started = ::tokio::time::Instant::now();
    let socket_addrs = interleave_address_families(resolve.await?);
    let remaining = connection_timeout.map(|timeout| timeout.saturating_sub(started.elapsed()));
    let delay = connection_attempt_delay(remaining, socket_addrs.len());
    Ok((socket_addrs, delay))
}

/// Logs the creation of a connection, including its type, the node, and optionally its IP address.
fn log_conn_creation<T>(conn_type: &str, node: T, ip: Option<IpAddr>)
where
    T: std::fmt::Debug,
{
    tracing::debug!(
        "Creating {conn_type} connection for node: {node:?}{}",
        ip.map(|ip| format!(", IP: {ip:?}")).unwrap_or_default()
    );
}

/// Opens a connection to `connection_info`. When its host name resolves to several addresses,
/// `connection_timeout` (the caller's limit on the whole connect) shortens the delay between
/// attempts to them; see [`connection_attempt_delay`].
pub(crate) async fn connect_simple<T: RedisRuntime>(
    connection_info: &ConnectionInfo,
    _socket_addr: Option<SocketAddr>,
    tcp_nodelay: bool,
    connection_timeout: Option<Duration>,
) -> RedisResult<(T, Option<IpAddr>)> {
    Ok(match connection_info.addr {
        ConnectionAddr::Tcp(ref host, port) => {
            if let Some(socket_addr) = _socket_addr {
                return Ok::<_, RedisError>((
                    <T>::connect_tcp(socket_addr, tcp_nodelay).await?,
                    Some(socket_addr.ip()),
                ));
            }
            let (socket_addrs, delay) = resolve_for_dial(host, port, connection_timeout).await?;
            connect_staggered(socket_addrs, delay, |socket_addr| {
                log_conn_creation("TCP", format!("{host}:{port}"), Some(socket_addr.ip()));
                async move {
                    Ok::<_, RedisError>((
                        <T>::connect_tcp(socket_addr, tcp_nodelay).await?,
                        Some(socket_addr.ip()),
                    ))
                }
            })
            .await?
        }

        ConnectionAddr::TcpTls {
            ref host,
            port,
            insecure,
            ref tls_params,
        } => {
            if let Some(socket_addr) = _socket_addr {
                return Ok::<_, RedisError>((
                    <T>::connect_tcp_tls(host, socket_addr, insecure, tls_params, tcp_nodelay)
                        .await?,
                    Some(socket_addr.ip()),
                ));
            }
            let (socket_addrs, delay) = resolve_for_dial(host, port, connection_timeout).await?;
            connect_staggered(socket_addrs, delay, |socket_addr| {
                log_conn_creation(
                    "TCP with TLS",
                    format!("{host}:{port}"),
                    Some(socket_addr.ip()),
                );
                async move {
                    Ok::<_, RedisError>((
                        <T>::connect_tcp_tls(host, socket_addr, insecure, tls_params, tcp_nodelay)
                            .await?,
                        Some(socket_addr.ip()),
                    ))
                }
            })
            .await?
        }

        #[cfg(unix)]
        ConnectionAddr::Unix(ref path) => {
            log_conn_creation("UDS", path, None);
            (<T>::connect_unix(path).await?, None)
        }

        #[cfg(not(unix))]
        ConnectionAddr::Unix(_) => {
            return Err(RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Cannot connect to unix sockets \
                 on this platform",
            )))
        }
    })
}

#[cfg(all(test, feature = "tokio-comp"))]
mod staggered_connect_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn io_error(msg: &str) -> RedisError {
        RedisError::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            msg.to_string(),
        ))
    }

    /// How a fake connection attempt to an address behaves.
    #[derive(Clone, Copy)]
    enum Outcome {
        /// Succeeds after this many milliseconds.
        Connect(u64),
        /// Fails after this many milliseconds.
        Fail(u64),
        /// Never finishes.
        Hang,
    }

    /// Runs `connect_staggered` over `addrs` with fake attempts and returns its result, plus
    /// each started attempt's address and start time in milliseconds after the call.
    async fn run(addrs: &[(&str, Outcome)]) -> (RedisResult<SocketAddr>, Vec<(SocketAddr, u128)>) {
        let outcomes: Vec<(SocketAddr, Outcome)> =
            addrs.iter().map(|(a, o)| (addr(a), *o)).collect();
        let started = Arc::new(Mutex::new(Vec::new()));
        let begin = ::tokio::time::Instant::now();
        let result = connect_staggered(
            outcomes.iter().map(|(a, _)| *a).collect(),
            CONNECTION_ATTEMPT_DELAY,
            |socket_addr| {
                started
                    .lock()
                    .unwrap()
                    .push((socket_addr, begin.elapsed().as_millis()));
                let outcome = outcomes.iter().find(|(a, _)| *a == socket_addr).unwrap().1;
                async move {
                    match outcome {
                        Outcome::Connect(ms) => {
                            ::tokio::time::sleep(Duration::from_millis(ms)).await;
                            Ok(socket_addr)
                        }
                        Outcome::Fail(ms) => {
                            ::tokio::time::sleep(Duration::from_millis(ms)).await;
                            Err(io_error(&socket_addr.to_string()))
                        }
                        Outcome::Hang => std::future::pending().await,
                    }
                }
            },
        )
        .await;
        let started = started.lock().unwrap().clone();
        (result, started)
    }

    #[tokio::test(start_paused = true)]
    async fn fast_first_address_opens_one_connection() {
        let (result, started) = run(&[
            ("127.0.0.1:6379", Outcome::Connect(10)),
            ("127.0.0.2:6379", Outcome::Connect(10)),
            ("127.0.0.3:6379", Outcome::Connect(10)),
        ])
        .await;
        assert_eq!(result.unwrap(), addr("127.0.0.1:6379"));
        assert_eq!(started, vec![(addr("127.0.0.1:6379"), 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attempt_starts_next_address_immediately() {
        let (result, started) = run(&[
            ("127.0.0.1:6379", Outcome::Fail(10)),
            ("127.0.0.2:6379", Outcome::Connect(10)),
        ])
        .await;
        assert_eq!(result.unwrap(), addr("127.0.0.2:6379"));
        assert_eq!(
            started,
            vec![(addr("127.0.0.1:6379"), 0), (addr("127.0.0.2:6379"), 10)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_attempt_starts_next_address_after_delay() {
        let (result, started) = run(&[
            ("127.0.0.1:6379", Outcome::Hang),
            ("127.0.0.2:6379", Outcome::Connect(10)),
            ("127.0.0.3:6379", Outcome::Connect(10)),
        ])
        .await;
        assert_eq!(result.unwrap(), addr("127.0.0.2:6379"));
        assert_eq!(
            started,
            vec![(addr("127.0.0.1:6379"), 0), (addr("127.0.0.2:6379"), 250)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn earlier_attempt_can_still_win() {
        let (result, started) = run(&[
            ("127.0.0.1:6379", Outcome::Connect(300)),
            ("127.0.0.2:6379", Outcome::Connect(100)),
        ])
        .await;
        assert_eq!(result.unwrap(), addr("127.0.0.1:6379"));
        assert_eq!(started.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn all_failed_reports_last_failure() {
        let (result, _) = run(&[
            ("127.0.0.1:6379", Outcome::Fail(300)),
            ("127.0.0.2:6379", Outcome::Fail(10)),
        ])
        .await;
        // 127.0.0.2 starts at 250 ms and fails at 260 ms; 127.0.0.1 fails last, at 300 ms.
        let err = result.unwrap_err();
        assert!(err.to_string().contains("127.0.0.1:6379"), "{err}");
    }

    #[tokio::test]
    async fn no_addresses_is_an_error() {
        let result = connect_staggered(Vec::new(), CONNECTION_ATTEMPT_DELAY, |a| async move {
            Ok::<_, RedisError>(a)
        })
        .await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidClientConfig);
    }

    /// Connects to `localhost` while it resolves to both `127.0.0.1` and `::1`, with a listener
    /// on each. Only one of them should get each connection. Loopback connects finish so quickly
    /// that racing both addresses often opens only one connection too, so this checks the whole
    /// path end to end; the paused-clock tests above check the dial order and delays.
    #[tokio::test]
    async fn localhost_with_two_addresses_opens_one_connection() {
        const CONNECTS: usize = 20;
        let addrs: Vec<SocketAddr> = match lookup_host(("localhost", 0)).await {
            Ok(addrs) => addrs.collect(),
            Err(_) => return,
        };
        if !(addrs.iter().any(SocketAddr::is_ipv4) && addrs.iter().any(SocketAddr::is_ipv6)) {
            eprintln!("skipped: localhost doesn't resolve to both IPv4 and IPv6");
            return;
        }
        let v4 = ::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let port = v4.local_addr().unwrap().port();
        let Ok(v6) = ::tokio::net::TcpListener::bind(("::1", port)).await else {
            eprintln!("skipped: couldn't bind [::1]:{port}");
            return;
        };
        let info = ConnectionInfo {
            addr: ConnectionAddr::Tcp("localhost".to_string(), port),
            redis: Default::default(),
        };
        let mut streams = Vec::new();
        for _ in 0..CONNECTS {
            let (stream, _ip) = connect_simple::<crate::aio::tokio::Tokio>(&info, None, true, None)
                .await
                .unwrap();
            streams.push(stream);
        }

        // Give any other connection time to arrive, then count what each listener accepted.
        ::tokio::time::sleep(CONNECTION_ATTEMPT_DELAY * 2).await;
        let mut accepted = 0;
        for listener in [&v4, &v6] {
            while let Ok(Ok(_)) =
                ::tokio::time::timeout(Duration::from_millis(10), listener.accept()).await
            {
                accepted += 1;
            }
        }
        assert_eq!(accepted, CONNECTS);
    }

    /// Resolves to two addresses after `resolve_ms` and returns the planned attempt delay.
    async fn planned_delay(timeout: Option<Duration>, resolve_ms: u64) -> Duration {
        let resolve = async move {
            ::tokio::time::sleep(Duration::from_millis(resolve_ms)).await;
            Ok::<_, RedisError>(vec![addr("127.0.0.1:6379"), addr("127.0.0.2:6379")].into_iter())
        };
        dial_plan(resolve, timeout).await.unwrap().1
    }

    #[tokio::test(start_paused = true)]
    async fn resolving_time_counts_against_the_timeout() {
        let one_second = Some(Duration::from_secs(1));
        assert_eq!(planned_delay(one_second, 0).await, CONNECTION_ATTEMPT_DELAY);
        // 100 ms left for 2 addresses: tried by 50 ms, so 25 ms apart.
        assert_eq!(
            planned_delay(one_second, 900).await,
            Duration::from_millis(25)
        );
        assert_eq!(planned_delay(one_second, 2000).await, Duration::ZERO);
        assert_eq!(planned_delay(None, 2000).await, CONNECTION_ATTEMPT_DELAY);
    }

    #[test]
    fn attempt_delay_leaves_time_for_every_address() {
        assert_eq!(connection_attempt_delay(None, 3), CONNECTION_ATTEMPT_DELAY);
        let two_seconds = Some(Duration::from_secs(2));
        assert_eq!(
            connection_attempt_delay(two_seconds, 2),
            CONNECTION_ATTEMPT_DELAY
        );
        assert_eq!(
            connection_attempt_delay(two_seconds, 8),
            Duration::from_millis(125)
        );
        let short = Some(Duration::from_millis(250));
        assert_eq!(
            connection_attempt_delay(short, 2),
            Duration::from_micros(62_500)
        );
        assert_eq!(
            connection_attempt_delay(short, 0),
            Duration::from_millis(125)
        );
        assert_eq!(
            connection_attempt_delay(Some(Duration::MAX), 2),
            CONNECTION_ATTEMPT_DELAY
        );
    }

    #[test]
    fn interleaves_address_families_starting_with_the_first() {
        let input = [
            "[::1]:1",
            "[::2]:1",
            "[::3]:1",
            "127.0.0.1:1",
            "127.0.0.2:1",
        ]
        .map(addr);
        assert_eq!(
            interleave_address_families(input.into_iter()),
            [
                "[::1]:1",
                "127.0.0.1:1",
                "[::2]:1",
                "127.0.0.2:1",
                "[::3]:1"
            ]
            .map(addr)
        );
        let input = ["127.0.0.1:1", "[::1]:1", "127.0.0.2:1", "127.0.0.3:1"].map(addr);
        assert_eq!(
            interleave_address_families(input.into_iter()),
            ["127.0.0.1:1", "[::1]:1", "127.0.0.2:1", "127.0.0.3:1"].map(addr)
        );
    }

    #[test]
    fn single_family_order_is_kept() {
        let input = ["10.0.0.3:1", "10.0.0.1:1", "10.0.0.2:1"].map(addr);
        assert_eq!(interleave_address_families(input.into_iter()), input);
        assert!(interleave_address_families(std::iter::empty()).is_empty());
    }
}

#[cfg(all(test, feature = "tokio-comp"))]
mod monitor_tests {
    use super::*;
    use ::tokio::io::{duplex, AsyncWriteExt, DuplexStream};
    use ::tokio::sync::oneshot;

    // A MONITOR line as the server sends it: a RESP simple string.
    const MONITOR_LINE: &str = "+1720000000.000000 [0 127.0.0.1:6379] \"SET\" \"k\" \"v\"\r\n";

    // Calls `on_message` from code that is generic over the item type. This only
    // compiles while `on_message` puts no lifetime bound on `T`.
    fn generic_on_message<T: FromRedisValue>(
        monitor: &mut Monitor<DuplexStream>,
    ) -> impl Stream<Item = T> + '_ {
        monitor.on_message::<T>()
    }

    // Wraps a `Monitor` around the client end of an in-memory duplex, matching a
    // connection that has finished setup. The decoder starts empty; each test fills
    // it by running the real `MONITOR` handshake through `monitor()`.
    fn monitor_over(client: DuplexStream) -> Monitor<DuplexStream> {
        Monitor::new(Connection {
            con: client,
            buf: Vec::new(),
            decoder: combine::stream::Decoder::new(),
            db: 0,
            pubsub: false,
            protocol: ProtocolVersion::RESP2,
        })
    }

    // The server can pack the first monitor line into the same segment as the `+OK`
    // handshake reply. `monitor()` reads `+OK` through the decoder, which over-reads
    // and leaves the whole monitor line sitting in `decoder`. The borrowed
    // `on_message()` has to hand that line back: dropping the buffer (the codec built
    // over the bare socket) hangs here, because the socket has nothing left to read.
    #[tokio::test]
    async fn on_message_delivers_fully_buffered_line() {
        let (client, mut server) = duplex(4096);

        let mut handshake = String::from("+OK\r\n");
        handshake.push_str(MONITOR_LINE);
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut monitor = monitor_over(client);
        monitor.monitor().await.unwrap();

        // Check the precondition instead of assuming it: the handshake read has to
        // pull the whole monitor line into the decoder, so the socket holds nothing more.
        assert_eq!(
            monitor.0.decoder.buffer(),
            MONITOR_LINE.as_bytes(),
            "handshake did not buffer the monitor line, so the test would not exercise the handoff"
        );

        // Hold the server end open so a buffer-dropping stream blocks on the socket
        // rather than seeing end of input, which makes a timeout here a real failure signal.
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = generic_on_message::<String>(&mut monitor);
        let line = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("borrowed on_message dropped the buffered monitor line")
            .expect("stream ended before delivering the buffered monitor line");
        assert!(line.contains("\"SET\""), "unexpected monitor line: {line}");
    }

    // When only part of the first monitor line was buffered with `+OK`, the borrowed
    // `on_message()` has to resume the frame from the buffered prefix and read the rest
    // from the socket. A fresh codec over the bare socket starts mid-frame on the
    // remaining bytes, hits a parse error, and ends the stream with zero lines.
    #[tokio::test]
    async fn on_message_recovers_partially_buffered_line() {
        let (client, mut server) = duplex(4096);

        let split = MONITOR_LINE.len() / 2;
        let mut first = String::from("+OK\r\n");
        first.push_str(&MONITOR_LINE[..split]);
        server.write_all(first.as_bytes()).await.unwrap();

        let mut monitor = monitor_over(client);
        monitor.monitor().await.unwrap();

        // Check the precondition: the prefix has to be sitting in the decoder mid-frame,
        // which is what makes dropping it resume parsing at the wrong offset.
        assert_eq!(
            monitor.0.decoder.buffer(),
            &MONITOR_LINE.as_bytes()[..split],
            "handshake did not buffer the partial monitor line prefix"
        );

        // Send the remainder only after the handshake read has buffered the prefix, then
        // hold the server end open until the test drops `_stop_tx`. A stream that
        // mishandles the prefix then blocks on the socket instead of seeing end of input, which
        // keeps a timeout here meaningful.
        let rest = MONITOR_LINE[split..].to_string();
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            server.write_all(rest.as_bytes()).await.unwrap();
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = monitor.on_message::<String>();
        let line = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("borrowed on_message terminated on the partially buffered line")
            .expect("stream ended before delivering the partially buffered line");
        assert!(line.contains("\"SET\""), "unexpected monitor line: {line}");
    }

    // The borrowed path hands the decoder's bytes to the stream, so it also has to take
    // them out of the decoder. Otherwise dropping one stream and building another
    // replays lines the first stream already delivered.
    #[tokio::test]
    async fn on_message_does_not_replay_buffered_line_across_streams() {
        let (client, mut server) = duplex(4096);

        let mut handshake = String::from("+OK\r\n");
        handshake.push_str(MONITOR_LINE);
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut monitor = monitor_over(client);
        monitor.monitor().await.unwrap();
        assert_eq!(monitor.0.decoder.buffer(), MONITOR_LINE.as_bytes());

        {
            let mut first = monitor.on_message::<String>();
            let line = ::tokio::time::timeout(std::time::Duration::from_secs(2), first.next())
                .await
                .expect("first borrowed stream did not deliver the buffered line")
                .expect("first borrowed stream ended early");
            assert!(line.contains("\"SET\""), "unexpected monitor line: {line}");
        }

        // The first stream consumed the line, so a second stream must not see it again.
        // Only the server's next write should ever surface here.
        let mut second = monitor.on_message::<String>();
        let replayed =
            ::tokio::time::timeout(std::time::Duration::from_millis(200), second.next()).await;
        assert!(
            replayed.is_err(),
            "second borrowed stream replayed an already-delivered line: {replayed:?}"
        );

        drop(second);
        drop(server);
    }

    // The handshake read can over-read past the first line: two lines share the segment
    // that carried `+OK`, and the decoder's fixed 64-byte first read window leaves the
    // whole first line plus the start of the second in the decoder. A single borrowed
    // stream owns that leftover, so it has to hand back both lines in order, decoding
    // the first from the seeded buffer and completing the second from the socket.
    #[tokio::test]
    async fn on_message_delivers_two_buffered_lines() {
        let (client, mut server) = duplex(4096);

        let mut handshake = String::from("+OK\r\n");
        handshake.push_str(MONITOR_LINE);
        handshake.push_str(MONITOR_LINE);
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut monitor = monitor_over(client);
        monitor.monitor().await.unwrap();

        // Check the precondition: the leftover has to hold the whole first line, plus
        // however much of the second the read window reached, so the stream decodes one
        // line from the buffer and completes the next from the socket.
        let two_lines = format!("{MONITOR_LINE}{MONITOR_LINE}");
        let buffered = monitor.0.decoder.buffer();
        assert!(
            buffered.starts_with(MONITOR_LINE.as_bytes()),
            "handshake did not buffer the whole first monitor line: {buffered:?}"
        );
        assert!(
            two_lines.as_bytes().starts_with(buffered),
            "buffered bytes are not a prefix of the two monitor lines: {buffered:?}"
        );

        // Hold the server end open so a stream that mishandles the second line blocks
        // on the socket rather than seeing end of input, which makes a timeout a real failure.
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = monitor.on_message::<String>();
        for nth in ["first", "second"] {
            let line = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                .await
                .unwrap_or_else(|_| {
                    panic!("borrowed on_message did not deliver the {nth} buffered line")
                })
                .unwrap_or_else(|| {
                    panic!("stream ended before delivering the {nth} buffered line")
                });
            assert!(line.contains("\"SET\""), "unexpected monitor line: {line}");
        }
    }
}

#[cfg(all(test, feature = "tokio-comp"))]
mod pubsub_tests {
    use super::*;
    use ::tokio::io::{duplex, AsyncWriteExt, DuplexStream};
    use ::tokio::sync::oneshot;

    // Kept short so the subscribe confirmation (30 bytes) and one message frame
    // (32 bytes) both fit the decoder's fixed 64-byte first read window, which is what
    // lets a test distinguish a wholly buffered frame from a partial one.
    const CHANNEL: &str = "c";
    const PAYLOAD: &str = "hi";

    // The RESP2 confirmation the server sends in reply to SUBSCRIBE.
    fn subscribe_confirmation() -> String {
        format!(
            "*3\r\n$9\r\nsubscribe\r\n${}\r\n{}\r\n:1\r\n",
            CHANNEL.len(),
            CHANNEL
        )
    }

    // The RESP2 frame for a published message on `CHANNEL`.
    fn message_frame() -> String {
        format!(
            "*3\r\n$7\r\nmessage\r\n${}\r\n{}\r\n${}\r\n{}\r\n",
            CHANNEL.len(),
            CHANNEL,
            PAYLOAD.len(),
            PAYLOAD
        )
    }

    // Wraps a `PubSub` around the client end of an in-memory duplex, matching a
    // connection that has finished setup. The decoder starts empty; each test fills
    // it by running the real `SUBSCRIBE` handshake through `subscribe()` in RESP2,
    // where the confirmation is parsed through `decoder` and no_response is not set.
    fn pubsub_over(client: DuplexStream) -> PubSub<DuplexStream> {
        PubSub::new(Connection {
            con: client,
            buf: Vec::new(),
            decoder: combine::stream::Decoder::new(),
            db: 0,
            pubsub: false,
            protocol: ProtocolVersion::RESP2,
        })
    }

    fn assert_expected_message(msg: Msg) {
        assert_eq!(msg.get_channel_name(), CHANNEL, "unexpected channel");
        assert_eq!(
            msg.get_payload::<String>().unwrap(),
            PAYLOAD,
            "unexpected payload"
        );
    }

    // The server can pack the first published message into the same segment as the
    // subscribe confirmation. `subscribe()` reads the confirmation through the decoder,
    // whose first read window is a fixed 64 bytes, so a 30-byte confirmation and a
    // 32-byte frame arrive together and the whole frame is left sitting in `decoder`.
    // The borrowed `on_message()` has to hand that frame back: dropping the buffer (the
    // codec built over the bare socket) hangs here, because the socket has nothing
    // left to read.
    #[tokio::test]
    async fn on_message_delivers_fully_buffered_message() {
        let (client, mut server) = duplex(4096);

        let mut handshake = subscribe_confirmation();
        handshake.push_str(&message_frame());
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut pubsub = pubsub_over(client);
        pubsub.subscribe(CHANNEL).await.unwrap();

        // Check the precondition instead of assuming it: the handshake read has to pull
        // the whole message frame into the decoder, so the socket holds nothing more.
        assert_eq!(
            pubsub.0.decoder.buffer(),
            message_frame().as_bytes(),
            "handshake did not buffer the whole message frame, so the test would not exercise the handoff"
        );

        // Hold the server end open so a buffer-dropping stream blocks on the socket
        // rather than seeing end of input, which makes a timeout here a real failure signal.
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = pubsub.on_message();
        let msg = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("borrowed on_message dropped the buffered message")
            .expect("stream ended before delivering the buffered message");
        assert_expected_message(msg);
    }

    // The consuming `into_on_message()` moves the socket out of the `PubSub`, so it has
    // its own chance to leave the decoder's bytes behind. It owes the caller the same
    // frame the borrowed path does, and this is the path a caller holding the stream
    // past the `PubSub` takes.
    #[tokio::test]
    async fn into_on_message_delivers_fully_buffered_message() {
        let (client, mut server) = duplex(4096);

        let mut handshake = subscribe_confirmation();
        handshake.push_str(&message_frame());
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut pubsub = pubsub_over(client);
        pubsub.subscribe(CHANNEL).await.unwrap();

        // Check the precondition instead of assuming it: the handshake read has to pull
        // the whole message frame into the decoder, so the socket holds nothing more.
        assert_eq!(
            pubsub.0.decoder.buffer(),
            message_frame().as_bytes(),
            "handshake did not buffer the whole message frame, so the test would not exercise the handoff"
        );

        // Hold the server end open so a buffer-dropping stream blocks on the socket
        // rather than seeing end of input, which makes a timeout here a real failure signal.
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = pubsub.into_on_message();
        let msg = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("into_on_message dropped the buffered message")
            .expect("stream ended before delivering the buffered message");
        assert_expected_message(msg);
    }

    // When only part of the first message was buffered with the confirmation, the
    // borrowed `on_message()` has to resume the frame from the buffered prefix and read
    // the rest from the socket. A fresh codec over the bare socket starts mid-frame on
    // the remaining bytes, hits a parse error, and ends the stream with zero messages.
    #[tokio::test]
    async fn on_message_recovers_partially_buffered_message() {
        let (client, mut server) = duplex(4096);

        let frame = message_frame();
        let split = frame.len() / 2;
        let mut first = subscribe_confirmation();
        first.push_str(&frame[..split]);
        server.write_all(first.as_bytes()).await.unwrap();

        let mut pubsub = pubsub_over(client);
        pubsub.subscribe(CHANNEL).await.unwrap();

        assert_eq!(
            pubsub.0.decoder.buffer(),
            &frame.as_bytes()[..split],
            "handshake did not buffer the partial message prefix"
        );

        // Send the remainder only after the handshake read has buffered the prefix, then
        // hold the server end open until the test drops `_stop_tx`. A stream that
        // mishandles the prefix then blocks on the socket instead of seeing end of input, which
        // keeps a timeout here meaningful.
        let rest = frame[split..].to_string();
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            server.write_all(rest.as_bytes()).await.unwrap();
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = pubsub.on_message();
        let msg = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("borrowed on_message terminated on the partially buffered message")
            .expect("stream ended before delivering the partially buffered message");
        assert_expected_message(msg);
    }

    // The borrowed path hands the decoder's bytes to the stream, so it also has to take
    // them out of the decoder. Otherwise dropping one stream and building another
    // replays messages the first stream already delivered.
    #[tokio::test]
    async fn on_message_does_not_replay_buffered_message_across_streams() {
        let (client, mut server) = duplex(4096);

        let mut handshake = subscribe_confirmation();
        handshake.push_str(&message_frame());
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut pubsub = pubsub_over(client);
        pubsub.subscribe(CHANNEL).await.unwrap();
        assert_eq!(
            pubsub.0.decoder.buffer(),
            message_frame().as_bytes(),
            "handshake did not buffer the whole message frame"
        );

        {
            let mut first = pubsub.on_message();
            let msg = ::tokio::time::timeout(std::time::Duration::from_secs(2), first.next())
                .await
                .expect("first borrowed stream did not deliver the buffered message")
                .expect("first borrowed stream ended early");
            assert_expected_message(msg);
        }

        // The first stream consumed the message, so a second stream must not see it
        // again. Only the server's next write should ever surface here.
        let mut second = pubsub.on_message();
        let replayed =
            ::tokio::time::timeout(std::time::Duration::from_millis(200), second.next()).await;
        assert!(
            replayed.is_err(),
            "second borrowed stream replayed an already-delivered message: {replayed:?}"
        );

        drop(second);
        drop(server);
    }

    // The handshake read can over-read past the first message: two messages share the
    // segment that carried the subscribe confirmation, and the 64-byte read window
    // leaves the whole first frame plus the start of the second in the decoder. A
    // single borrowed stream owns that leftover, so it has to hand back both messages
    // in order, decoding the first from the seeded buffer and completing the second
    // from the socket.
    #[tokio::test]
    async fn on_message_delivers_two_buffered_messages() {
        let (client, mut server) = duplex(4096);

        let frame = message_frame();
        let mut handshake = subscribe_confirmation();
        handshake.push_str(&frame);
        handshake.push_str(&frame);
        server.write_all(handshake.as_bytes()).await.unwrap();

        let mut pubsub = pubsub_over(client);
        pubsub.subscribe(CHANNEL).await.unwrap();

        // Check the precondition: the leftover has to hold the whole first frame, plus
        // however much of the second the read window reached, so the stream decodes one
        // frame from the buffer and completes the next from the socket.
        let two_frames = format!("{frame}{frame}");
        let buffered = pubsub.0.decoder.buffer();
        assert!(
            buffered.starts_with(frame.as_bytes()),
            "handshake did not buffer the whole first message frame: {buffered:?}"
        );
        assert!(
            two_frames.as_bytes().starts_with(buffered),
            "buffered bytes are not a prefix of the two message frames: {buffered:?}"
        );

        // Hold the server end open so a stream that mishandles the second message blocks
        // on the socket rather than seeing end of input, which makes a timeout a real failure.
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let _server_task = tokio::spawn(async move {
            let _ = stop_rx.await;
            drop(server);
        });

        let mut stream = pubsub.on_message();
        for nth in ["first", "second"] {
            let msg = ::tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                .await
                .unwrap_or_else(|_| {
                    panic!("borrowed on_message did not deliver the {nth} buffered message")
                })
                .unwrap_or_else(|| {
                    panic!("stream ended before delivering the {nth} buffered message")
                });
            assert_expected_message(msg);
        }
    }
}

#[cfg(all(test, feature = "tokio-comp"))]
mod tests {
    use super::*;
    use crate::parser::test_io::{bulk_frame, ChunkedIo};
    use futures_util::StreamExt;

    /// The seeded read buffer remembers an 8 KiB original capacity whatever
    /// the leftover's size: a refill made while split values share the
    /// buffer allocates `max(unconsumed + 1, original capacity)`, so with
    /// nothing unconsumed it is exactly that original capacity.
    #[test]
    fn seeded_read_buffer_refills_at_8_kib_for_any_leftover() {
        for len in [0, 100, 5000, 20_000, 70_000] {
            let mut buf = read_buf_with_leftover(&vec![b'x'; len]);
            assert_eq!(&buf[..], &vec![b'x'; len][..]);
            // Reads fill the buffer, then everything is decoded, split off
            // and still held.
            buf.resize(buf.capacity(), b'y');
            let _held = buf.split_to(buf.len()).freeze();
            buf.reserve(1);
            assert_eq!(
                buf.capacity(),
                STREAM_READ_BUF_CAPACITY,
                "{len}-byte leftover"
            );
        }
    }

    /// A `PubSub`/`Monitor` stream's read buffer, seeded from the handshake
    /// leftover, must read in full chunks while the caller holds decoded
    /// values. Small frames are split off the read buffer, so a refill while
    /// they are alive allocates a new buffer of at least the seed's original
    /// capacity; a seed with no original capacity would make that refill
    /// offer a single byte, then grow by doubling, one read per step.
    #[test]
    fn stream_seeded_from_leftover_reads_in_full_chunks_while_values_are_held() {
        // More than the read buffer's 8 KiB of complete frames left over.
        let long: Vec<u8> = (0..100u8).flat_map(|i| bulk_frame(&[i; 97])).collect();
        assert!(long.len() > STREAM_READ_BUF_CAPACITY);
        // (decoder leftover, rest of its last frame, frames in the leftover)
        let cases: [(&[u8], &[u8], usize); 3] = [
            (b"", b"", 0),
            // The decoder holds "$3\r\nab"; the stream gets "c\r\n" first.
            (b"$3\r\nab", b"c\r\n", 1),
            (&long, b"", 100),
        ];
        for (leftover, rest, leftover_frames) in cases {
            let mut wire = rest.to_vec();
            for i in 0..200u8 {
                wire.extend_from_slice(&bulk_frame(&[i; 97]));
            }
            let (io, offered) = ChunkedIo::new(wire, 4096);
            let mut framed = framed_with_leftover(io, read_buf_with_leftover(leftover));
            let values: Vec<Value> = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    let mut values = Vec::new();
                    while let Some(v) = framed.next().await {
                        values.push(v.unwrap().unwrap());
                    }
                    values
                });
            assert_eq!(values.len(), 200 + leftover_frames);
            let offered: Vec<usize> = offered.lock().unwrap().iter().map(|&(n, _)| n).collect();
            let smallest = offered.iter().min().copied().unwrap();
            assert!(
                smallest >= 1024,
                "{}-byte leftover: a read was offered {smallest} bytes ({} reads: {offered:?})",
                leftover.len(),
                offered.len()
            );
        }
    }
}
