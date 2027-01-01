// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! The async GLIDE clients.
//!
//! [`GlideClient`] connects to a standalone deployment; [`GlideClusterClient`]
//! connects to a cluster. Both wrap the shared `glide_core::client::Client` and
//! implement [`CommandExecutor`], so all command family traits apply to them.

use crate::cmd::Cmd;
use crate::config::{GlideClientConfiguration, GlideClusterClientConfiguration};
use crate::error::GlideError;
use crate::executor::CommandExecutor;
use crate::pipeline::dispatch_pipeline;
use crate::pipeline_options::PipelineOptions;
use crate::routes::{MultiNodeRoute, Route};
use crate::value::FromValkeyValue;
use crate::{ValkeyFuture, ValkeyResult, ValkeyValue};
use async_trait::async_trait;
use bytes::Bytes;
use glide_core::client::{Client as CoreClient, FINISHED_SCAN_CURSOR};
use glide_core::cluster_scan_container::{get_cluster_scan_cursor, remove_scan_state_cursor};
use redis::cluster_routing::RoutingInfo;
use redis::{ClusterScanArgs, PushInfo, PushKind, ScanStateRC, Value};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

mod pipeline;
pub use pipeline::PipelineExt;

/// The kind of a received Pub/Sub message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PubSubMessageKind {
    /// A message on an exactly-subscribed channel (`SUBSCRIBE`).
    Message,
    /// A message on a pattern-subscribed channel (`PSUBSCRIBE`).
    PMessage,
    /// A message on a shard-subscribed channel (`SSUBSCRIBE`).
    SMessage,
}

/// A message received on a Pub/Sub subscription.
///
/// Mirrors Python's `CoreCommands.PubSubMsg`.
#[derive(Debug, Clone)]
pub struct PubSubMessage {
    /// The kind of subscription that produced the message.
    pub kind: PubSubMessageKind,
    /// The channel the message was published to.
    pub channel: Bytes,
    /// The message payload.
    pub payload: Bytes,
    /// The pattern that matched (only for [`PubSubMessageKind::PMessage`]).
    pub pattern: Option<Bytes>,
}

/// A shared receiver of Pub/Sub push messages from `glide-core`.
///
/// Semantics worth knowing:
/// - The channel is **unbounded**: a fast publisher with a slow/absent consumer
///   grows memory without bound, so callers should drain promptly.
/// - Access is guarded by a `tokio::Mutex`, making this a **single-consumer**
///   model — concurrent `get_pubsub_message` / `try_get_pubsub_message` callers
///   serialize on the lock (the async `Mutex` is held across `.await`, which is
///   correct for `tokio::Mutex`).
type PushRx = Arc<AsyncMutex<UnboundedReceiver<PushInfo>>>;

/// Build the optional push channel for a client that has subscriptions.
fn make_push_channel(
    has_subscriptions: bool,
) -> (Option<UnboundedSender<PushInfo>>, Option<PushRx>) {
    if has_subscriptions {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Some(tx), Some(Arc::new(AsyncMutex::new(rx))))
    } else {
        (None, None)
    }
}

/// The client's push receiver, or the error both clients report when Pub/Sub
/// was not configured.
fn pubsub_rx(rx: &Option<PushRx>) -> ValkeyResult<&PushRx> {
    rx.as_ref()
        .ok_or_else(|| GlideError::Request("client has no configured pub/sub subscriptions".into()))
}

/// Shared implementation of `get_pubsub_message`: wait for the next Pub/Sub
/// *message* push, skipping non-message pushes (subscribe/unsubscribe
/// confirmations, invalidations, disconnects).
async fn recv_pubsub_message(rx: &Option<PushRx>) -> ValkeyResult<PubSubMessage> {
    let mut guard = pubsub_rx(rx)?.lock().await;
    loop {
        match guard.recv().await {
            Some(push) => {
                if let Some(msg) = push_to_message(push) {
                    return Ok(msg);
                }
            }
            None => return Err(GlideError::Request("pub/sub channel closed".into())),
        }
    }
}

/// Shared implementation of `try_get_pubsub_message`: non-blocking variant of
/// [`recv_pubsub_message`]; returns `None` when no message is available.
async fn try_recv_pubsub_message(rx: &Option<PushRx>) -> ValkeyResult<Option<PubSubMessage>> {
    let mut guard = pubsub_rx(rx)?.lock().await;
    loop {
        match guard.try_recv() {
            Ok(push) => {
                if let Some(msg) = push_to_message(push) {
                    return Ok(Some(msg));
                }
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return Ok(None),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                return Err(GlideError::Request("pub/sub channel closed".into()));
            }
        }
    }
}

/// Convert a raw `PushInfo` into a [`PubSubMessage`], returning `None` for
/// non-message push kinds (subscribe/unsubscribe confirmations, invalidations,
/// disconnects).
fn push_to_message(push: PushInfo) -> Option<PubSubMessage> {
    let (kind, has_pattern) = match push.kind {
        PushKind::Message => (PubSubMessageKind::Message, false),
        PushKind::SMessage => (PubSubMessageKind::SMessage, false),
        PushKind::PMessage => (PubSubMessageKind::PMessage, true),
        _ => return None,
    };

    let mut data = push.data.into_iter();
    let message = (|| {
        let mut next = || match data.next()? {
            Value::BulkString(b) => Some(b),
            _ => None,
        };
        let pattern = if has_pattern { Some(next()?) } else { None };
        let channel = next()?;
        let payload = next()?;
        Some(PubSubMessage {
            kind,
            channel,
            payload,
            pattern,
        })
    })();

    if message.is_none() {
        glide_logger::log_warn(
            "pubsub",
            format!("skipping malformed {kind:?} push: missing or non-string channel/payload"),
        );
    }
    message
}

/// Executes a [`crate::Pipeline`] and returns command responses.
async fn run_pipeline(
    core: &CoreClient,
    pipeline: &crate::pipeline::Pipeline,
    routing: Option<RoutingInfo>,
    raise_on_error: bool,
    options: &PipelineOptions,
) -> ValkeyResult<Vec<ValkeyValue>> {
    let reply = dispatch_pipeline(core, pipeline, routing, raise_on_error, options).await?;
    match reply {
        ValkeyValue::Array(items) => Ok(items),
        // TODO #7672: Return `None` for a transaction aborted by `WATCH`, not an empty `Vec`.
        ValkeyValue::Nil => Ok(Vec::new()),
        other => unreachable!("unexpected pipeline reply from Valkey: {other:?}"),
    }
}

/// A cursor for an in-progress cluster `SCAN`.
///
/// Start a new scan with [`ClusterScanCursor::new`]. After each
/// [`GlideClusterClient::cluster_scan`] call, use the returned cursor for the
/// next iteration until [`ClusterScanCursor::is_finished`] returns `true`.
#[derive(Debug, PartialEq, Eq)]
pub struct ClusterScanCursor(String);

impl ClusterScanCursor {
    /// The id of an initial cursor.
    const INITIAL_CURSOR: &'static str = "";

    /// Create a cursor for a new cluster scan.
    pub fn new() -> Self {
        ClusterScanCursor(Self::INITIAL_CURSOR.to_owned())
    }

    /// The cursor id.
    pub fn id(&self) -> &str {
        &self.0
    }

    /// Whether the scan has not started.
    fn is_initial(&self) -> bool {
        self.0 == Self::INITIAL_CURSOR
    }

    /// Whether the scan has completed.
    pub fn is_finished(&self) -> bool {
        self.0 == FINISHED_SCAN_CURSOR
    }
}

impl Default for ClusterScanCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ClusterScanCursor {
    fn drop(&mut self) {
        // Initial and finished cursors have no scan state to clean up.
        if !self.is_initial() && !self.is_finished() {
            remove_scan_state_cursor(std::mem::take(&mut self.0));
        }
    }
}

/// An async client for a **standalone** Valkey/Redis deployment.
///
/// Mirrors Python `GlideClient`. Cheaply cloneable — clones share the same
/// underlying connection pool.
#[derive(Clone)]
pub struct GlideClient {
    inner: CoreClient,
    pubsub_rx: Option<PushRx>,
}

impl GlideClient {
    /// Connect using the given standalone configuration.
    pub async fn connect(config: GlideClientConfiguration) -> ValkeyResult<Self> {
        let request = config.to_request();
        let has_subs = config
            .pubsub_subscriptions
            .as_ref()
            .is_some_and(|s| !s.is_empty());
        let (sender, pubsub_rx) = make_push_channel(has_subs || config.force_pubsub_channel);
        let inner = CoreClient::new(request, sender)
            .await
            .map_err(GlideError::from_connection_error)?;
        Ok(GlideClient { inner, pubsub_rx })
    }

    /// Wait for the next Pub/Sub message on this client's configured
    /// subscriptions (`get_pubsub_message`). Subscribe/unsubscribe confirmations
    /// and other non-message pushes are skipped.
    ///
    /// Returns an error if the client was not configured with subscriptions.
    pub async fn get_pubsub_message(&self) -> ValkeyResult<PubSubMessage> {
        recv_pubsub_message(&self.pubsub_rx).await
    }

    /// Try to get the next Pub/Sub message without blocking
    /// (`try_get_pubsub_message`). Returns `None` if no message is currently
    /// available.
    pub async fn try_get_pubsub_message(&self) -> ValkeyResult<Option<PubSubMessage>> {
        try_recv_pubsub_message(&self.pubsub_rx).await
    }

    // TODO #7672: Return `ValkeyResult<Option<Vec<ValkeyValue>>>`
    // with `None` for a transaction aborted by `WATCH`.
    /// Execute a [`crate::pipeline::Pipeline`] with GLIDE execution options
    /// (per-call timeout, pipeline retry policy) and return the raw per-command
    /// replies. Build with [`crate::pipe()`]; `.atomic()` pipelines run as a
    /// `MULTI`/`EXEC` transaction. For plain typed execution prefer
    /// [`PipelineExt::query_async`]. When `raise_on_error` is `true`, the
    /// first errored command aborts with an error; otherwise error replies are
    /// returned inline.
    pub async fn exec(
        &self,
        pipeline: &crate::pipeline::Pipeline,
        raise_on_error: bool,
        options: &PipelineOptions,
    ) -> ValkeyResult<Vec<ValkeyValue>> {
        run_pipeline(&self.inner, pipeline, None, raise_on_error, options).await
    }

    /// Update the password used by this client to authenticate with the server,
    /// without changing the server-side password (`update_connection_password`).
    ///
    /// The new `password` is stored and used for all future (re)connections. Pass
    /// `None` to clear a previously-set password (revert to no authentication).
    ///
    /// When `immediate_auth` is `true`, an `AUTH` is issued on the live
    /// connection right away so the change takes effect without waiting for a
    /// reconnect; the call errors if that `AUTH` is rejected. When `false`, the
    /// password is only applied on the next reconnection.
    ///
    /// Mirrors Python's `update_connection_password`.
    pub async fn update_connection_password(
        &self,
        password: Option<String>,
        immediate_auth: bool,
    ) -> ValkeyResult<()> {
        // `Client` is Clone (Arc inside) and the core method needs `&mut self`,
        // so we operate on a cheap clone — same pattern as `execute_command`.
        let mut client = self.inner.clone();
        client
            .update_connection_password(password, immediate_auth)
            .await
            .map_err(GlideError::from_redis_error)?;
        Ok(())
    }
}

#[async_trait]
impl CommandExecutor for GlideClient {
    // TODO #7699: Create a span for each sampled command and attach it with `Cmd::set_span`.
    async fn execute_command(
        &self,
        mut cmd: Cmd,
        route: Option<Route>,
    ) -> ValkeyResult<ValkeyValue> {
        let routing = route.map(|r| r.to_routing_info(Some(cmd.as_redis())));
        // `Client` is Clone (Arc inside) and `send_command` needs `&mut self`,
        // so we operate on a cheap clone — exactly what every wrapper does.
        let mut client = self.inner.clone();
        let value = client
            .send_command(cmd.as_redis_mut(), routing)
            .await
            .map_err(GlideError::from_redis_error)?;
        ValkeyValue::from_redis(value)
    }
}

/// An async client for a **cluster** Valkey/Redis deployment.
///
/// Mirrors Python `GlideClusterClient`. Commands are routed automatically by the
/// core based on their keys; use the `*_with_route` helpers (or
/// [`crate::CustomCommand::custom_command_with_route`]) to override routing.
#[derive(Clone)]
pub struct GlideClusterClient {
    inner: CoreClient,
    pubsub_rx: Option<PushRx>,
}

impl GlideClusterClient {
    /// Connect using the given cluster configuration.
    pub async fn connect(config: GlideClusterClientConfiguration) -> ValkeyResult<Self> {
        let request = config.to_request();
        let has_subs = config
            .pubsub_subscriptions
            .as_ref()
            .is_some_and(|s| !s.is_empty());
        let (sender, pubsub_rx) = make_push_channel(has_subs || config.force_pubsub_channel);
        let inner = CoreClient::new(request, sender)
            .await
            .map_err(GlideError::from_connection_error)?;
        Ok(GlideClusterClient { inner, pubsub_rx })
    }

    /// Wait for the next Pub/Sub message (including shard messages) on this
    /// client's configured subscriptions.
    pub async fn get_pubsub_message(&self) -> ValkeyResult<PubSubMessage> {
        recv_pubsub_message(&self.pubsub_rx).await
    }

    /// Try to get the next Pub/Sub message without blocking. Returns `None` if
    /// no message is currently available.
    pub async fn try_get_pubsub_message(&self) -> ValkeyResult<Option<PubSubMessage>> {
        try_recv_pubsub_message(&self.pubsub_rx).await
    }

    /// Execute a raw command with an explicit route.
    pub async fn route_command(&self, mut cmd: Cmd, route: Route) -> ValkeyResult<ValkeyValue> {
        let routing = route.to_routing_info(Some(cmd.as_redis()));
        let mut client = self.inner.clone();
        let value = client
            .send_command(cmd.as_redis_mut(), Some(routing))
            .await
            .map_err(GlideError::from_redis_error)?;
        ValkeyValue::from_redis(value)
    }

    /// Get server information from several nodes, keeping the replies of the
    /// nodes that answered when other nodes fail (`INFO` with partial results).
    ///
    /// Sends `INFO` with `sections` (the default sections when empty) to
    /// `route`, or to all primaries when `route` is `None`, and returns each
    /// target node's reply or error, keyed by node address.
    pub async fn info_with_partial_results(
        &self,
        sections: &[crate::commands::options::InfoSection],
        route: Option<MultiNodeRoute>,
    ) -> ValkeyResult<std::collections::HashMap<String, ValkeyResult<String>>> {
        let route = match route.unwrap_or_default() {
            MultiNodeRoute::AllNodes => Route::AllNodes,
            MultiNodeRoute::AllPrimaries => Route::AllPrimaries,
        };
        let mut cmd = crate::cmd::cmd("INFO").with_arg(sections);
        cmd.as_redis_mut().set_allow_partial_results(true);
        let routing = route.to_routing_info(Some(cmd.as_redis()));
        let mut client = self.inner.clone();
        let value = client
            .send_command(cmd.as_redis_mut(), Some(routing))
            .await
            .map_err(GlideError::from_redis_error)?;
        let Value::Map(entries) = value else {
            return Err(GlideError::Request(format!(
                "unexpected INFO reply: {value:?}"
            )));
        };
        entries
            .into_iter()
            .map(|(address, reply)| {
                let address = String::from_owned_valkey_value(ValkeyValue::from_redis(address)?)?;
                let reply = match reply {
                    Value::ServerError(err) => Err(GlideError::from_redis_error(err.into())),
                    reply => {
                        ValkeyValue::from_redis(reply).and_then(String::from_owned_valkey_value)
                    }
                };
                Ok((address, reply))
            })
            .collect()
    }

    // TODO #7672: Return `ValkeyResult<Option<Vec<ValkeyValue>>>`
    // with `None` for a transaction aborted by `WATCH`.
    /// Execute a [`crate::Pipeline`] with GLIDE execution options,
    /// optionally routed. See [`crate::GlideClient::exec`].
    pub async fn exec(
        &self,
        pipeline: &crate::pipeline::Pipeline,
        raise_on_error: bool,
        // TODO #7673: Accept only single-node routes.
        route: Option<Route>,
        options: &PipelineOptions,
    ) -> ValkeyResult<Vec<ValkeyValue>> {
        let routing = route.map(|r| r.to_routing_info(None));
        run_pipeline(&self.inner, pipeline, routing, raise_on_error, options).await
    }

    /// Update the password used by this client to authenticate with the cluster,
    /// without changing the server-side password (`update_connection_password`).
    ///
    /// The new `password` is stored and used for all future (re)connections to
    /// every node. Pass `None` to clear a previously-set password. When
    /// `immediate_auth` is `true`, an `AUTH` is issued right away and the call
    /// errors if rejected; when `false`, it applies on the next reconnection.
    ///
    /// Mirrors Python's `update_connection_password`.
    pub async fn update_connection_password(
        &self,
        password: Option<String>,
        immediate_auth: bool,
    ) -> ValkeyResult<()> {
        let mut client = self.inner.clone();
        client
            .update_connection_password(password, immediate_auth)
            .await
            .map_err(GlideError::from_redis_error)?;
        Ok(())
    }

    /// Incrementally iterate the entire keyspace of a cluster (`SCAN` for
    /// cluster). Returns the next [`ClusterScanCursor`] and the batch of keys
    /// found. Iteration is complete when the returned cursor's
    /// [`ClusterScanCursor::is_finished`] is `true`.
    ///
    /// Unlike standalone `SCAN`, the cluster scan is coordinated by `glide-core`
    /// across all shards using an opaque cursor.
    ///
    /// Each iteration is bounded by the client's request timeout. After a timeout,
    /// retry with the same cursor to resume. If an iteration keeps timing out, use a
    /// smaller `count` or a longer request timeout.
    pub async fn cluster_scan(
        &self,
        cursor: &ClusterScanCursor,
        match_pattern: Option<&[u8]>,
        count: Option<u32>,
        object_type: Option<crate::commands::options::ObjectType>,
    ) -> ValkeyResult<(ClusterScanCursor, Vec<Bytes>)> {
        let mut builder = ClusterScanArgs::builder();
        if let Some(p) = match_pattern {
            builder = builder.with_match_pattern(p.to_vec());
        }
        if let Some(c) = count {
            builder = builder.with_count(c);
        }
        if let Some(t) = object_type {
            builder = builder.with_object_type(t.to_redis());
        }
        self.cluster_scan_with_args(cursor, builder.build()).await
    }

    /// Like [`cluster_scan`](Self::cluster_scan), but takes its options as a
    /// [`ClusterScanOptions`](crate::ClusterScanOptions), which also has
    /// [`allow_non_covered_slots`](crate::ClusterScanOptions::allow_non_covered_slots).
    ///
    /// Pass the same options to every call of one scan.
    ///
    /// ```rust,no_run
    /// # async fn demo(client: glide::GlideClusterClient) -> glide::ValkeyResult<()> {
    /// use glide::{ClusterScanCursor, ClusterScanOptions};
    ///
    /// let options = ClusterScanOptions::default()
    ///     .match_pattern("user:*")
    ///     .allow_non_covered_slots(true);
    /// let mut cursor = ClusterScanCursor::new();
    /// while !cursor.is_finished() {
    ///     let (next, keys) = client.cluster_scan_options(&cursor, &options).await?;
    ///     println!("{keys:?}");
    ///     cursor = next;
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn cluster_scan_options(
        &self,
        cursor: &ClusterScanCursor,
        options: &crate::commands::options::ClusterScanOptions,
    ) -> ValkeyResult<(ClusterScanCursor, Vec<Bytes>)> {
        self.cluster_scan_with_args(cursor, options.to_redis())
            .await
    }

    /// Run one cluster scan iteration with the given core arguments.
    async fn cluster_scan_with_args(
        &self,
        cursor: &ClusterScanCursor,
        args: ClusterScanArgs,
    ) -> ValkeyResult<(ClusterScanCursor, Vec<Bytes>)> {
        // TODO #7161: Update to use new glide_core::Client methods.
        let scan_state = if cursor.is_initial() {
            ScanStateRC::new()
        } else {
            get_cluster_scan_cursor(cursor.0.clone()).map_err(GlideError::from_redis_error)?
        };

        let mut client = self.inner.clone();
        let reply = client
            .cluster_scan(&scan_state, args)
            .await
            .map_err(GlideError::from_redis_error)?;

        // Reply shape: [cursor_id_or_"finished", [keys...]].
        let items = match ValkeyValue::from_redis(reply)? {
            ValkeyValue::Array(items) => items,
            other => {
                return Err(GlideError::Request(format!(
                    "unexpected cluster scan reply: {other:?}"
                )));
            }
        };
        let [cursor_val, keys_val] = <[ValkeyValue; 2]>::try_from(items).map_err(|items| {
            GlideError::Request(format!("unexpected cluster scan reply arity: {items:?}"))
        })?;
        let next = ClusterScanCursor(String::from_owned_valkey_value(cursor_val)?);
        let keys = match keys_val {
            ValkeyValue::Array(elems) => elems
                .into_iter()
                .map(Bytes::from_owned_valkey_value)
                .collect::<ValkeyResult<Vec<_>>>()?,
            ValkeyValue::Nil => Vec::new(),
            other => vec![Bytes::from_owned_valkey_value(other)?],
        };
        Ok((next, keys))
    }
}

#[async_trait]
impl CommandExecutor for GlideClusterClient {
    // TODO #7699: Create a span for each sampled command and attach it with `Cmd::set_span`.
    async fn execute_command(
        &self,
        mut cmd: Cmd,
        route: Option<Route>,
    ) -> ValkeyResult<ValkeyValue> {
        let routing = route.map(|r| r.to_routing_info(Some(cmd.as_redis())));
        let mut client = self.inner.clone();
        let value = client
            .send_command(cmd.as_redis_mut(), routing)
            .await
            .map_err(GlideError::from_redis_error)?;
        ValkeyValue::from_redis(value)
    }
}

// ---- Command dispatch -------------------------------------------------------

macro_rules! impl_async_command {
    ($ty:ty) => {
        #[::sealed::sealed]
        impl crate::commands::core::CommandDispatch for $ty {
            fn glide_dispatch_command<'a>(&'a self, mut cmd: Cmd) -> ValkeyFuture<'a, ValkeyValue> {
                let mut client = self.inner.clone();
                Box::pin(async move {
                    let value = client
                        .send_command(cmd.as_redis_mut(), None)
                        .await
                        .map_err(GlideError::from_redis_error)?;
                    ValkeyValue::from_redis(value)
                })
            }
        }
    };
}

impl_async_command!(GlideClient);
impl_async_command!(GlideClusterClient);

// ---- Graph dispatch ---------------------------------------------------------

macro_rules! impl_graph_dispatch {
    ($ty:ty) => {
        #[::sealed::sealed]
        impl crate::commands::graph::GraphDispatch for $ty {
            fn glide_graph_command<'a>(
                &'a self,
                request: crate::commands::graph::GraphRequest,
            ) -> ValkeyFuture<'a, crate::commands::graph::GraphResult> {
                let mut client = self.inner.clone();
                let query = request.into_query();
                Box::pin(async move {
                    let reply = client
                        .send_graph_command(&query, None)
                        .await
                        .map_err(GlideError::from_redis_error)?;
                    crate::commands::graph::GraphResult::from_core(reply)
                })
            }
        }
    };
}

impl_graph_dispatch!(GlideClient);
impl_graph_dispatch!(GlideClusterClient);

// ---- Script dispatch --------------------------------------------------------

macro_rules! impl_script_invoke {
    ($ty:ty) => {
        #[::sealed::sealed]
        impl crate::script::ScriptInvoke for $ty {
            fn glide_invoke_script<'a>(
                &'a self,
                hash: &'a str,
                keys: &'a [Vec<u8>],
                args: &'a [Vec<u8>],
            ) -> ValkeyFuture<'a, ValkeyValue> {
                let mut client = self.inner.clone();
                Box::pin(async move {
                    let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
                    let arg_refs: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
                    let value = client
                        .invoke_script(hash, &key_refs, &arg_refs, None)
                        .await
                        .map_err(GlideError::from_redis_error)?;
                    ValkeyValue::from_redis(value)
                })
            }
        }
    };
}

impl_script_invoke!(GlideClient);
impl_script_invoke!(GlideClusterClient);

// ---- Pipeline dispatch ------------------------------------------------------

macro_rules! impl_pipeline_dispatch {
    ($ty:ty) => {
        #[::sealed::sealed]
        impl pipeline::PipelineDispatch for $ty {
            fn glide_dispatch_pipeline<'a>(
                &self,
                pipeline: &'a crate::pipeline::Pipeline,
            ) -> ValkeyFuture<'a, ValkeyValue> {
                // Clone the core handle (Arc inside) before the async move so
                // the returned future does not borrow `self`.
                let core = self.inner.clone();
                Box::pin(async move {
                    let opts = &PipelineOptions::default();
                    dispatch_pipeline(&core, pipeline, None, true, opts).await
                })
            }
        }
    };
}

impl_pipeline_dispatch!(GlideClient);
impl_pipeline_dispatch!(GlideClusterClient);

// ---- Tests ------------------------------------------------------------------

#[cfg(test)]
mod push_tests {
    use super::*;

    fn bulk(s: &str) -> Value {
        Value::BulkString(Bytes::copy_from_slice(s.as_bytes()))
    }

    #[test]
    fn message_push_parses_channel_and_payload() {
        let push = PushInfo {
            kind: PushKind::Message,
            data: vec![bulk("chan"), bulk("hello")],
        };
        let msg = push_to_message(push).expect("message should parse");
        assert_eq!(msg.kind, PubSubMessageKind::Message);
        assert_eq!(msg.channel, Bytes::from_static(b"chan"));
        assert_eq!(msg.payload, Bytes::from_static(b"hello"));
        assert_eq!(msg.pattern, None);
    }

    #[test]
    fn pmessage_push_parses_pattern() {
        let push = PushInfo {
            kind: PushKind::PMessage,
            data: vec![bulk("ch.*"), bulk("chan"), bulk("hello")],
        };
        let msg = push_to_message(push).expect("pmessage should parse");
        assert_eq!(msg.kind, PubSubMessageKind::PMessage);
        assert_eq!(msg.pattern, Some(Bytes::from_static(b"ch.*")));
        assert_eq!(msg.channel, Bytes::from_static(b"chan"));
        assert_eq!(msg.payload, Bytes::from_static(b"hello"));
    }

    #[test]
    fn non_message_kind_is_skipped() {
        let push = PushInfo {
            kind: PushKind::Subscribe,
            data: vec![bulk("chan"), Value::Int(1)],
        };
        assert!(push_to_message(push).is_none());
    }

    #[test]
    fn non_string_payload_is_skipped_not_fabricated() {
        // A non-string payload element must not be stringified into the payload;
        // the malformed push is skipped (and logged).
        let push = PushInfo {
            kind: PushKind::Message,
            data: vec![bulk("chan"), Value::Int(5)],
        };
        assert!(push_to_message(push).is_none());
    }

    #[test]
    fn short_message_push_is_skipped() {
        let push = PushInfo {
            kind: PushKind::Message,
            data: vec![bulk("chan")],
        };
        assert!(push_to_message(push).is_none());
    }
}

#[cfg(test)]
mod cluster_scan_cursor_tests {
    use super::*;
    use glide_core::cluster_scan_container::{get_cluster_scan_cursor, insert_cluster_scan_cursor};

    #[test]
    fn is_initial() {
        // Maps from cursor to the expected value.
        let cases = [
            (ClusterScanCursor::new(), true),
            (ClusterScanCursor::default(), true),
            (ClusterScanCursor("id".to_owned()), false),
            (ClusterScanCursor(FINISHED_SCAN_CURSOR.to_owned()), false),
        ];

        for (cursor, expected) in &cases {
            assert_eq!(cursor.is_initial(), *expected);
        }
    }

    #[test]
    fn is_finished() {
        // Maps from cursor to the expected value.
        let cases = [
            (ClusterScanCursor::new(), false),
            (ClusterScanCursor::default(), false),
            (ClusterScanCursor("id".to_owned()), false),
            (ClusterScanCursor(FINISHED_SCAN_CURSOR.to_owned()), true),
        ];

        for (cursor, expected) in &cases {
            assert_eq!(cursor.is_finished(), *expected);
        }
    }

    #[test]
    fn drop_releases_container_entry() {
        // Initial cursor: owns no container entry, so its drop is a no-op.
        let cursor = ClusterScanCursor::new();
        let id = cursor.id().to_owned();
        assert!(get_cluster_scan_cursor(id.clone()).is_err());

        drop(cursor);
        assert!(get_cluster_scan_cursor(id).is_err());

        // Intermediate cursor: owns a container entry that drop must remove.
        let id = insert_cluster_scan_cursor(ScanStateRC::new());
        assert!(get_cluster_scan_cursor(id.clone()).is_ok());

        drop(ClusterScanCursor(id.clone()));
        assert!(get_cluster_scan_cursor(id).is_err());

        // Finished cursor: owns no container entry, so its drop is a no-op.
        let cursor = ClusterScanCursor(FINISHED_SCAN_CURSOR.to_owned());
        let id = cursor.id().to_owned();
        assert!(get_cluster_scan_cursor(id.clone()).is_err());

        drop(cursor);
        assert!(get_cluster_scan_cursor(id).is_err());
    }
}
