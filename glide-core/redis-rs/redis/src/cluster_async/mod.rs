//! This module provides async functionality for Redis Cluster.
//!
//! By default, [`ClusterConnection`] makes use of [`MultiplexedConnection`] and maintains a pool
//! of connections to each node in the cluster. While it  generally behaves similarly to
//! the sync cluster module, certain commands do not route identically, due most notably to
//! a current lack of support for routing commands to multiple nodes.
//!
//! Also note that pubsub functionality is not currently provided by this module.
//!
//! # Example
//! ```rust,no_run
//! use redis::cluster::ClusterClient;
//! use redis::AsyncCommands;
//!
//! async fn fetch_an_integer() -> String {
//!     let nodes = vec!["redis://127.0.0.1/"];
//!     let client = ClusterClient::new(nodes).unwrap();
//!     let mut connection = client.get_async_connection(None, None, None, None).await.unwrap();
//!     let _: () = connection.set("test", "test_data").await.unwrap();
//!     let rv: String = connection.get("test").await.unwrap();
//!     return rv;
//! }
//! ```

mod connections_container;
mod connections_logic;
mod pipeline_routing;
/// Exposed only for testing.
pub mod testing {
    pub use super::connections_container::ConnectionDetails;
    pub use super::connections_logic::*;
    pub use crate::cluster::ReadyToDialAddress;
}
use crate::{
    client::GlideConnectionOptions,
    cluster,
    cluster::ReadyToDialAddress,
    cluster_routing::{is_cursor_cmd, Routable, RoutingInfo, ShardUpdateResult},
    cluster_slotmap::SlotMap,
    cluster_topology::{
        calculate_topology, SlotRefreshState, TopologyHash,
        DEFAULT_NUMBER_OF_REFRESH_SLOTS_RETRIES, DEFAULT_REFRESH_SLOTS_RETRY_BASE_DURATION_MILLIS,
        DEFAULT_REFRESH_SLOTS_RETRY_BASE_FACTOR,
    },
    cmd,
    commands::cluster_scan::{cluster_scan, ClusterScanArgs, ScanStateRC},
    types::ServerError,
    FromRedisValue, InfoDict, PipelineRetryStrategy,
};
use connections_container::{RefreshTaskNotifier, RefreshTaskState, RefreshTaskStatus};
use dashmap::DashMap;
use pipeline_routing::{
    collect_and_send_pending_requests, map_pipeline_to_nodes, process_and_retry_pipeline_responses,
    route_for_pipeline, PipelineResponses, ResponsePoliciesMap,
};

use glide_logger::log_info_rate_limited;
use glide_logger::log_warn_rate_limited;
use glide_logger::{log_debug_lazy, log_error_lazy, log_info_lazy, log_trace_lazy, log_warn_lazy};
use rand::seq::IteratorRandom;

use std::{
    collections::{HashMap, HashSet},
    fmt, io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{self, AtomicBool, AtomicIsize, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    task::{self, Poll},
    time::SystemTime,
};
use strum_macros::Display;
#[cfg(feature = "tokio-comp")]
use tokio::task::JoinHandle;

#[cfg(feature = "tokio-comp")]
use crate::aio::DisconnectNotifier;
use glide_telemetry::{GlideOpenTelemetry, GlideSpan, Telemetry};

use crate::{
    aio::{get_socket_addrs, ConnectionLike, MultiplexedConnection, Runtime},
    cluster::{parse_cluster_address, slot_cmd, ClusterAddress},
    cluster_async::connections_logic::{
        get_host_and_port_from_addr, get_or_create_conn, get_or_create_conn_deferring_management,
        refresh_management_connection_until, AsyncClusterNode, ConnectionFuture,
        RefreshConnectionType,
    },
    cluster_client::{ClusterParams, RetryParams},
    cluster_routing::{
        self, MultipleNodeRoutingInfo, Redirect, ResponsePolicy, Route, SingleNodeRoutingInfo,
    },
    push_manager::PushInfo,
    types::ProtocolVersion,
    Cmd, ConnectionInfo, ErrorKind, IntoConnectionInfo, RedisError, RedisFuture, RedisResult,
    Value,
};
use futures::{
    future::Shared,
    stream::{FuturesUnordered, StreamExt},
};
use std::time::Duration;

#[cfg(feature = "tokio-comp")]
use async_trait::async_trait;
#[cfg(feature = "tokio-comp")]
use tokio_retry2::strategy::{jitter_range, ExponentialFactorBackoff};
#[cfg(feature = "tokio-comp")]
use tokio_retry2::{Retry, RetryError};

#[cfg(feature = "tokio-comp")]
use tokio::{sync::Notify, time::timeout};

use dispose::{Disposable, Dispose};
use futures::{future::BoxFuture, prelude::*, ready};
use parking_lot::RwLock as ParkingLotRwLock;
use pin_project_lite::pin_project;
use tokio::sync::{
    futures::OwnedNotified,
    mpsc,
    oneshot::{self, Receiver},
};
// tracing macros replaced by glide-logger lazy macros

use self::{
    connections_container::{ConnectionAndAddress, ConnectionType, ConnectionsMap},
    connections_logic::connect_and_check_prepared,
};
use crate::types::RetryMethod;

/// Parses a `"host:port"` address string into its components.
/// Returns `None` if the address has no `:` separator or the port is not a valid integer.
fn parse_node_address(address: &str) -> Option<(&str, i64)> {
    let (host, port_str) = address.rsplit_once(':')?;
    let port = port_str.parse::<i64>().ok()?;
    Some((host, port))
}

// No receivers means we reached no node for this fan-out. Either a
// concurrent remove_node drained the connection map after the outer
// is_empty check, or the slot map lists primaries or routes that the
// connection map does not have, which can persist outside any race.
// Both are connectivity failures, so classify as retryable to trigger
// RefreshSlots and a retry (#6759).
fn no_fan_out_connections_error() -> RedisError {
    RedisError::from((
        ErrorKind::ConnectionNotFoundForRoute,
        "Connection not found for route",
        "No connections available for multi-node fan-out".to_string(),
    ))
}

/// `now + timeout`, or about 30 years from now when that overflows, as it does for the
/// `Duration::MAX` that an unset `connection_timeout` becomes. `tokio::time::timeout` has the same
/// fallback.
fn refresh_deadline(now: tokio::time::Instant, timeout: Duration) -> tokio::time::Instant {
    now.checked_add(timeout)
        .unwrap_or_else(|| now + Duration::from_secs(86400 * 365 * 30))
}

/// Rejects a route to a slot outside `0..SLOT_SIZE` before anything is sent: no node
/// owns such a slot, so the request would otherwise go to an arbitrary node or retry
/// until it times out or runs out of retries.
fn reject_out_of_range_slot(route: &SingleNodeRoutingInfo) -> RedisResult<()> {
    match route {
        SingleNodeRoutingInfo::SpecificNode(route)
            if route.slot() >= crate::cluster_topology::SLOT_SIZE =>
        {
            Err(RedisError::from((
                ErrorKind::ClientError,
                "Invalid route",
                format!(
                    "Invalid slot ID: {}. Slot ID must be between 0 and 16383",
                    route.slot()
                ),
            )))
        }
        _ => Ok(()),
    }
}

/// Whether a node's `error` means the client could not reach it: an I/O error
/// other than a timeout, a dropped connection, or no connection to it.
fn is_node_unreachable(error: &RedisError) -> bool {
    (error.is_io_error() && !error.is_timeout())
        || error.is_connection_dropped()
        || error.kind() == ErrorKind::ConnectionNotFoundForRoute
}

/// Sets the routed node's address on the command span for OTel reporting.
/// Called after cluster routing resolves the actual target node.
fn set_routed_node_on_span(span: &GlideSpan, address: &str) {
    if let Some((host, port)) = parse_node_address(address) {
        span.set_attribute("server.address", host.to_string());
        span.set_attribute_i64("server.port", port);
    }
}

/// Checks if a MOVED redirect is circular (points to the same address we're already connected to).
///
/// A circular MOVED can happen when:
/// 1. Client connects through a DNS endpoint (e.g., cluster.example.com)
/// 2. MOVED response points back to the same DNS endpoint
/// 3. The connection may be closed, causing retry to fail on read
///
/// In this case, we need to reconnect before retrying to ensure we get
/// a fresh connection. Without this, the retry write may succeed (to buffer)
/// but the read will fail with FatalReceiveError, which doesn't trigger retry.
///
/// The redirect target must already be resolved. The `resolve_current_address`
/// parameter converts the current connection address to the same form without
/// resolving the redirect target again.
///
/// Returns `true` if the redirect is circular and a reconnect should be triggered.
pub(crate) fn is_circular_moved_redirect<F>(
    redirect_node: Option<(&str, u16)>,
    current_address: &str,
    resolve_current_address: F,
) -> bool
where
    F: Fn(&str) -> String,
{
    if let Some((redirect_addr, _slot)) = redirect_node {
        let resolved_current = resolve_current_address(current_address);

        if redirect_addr == resolved_current {
            log_debug_lazy!(
                "cluster",
                format!(
                    "Detected circular MOVED redirect: {} -> {} (resolved: {} == {}). \
                     Reconnecting before retry to avoid potential connection issues.",
                    current_address, redirect_addr, resolved_current, redirect_addr
                )
            );
            return true;
        }
    }
    false
}

/// Default maximum number of requests to buffer during a cluster reconnect window.
pub const DEFAULT_RECOVERY_REQUESTS_QUEUE_SIZE: u32 = 1000;

/// A topology refresh holds, or is waiting for, the slot map's lock, so a
/// lookup that must not wait could not look. Distinct from "slot not mapped".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotMapLocked;

/// This represents an async Cluster connection. It stores the
/// underlying connections maintained for each node in the cluster, as well
/// as common parameters for connecting to nodes and executing commands.
#[derive(Clone)]
pub struct ClusterConnection<C = MultiplexedConnection> {
    sender: mpsc::Sender<Message<C>>,
    /// Direct access to the cluster's slot map for address resolution.
    /// Used by isolated execution to determine which node
    /// to open a scoped connection to.
    inner_core: Arc<InnerCore<C>>,
}

impl<C> ClusterConnection<C>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + Unpin + 'static,
{
    pub(crate) async fn new(
        initial_nodes: &[ConnectionInfo],
        cluster_params: ClusterParams,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
        pubsub_synchronizer: Option<Arc<dyn crate::pubsub_synchronizer::PubSubSynchronizer>>,
        iam_token_provider: Option<Arc<dyn crate::client::IAMTokenProvider>>,
        cert_params_provider: Option<Arc<dyn crate::client::CertParamsProvider>>,
    ) -> RedisResult<ClusterConnection<C>> {
        ClusterConnInner::new(
            initial_nodes,
            cluster_params,
            push_sender,
            pubsub_synchronizer,
            iam_token_provider,
            cert_params_provider,
        )
        .await
        .map(|inner| {
            let inner_core = inner.inner.clone();
            let (tx, mut rx) = mpsc::channel::<Message<_>>(100);
            let stream = async move {
                let _ = stream::poll_fn(move |cx| rx.poll_recv(cx))
                    .map(Ok)
                    .forward(inner)
                    .await;
            };
            #[cfg(feature = "tokio-comp")]
            tokio::spawn(stream);
            ClusterConnection {
                sender: tx,
                inner_core,
            }
        })
    }

    /// Special handling for `SCAN` command, using `cluster_scan_with_pattern`.
    /// It is a special case of [`cluster_scan`], with an additional match pattern.
    /// Perform a `SCAN` command on a cluster, using scan state object in order to handle changes in topology
    /// and make sure that all keys that were in the cluster from start to end of the scan are scanned.
    /// In order to make sure all keys in the cluster scanned, topology refresh occurs more frequently and may affect performance.
    ///
    /// # Arguments
    ///
    /// * `scan_state_rc` - A reference to the scan state. For initiating a new scan, send [`ScanStateRC::new()`].
    ///   For each subsequent iteration, use the returned [`ScanStateRC`].
    /// * `cluster_scan_args` - A [`ClusterScanArgs`] struct containing the arguments for the cluster scan command:
    ///   match pattern, count, object type, and the `allow_non_covered_slots` flag.
    ///
    /// # Returns
    ///
    /// A [`ScanStateRC`] for the updated state of the scan and the vector of keys that were found in the scan.
    /// structure of returned value:
    /// `Ok((ScanStateRC, Vec<Value>))`
    ///
    /// When the scan is finished [`ScanStateRC`] will be None, and can be checked by calling `scan_state_wrapper.is_finished()`.
    ///
    /// # Example
    /// ```rust,no_run
    /// use redis::cluster::ClusterClient;
    /// use redis::{ScanStateRC, from_redis_value, Value, ObjectType, ClusterScanArgs};
    ///
    /// async fn scan_all_cluster() -> Vec<String> {
    ///     let nodes = vec!["redis://127.0.0.1/"];
    ///     let client = ClusterClient::new(nodes).unwrap();
    ///     let mut connection = client.get_async_connection(None, None, None, None).await.unwrap();
    ///     let mut scan_state_rc = ScanStateRC::new();
    ///     let mut keys: Vec<String> = vec![];
    ///     let cluster_scan_args = ClusterScanArgs::builder().with_count(1000).with_object_type(ObjectType::String).build();
    ///     loop {
    ///         let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) =
    ///         connection.cluster_scan(scan_state_rc, cluster_scan_args.clone()).await.unwrap();
    ///         scan_state_rc = next_cursor;
    ///         let mut scan_keys = scan_keys
    ///             .into_iter()
    ///             .map(|v| from_redis_value(&v).unwrap())
    ///             .collect::<Vec<String>>(); // Change the type of `keys` to `Vec<String>`
    ///         keys.append(&mut scan_keys);
    ///         if scan_state_rc.is_finished() {
    ///             break;
    ///             }
    ///         }
    ///     keys
    ///     }
    /// ```
    pub async fn cluster_scan(
        &mut self,
        scan_state_rc: ScanStateRC,
        mut cluster_scan_args: ClusterScanArgs,
    ) -> RedisResult<(ScanStateRC, Vec<Value>)> {
        cluster_scan_args.set_scan_state_cursor(scan_state_rc);
        self.route_cluster_scan(cluster_scan_args).await
    }

    /// Route cluster scan to be handled by internal cluster_scan command
    async fn route_cluster_scan(
        &mut self,
        cluster_scan_args: ClusterScanArgs,
    ) -> RedisResult<(ScanStateRC, Vec<Value>)> {
        let (sender, receiver) = oneshot::channel();
        self.sender
            .send(Message {
                cmd: CmdArg::ClusterScan { cluster_scan_args },
                sender,
                first_attempt_error: None,
            })
            .await
            .map_err(|e| {
                RedisError::from(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("Cluster: Error occurred while trying to send SCAN command to internal send task. {e:?}"),
                ))
            })?;
        receiver
            .await
            .unwrap_or_else(|e| {
                Err(RedisError::from(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("Cluster: Failed to receive SCAN command response from internal send task. {e:?}"),
                )))
            })
            .map(|response| match response {
                Response::ClusterScanResult(new_scan_state_ref, key) => (new_scan_state_ref, key),
                Response::Single(_) | Response::Multiple(_) => unreachable!(),
            })
    }

    /// Send a command to the given `routing`.
    pub async fn route_command(
        &mut self,
        cmd: &Cmd,
        routing: cluster_routing::RoutingInfo,
    ) -> RedisResult<Value> {
        self.route_command_with_event_loop_copy(cmd, routing, &OnceLock::new())
            .await
    }

    /// Same as [`Self::route_command`]. If the event loop routes `cmd` (the fast path doesn't
    /// apply, or its attempt fails), the copy of it that the event loop routes is stored in
    /// `event_loop_cmd` before the event loop gets it, so the caller can read that copy's watchdog
    /// fields while the request runs. A copy that carries a failed fast-path attempt reads as
    /// sent until the event loop keeps it for a retry. A lock that already holds a copy keeps it,
    /// and the event loop still routes `cmd`.
    pub async fn route_command_with_event_loop_copy(
        &mut self,
        cmd: &Cmd,
        routing: cluster_routing::RoutingInfo,
        event_loop_cmd: &OnceLock<Arc<Cmd>>,
    ) -> RedisResult<Value> {
        if let cluster_routing::RoutingInfo::SingleNode(route) = &routing {
            reject_out_of_range_slot(route)?;
        }
        log_trace_lazy!("cluster", "route_command");
        // The fast path sends the caller's command as it is: only the event loop needs an `Arc`
        // of it.
        let first_attempt_error = match self.route_on_fast_path(cmd, &routing).await {
            Ok(value) => return Ok(value),
            Err(first_attempt_error) => first_attempt_error,
        };
        let copy = Arc::new(cmd.clone());
        if first_attempt_error.is_some() {
            // The copy starts Queued but carries the fast path's attempt, so mark it Sent, as
            // `try_cmd_request` marks an attempt it sends. The caller's command goes back to
            // Queued, as for any request the event loop routes on a copy.
            copy.watchdog_phase
                .store(crate::cmd::PHASE_SENT, Ordering::Release);
            cmd.watchdog_phase
                .store(crate::cmd::PHASE_QUEUED, Ordering::Release);
        }
        let _ = event_loop_cmd.set(copy.clone());
        self.route_on_event_loop(copy, routing, None, first_attempt_error)
            .await
    }

    /// Same as [`Self::route_command`], and a partial-results fan-out (see
    /// [`Cmd::set_allow_partial_results`]) stops waiting at `fan_out_deadline`:
    /// nodes that have not answered by then are reported as timed out, and with
    /// `None` it waits for every node. Takes the command as an `Arc`, so a caller
    /// that already holds one does not clone it; that shared command's watchdog
    /// fields then record its phase and retries.
    pub async fn route_command_with_fan_out_deadline(
        &mut self,
        cmd: Arc<Cmd>,
        routing: cluster_routing::RoutingInfo,
        fan_out_deadline: Option<std::time::Instant>,
    ) -> RedisResult<Value> {
        if let cluster_routing::RoutingInfo::SingleNode(route) = &routing {
            reject_out_of_range_slot(route)?;
        }
        log_trace_lazy!("cluster", "route_command");
        let first_attempt_error = match self.route_on_fast_path(&cmd, &routing).await {
            Ok(value) => return Ok(value),
            Err(first_attempt_error) => first_attempt_error,
        };
        self.route_on_event_loop(cmd, routing, fan_out_deadline, first_attempt_error)
            .await
    }

    /// Sends `cmd` from the caller's task if the fast path below applies. Returns the reply, or
    /// else the error to hand to the event loop as the request's first attempt: `None` if the
    /// fast path did not apply. From `route_command_with_fan_out_deadline` the event loop gets
    /// the caller's `Arc`, so the watchdog phase it marks is the caller's too.
    async fn route_on_fast_path(
        &mut self,
        cmd: &Cmd,
        routing: &cluster_routing::RoutingInfo,
    ) -> Result<Value, Option<(OperationTarget, RedisError)>> {
        // Fast path: a single-node command whose node is in the connection map is sent from the
        // caller's task, exactly as the event loop's `try_cmd_request` would send it (see
        // `InnerCore::fast_path_connection` for when it applies). This skips two task hops per
        // request (caller -> event loop -> node connection, and back) and the event loop's boxed
        // request future, `FuturesUnordered` node and reply oneshot, and, from `route_command`,
        // the per-request `Arc<Cmd>` clone. An error from this attempt is handed to the event
        // loop as the request's first attempt (`Message::first_attempt_error`): it joins the event
        // loop's in-flight requests as an attempt the event loop had dispatched would, so retry
        // counting, MOVED/ASK redirects, slot refresh and reconnects handle it the same way, after
        // any recovery in progress. Everything else, and every request while server-assisted
        // client-side caching is on, takes the event loop as before.
        let mut first_attempt_error = None;
        let fast_path = if self.sender.is_closed() {
            None
        } else {
            self.inner_core.fast_path_connection(routing)
        };
        if let Some((address, conn)) = fast_path {
            let conn = match conn.peek() {
                // The usual case: the connection's shared future has been polled before.
                Some(conn) => Some(conn.clone()),
                // Not polled yet: every connection in the map until its first use. The map holds
                // established connections wrapped in a ready future (see
                // `ConnectionDetails::into_future`), so this await completes at once. The gate is
                // read again after it, which only narrows the same advisory race as the first
                // read; if recovery began, the event loop routes the request (its lookup is
                // primary-only, so a second lookup changes no round-robin state).
                None => {
                    let conn = conn.await;
                    (!self.inner_core.is_in_recovery()).then_some(conn)
                }
            };
            if let Some(mut conn) = conn {
                if let Some(span) = cmd.span() {
                    set_routed_node_on_span(&span, &address);
                }
                // Mark command as sent for watchdog diagnostics, as `try_cmd_request` does. That
                // marks the command the event loop routes: its copy from
                // `route_command_with_event_loop_copy`, or the caller's own `Arc` from
                // `route_command_with_fan_out_deadline`. This marks the command sent from the
                // caller's task, so a timeout after this point is reported as Sent.
                // "Sent" means handed to the connection: `req_packed_command` may still wait for
                // room in the connection's pipeline channel. glide-core's standalone
                // `send_request` marks it at the same point (before even getting the connection).
                cmd.watchdog_phase
                    .store(crate::cmd::PHASE_SENT, Ordering::Release);
                match conn.req_packed_command(cmd).await {
                    Ok(value) => return Ok(value),
                    Err(err) => first_attempt_error = Some((address.into(), err)),
                }
            }
        }
        Err(first_attempt_error)
    }

    /// Hands the request to the event loop and waits for its reply.
    async fn route_on_event_loop(
        &mut self,
        cmd: Arc<Cmd>,
        routing: cluster_routing::RoutingInfo,
        fan_out_deadline: Option<std::time::Instant>,
        first_attempt_error: Option<(OperationTarget, RedisError)>,
    ) -> RedisResult<Value> {
        let (sender, receiver) = oneshot::channel();
        self.sender
            .send(Message {
                cmd: CmdArg::Cmd {
                    cmd,
                    routing: routing.into(),
                    fan_out_deadline,
                },
                sender,
                first_attempt_error,
            })
            .await
            .map_err(|e| {
                RedisError::from(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("Cluster: Error occurred while trying to send command to internal sender. {e:?}"),
                ))
            })?;
        receiver
            .await
            .unwrap_or_else(|e| {
                Err(RedisError::from(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!(
                        "Cluster: Failed to receive command response from internal sender. {e:?}"
                    ),
                )))
            })
            .map(|response| match response {
                Response::Single(value) => value,
                Response::ClusterScanResult(..) | Response::Multiple(_) => unreachable!(),
            })
    }

    /// Send commands in `pipeline` to the given `route`. If `route` is [None], it will be computed from `pipeline`.
    /// - `pipeline_retry_strategy`: Configures retry behavior for pipeline commands.
    ///   - `retry_server_error`: If `true`, retries commands on server errors (may cause reordering).
    ///   - `retry_connection_error`: If `true`, retries on connection errors (may lead to duplicate executions).
    ///     TODO: add wiki link.
    pub async fn route_pipeline<'a>(
        &'a mut self,
        pipeline: &'a crate::Pipeline,
        offset: usize,
        count: usize,
        route: Option<SingleNodeRoutingInfo>,
        pipeline_retry_strategy: Option<PipelineRetryStrategy>,
    ) -> RedisResult<Vec<Value>> {
        if let Some(route) = &route {
            reject_out_of_range_slot(route)?;
        } else if pipeline.has_command_routes() {
            // Without a pipeline-level route, each command added with its own route goes there.
            for index in 0..pipeline.len() {
                if let Some(route) = pipeline.command_route(index) {
                    reject_out_of_range_slot(route)?;
                }
            }
        }
        let (sender, receiver) = oneshot::channel();
        self.sender
            .send(Message {
                cmd: CmdArg::Pipeline {
                    pipeline: Arc::new(pipeline.clone()),
                    offset,
                    count,
                    route: route.map(|r| Some(r).into()),
                    sub_pipeline: false,
                    pipeline_retry_strategy: pipeline_retry_strategy.unwrap_or_default(),
                },
                sender,
                first_attempt_error: None,
            })
            .await
            .map_err(|err| {
                RedisError::from(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()))
            })?;

        receiver
            .await
            .unwrap_or_else(|err| {
                Err(RedisError::from(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    err.to_string(),
                )))
            })
            .map(|response| match response {
                Response::Multiple(values) => values,
                Response::ClusterScanResult(..) | Response::Single(_) => unreachable!(),
            })
    }
    /// Update the password used to authenticate with all cluster servers
    pub async fn update_connection_password(
        &mut self,
        password: Option<String>,
    ) -> RedisResult<Value> {
        self.route_operation_request(Operation::UpdateConnectionPassword(password))
            .await
    }

    /// Update the database ID used for all cluster connections
    pub async fn update_connection_database(&mut self, database_id: i64) -> RedisResult<Value> {
        self.route_operation_request(Operation::UpdateConnectionDatabase(database_id))
            .await
    }

    /// Update the name used for all cluster connections
    pub async fn update_connection_client_name(
        &mut self,
        client_name: Option<String>,
    ) -> RedisResult<Value> {
        self.route_operation_request(Operation::UpdateConnectionClientName(client_name))
            .await
    }

    /// Update the username used to authenticate with all cluster servers
    ///
    /// This method updates the username for all cluster connections and stores it for future reconnections.
    /// Typically called after a successful AUTH command with a username parameter.
    ///
    /// # Arguments
    ///
    /// * `username` - The username to use for authentication (None to clear)
    ///
    pub async fn update_connection_username(
        &mut self,
        username: Option<String>,
    ) -> RedisResult<Value> {
        self.route_operation_request(Operation::UpdateConnectionUsername(username))
            .await
    }

    /// Update the protocol version used for all cluster connections
    ///
    /// This method updates the protocol version for all cluster connections and stores it for future reconnections.
    /// Typically called after a successful HELLO command that changes the protocol version.
    ///
    /// # Arguments
    ///
    /// * `protocol` - The protocol version to use (RESP2 or RESP3)
    ///
    pub async fn update_connection_protocol(
        &mut self,
        protocol: ProtocolVersion,
    ) -> RedisResult<Value> {
        self.route_operation_request(Operation::UpdateConnectionProtocol(protocol))
            .await
    }

    /// Get the username used to authenticate with all cluster servers
    pub async fn get_username(&mut self) -> RedisResult<Value> {
        self.route_operation_request(Operation::GetUsername).await
    }

    /// Get the primary node address for a given hash slot.
    /// Used by isolated execution to open scoped connections to the correct node.
    /// Returns None if the slot is not mapped to any known node.
    ///
    /// Waits for the slot map's lock, so it can block behind a topology refresh.
    pub fn address_for_slot(&self, slot: u16) -> Option<String> {
        use crate::cluster_routing::{Route, SlotAddr};
        let route = Route::new(slot, SlotAddr::Master);
        self.inner_core.conn_lock.read().address_for_route(&route)
    }

    /// [`ClusterConnection::address_for_slot`] for a caller that must not wait:
    /// `Err(SlotMapLocked)` when a topology refresh holds, or is waiting for, the
    /// slot map's lock; `Ok(None)` when the slot is not mapped.
    pub fn try_address_for_slot(&self, slot: u16) -> Result<Option<String>, SlotMapLocked> {
        self.inner_core.try_address_for_slot(slot)
    }

    /// Closes every node's connections now, without waiting for replies in flight, so the
    /// server drops a command blocked on any of them. A request already sent fails with
    /// [`ErrorKind::FatalReceiveError`]; later ones fail with [`ErrorKind::ClientClosed`].
    /// No reconnect or slot refresh installs a connection.
    /// The client must not be used afterwards. Never waits for the slot map's lock: while it
    /// is contended, the kill finishes on another thread.
    pub fn kill(&self) {
        if let Some(mut connections) = self.inner_core.conn_lock.try_write() {
            connections.kill();
            return;
        }
        let core = self.inner_core.clone();
        let kill = move || core.conn_lock.write().kill();
        // Bindings may call this from a thread with no runtime.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn_blocking(kill));
        } else {
            if let Err(err) = std::thread::Builder::new().spawn(kill) {
                // The caller cannot act on it: the connections stay open until the client drops.
                log_warn_rate_limited!(
                    "cluster",
                    10,
                    format!(
                        "Could not start the thread that closes the cluster connections: {err}"
                    )
                );
            }
        }
    }

    /// Routes an operation request to the appropriate handler.
    async fn route_operation_request(
        &mut self,
        operation_request: Operation,
    ) -> RedisResult<Value> {
        let (sender, receiver) = oneshot::channel();
        self.sender
            .send(Message {
                cmd: CmdArg::OperationRequest(operation_request),
                sender,
                first_attempt_error: None,
            })
            .await
            .map_err(|_| RedisError::from(io::Error::from(io::ErrorKind::BrokenPipe)))?;

        receiver
            .await
            .unwrap_or_else(|err| {
                Err(RedisError::from(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    err.to_string(),
                )))
            })
            .map(|response| match response {
                Response::Single(values) => values,
                Response::ClusterScanResult(..) | Response::Multiple(_) => unreachable!(),
            })
    }
}

#[cfg(feature = "tokio-comp")]
#[derive(Clone)]
struct TokioDisconnectNotifier {
    disconnect_notifier: Arc<Notify>,
}

#[cfg(feature = "tokio-comp")]
#[async_trait]
impl DisconnectNotifier for TokioDisconnectNotifier {
    fn notify_disconnect(&mut self) {
        self.disconnect_notifier.notify_one();
    }

    async fn wait_for_disconnect_with_timeout(&self, max_wait: &Duration) {
        let _ = timeout(*max_wait, async {
            self.disconnect_notifier.notified().await;
        })
        .await;
    }

    fn clone_box(&self) -> Box<dyn DisconnectNotifier> {
        Box::new(self.clone())
    }
}

#[cfg(feature = "tokio-comp")]
impl TokioDisconnectNotifier {
    fn new() -> TokioDisconnectNotifier {
        TokioDisconnectNotifier {
            disconnect_notifier: Arc::new(Notify::new()),
        }
    }
}

type ConnectionMap<C> = connections_container::ConnectionsMap<ConnectionFuture<C>>;
type ConnectionsContainer<C> =
    self::connections_container::ConnectionsContainer<ConnectionFuture<C>>;

/// What `conn_lock` guards: the connections, and whether the client is closed. The flag is
/// behind the lock so a refresh task can't start a reconnect after `dispose` cleared the refresh
/// state. It isn't in the container because `refresh_slots` replaces the container.
pub(crate) struct Connections<C> {
    /// Set by `dispose`.
    closed: bool,
    /// The slot refresh a partial-results fan-out started; `dispose` aborts it.
    background_refresh: Option<JoinHandle<RedisResult<()>>>,
    /// Background tasks that add a missing management connection to a user-only node, keyed by
    /// address, with at most one per address; `dispose` aborts them. Not in the container because
    /// `refresh_slots` replaces the container.
    management_completion_tasks: HashMap<String, JoinHandle<()>>,
    /// Per address, the backoff after failed management-connection dials by those tasks, so a
    /// node that keeps refusing the management connection isn't dialed on every connection check.
    /// Cleared on success, and dropped once the node has a management connection or leaves.
    management_dial_backoff: HashMap<String, ManagementDialBackoff>,
    container: ConnectionsContainer<C>,
}

/// The first wait after a failed management-connection dial; it doubles with each further failure.
const MANAGEMENT_DIAL_BACKOFF_BASE: Duration = Duration::from_secs(1);
/// The longest wait between management-connection dials to one address.
const MANAGEMENT_DIAL_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Consecutive failed management-connection dials to one address, and when the next may start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManagementDialBackoff {
    failures: u32,
    retry_at: tokio::time::Instant,
}

impl ManagementDialBackoff {
    /// The wait after the `failures`-th consecutive failure: the base, doubled per earlier failure,
    /// capped at the maximum.
    fn delay(failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        MANAGEMENT_DIAL_BACKOFF_BASE
            .saturating_mul(1u32 << doublings)
            .min(MANAGEMENT_DIAL_BACKOFF_MAX)
    }
}

impl<C> Connections<C> {
    fn new(container: ConnectionsContainer<C>) -> Self {
        Connections {
            closed: false,
            background_refresh: None,
            management_completion_tasks: HashMap::new(),
            management_dial_backoff: HashMap::new(),
            container,
        }
    }

    /// Whether a background task is already adding the management connection of `address`.
    fn management_completion_in_progress(&self, address: &str) -> bool {
        self.management_completion_tasks.contains_key(address)
    }

    /// Drops the handles of finished management-completion tasks.
    fn prune_finished_management_tasks(&mut self) {
        self.management_completion_tasks
            .retain(|_, handle| !handle.is_finished());
    }

    /// Records the background task adding `address`'s management connection.
    fn register_management_completion_task(&mut self, address: String, handle: JoinHandle<()>) {
        self.management_completion_tasks.insert(address, handle);
    }

    /// Whether a management-connection dial to `address` may start at `now`, that is, it isn't
    /// backing off after a failed one.
    fn management_dial_allowed(&self, address: &str, now: tokio::time::Instant) -> bool {
        self.management_dial_backoff
            .get(address)
            .map_or(true, |backoff| now >= backoff.retry_at)
    }

    /// Records how a management-connection dial to `address` ended at `now`: success clears the
    /// backoff, failure extends it. Returns the wait before the next dial after a failure.
    fn record_management_dial(
        &mut self,
        address: &str,
        succeeded: bool,
        now: tokio::time::Instant,
    ) -> Option<Duration> {
        if succeeded {
            self.management_dial_backoff.remove(address);
            return None;
        }
        let failures = self
            .management_dial_backoff
            .get(address)
            .map_or(1, |backoff| backoff.failures.saturating_add(1));
        let delay = ManagementDialBackoff::delay(failures);
        self.management_dial_backoff.insert(
            address.to_owned(),
            ManagementDialBackoff {
                failures,
                retry_at: now + delay,
            },
        );
        Some(delay)
    }

    /// Keeps the backoff only of addresses for which `keep` holds: nodes that are still in the
    /// topology and still have no management connection.
    fn retain_management_dial_backoff(&mut self, keep: impl Fn(&str) -> bool) {
        self.management_dial_backoff
            .retain(|address, _| keep(address));
    }
}

impl<C: Connect + Clone + Send + 'static> Connections<C> {
    fn kill(&mut self) {
        self.closed = true;
        if let Some(refresh) = self.background_refresh.take() {
            refresh.abort();
        }
        // A health-check refresh holds its node outside the map; aborting the task
        // drops it, but a request in flight keeps the socket open.
        for task in self.refresh_conn_state.refresh_address_in_progress.values() {
            if let Some(kill) = &task.held_conn_kill {
                kill();
            }
        }
        self.refresh_conn_state.clear_refresh_state();
        for node in self.connection_map().iter() {
            kill_node(&node);
        }
    }
}

fn kill_node<C: Connect + Clone + Send + 'static>(
    node: &connections_container::ClusterNode<ConnectionFuture<C>>,
) {
    for details in std::iter::once(&node.user_connection).chain(node.management_connection.as_ref())
    {
        // Not `peek()`: it is `None` for an entry never polled, whose socket is open.
        if let Some(connection) = details.conn.clone().now_or_never() {
            connection.kill();
        }
    }
}

impl<C> std::ops::Deref for Connections<C> {
    type Target = ConnectionsContainer<C>;

    fn deref(&self) -> &Self::Target {
        &self.container
    }
}

impl<C> std::ops::DerefMut for Connections<C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.container
    }
}

pub(crate) struct InnerCore<C> {
    pub(crate) conn_lock: ParkingLotRwLock<Connections<C>>,
    /// Mirror of the event loop's `ConnectionState`, for the caller-task fast path in
    /// [`ClusterConnection::route_on_fast_path`]: set when the event loop enters
    /// `ConnectionState::Recover` (`ClusterConnInner::enter_recovery`, the only way in), or just
    /// before (`InnerCore::close_fast_path`): by a request that answers its caller with the error
    /// that makes the event loop enter it, and by `ClusterConnInner::poll_complete` as soon as a
    /// request's result calls for one; cleared in `ClusterConnInner::poll_flush` once recovery
    /// has ended and the requests drained from the recovery queue have been polled. While set,
    /// every request goes through the event loop, so the recovery queue (buffering or fail-fast)
    /// applies to it as before. A gate, not a lock: see `InnerCore::is_in_recovery`.
    in_recovery: AtomicBool,
    /// `ClusterParams::server_assisted_cache`, fixed for the client's life, so the fast path
    /// reads it without taking `cluster_params`' lock. While it is set, every request goes
    /// through the event loop (see `InnerCore::fast_path_connection`).
    server_assisted_cache: bool,
    cluster_params: ParkingLotRwLock<ClusterParams>,
    pending_requests_tx: mpsc::UnboundedSender<PendingRequest<C>>,
    pending_requests_rx: std::sync::Mutex<mpsc::UnboundedReceiver<PendingRequest<C>>>,
    slot_refresh_state: SlotRefreshState,
    initial_nodes: Vec<ConnectionInfo>,
    glide_connection_options: GlideConnectionOptions,
    /// Lock to ensure mutual exclusion between topology refresh operations and connection validation.
    ///
    /// This prevents validation from removing connections that were just created
    /// during topology discovery but haven't been assigned slots yet.
    pub(crate) topology_refresh_lock: tokio::sync::Mutex<()>,
}

pub(crate) type Core<C> = Arc<InnerCore<C>>;

impl<C> InnerCore<C>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + 'static,
{
    pub(crate) fn get_cluster_param<T, F>(&self, f: F) -> T
    where
        F: FnOnce(&ClusterParams) -> T,
        T: Clone,
    {
        f(&self.cluster_params.read()).clone()
    }

    fn set_cluster_param<F>(&self, f: F)
    where
        F: FnOnce(&mut ClusterParams),
    {
        f(&mut self.cluster_params.write());
    }

    /// Resolves a raw `"host:port"` address from a redirect into the address used
    /// by the connection map.
    pub(crate) fn resolve_address(&self, address: &str) -> String {
        self.reverse_lookup_address(address).unwrap_or_else(|| {
            self.get_cluster_param(|params| {
                cluster::resolve_address(address, params.address_resolver.as_deref())
            })
        })
    }

    /// Non-blocking slot lookup; see [`ClusterConnection::try_address_for_slot`].
    fn try_address_for_slot(&self, slot: u16) -> Result<Option<String>, SlotMapLocked> {
        use crate::cluster_routing::{Route, SlotAddr};
        let route = Route::new(slot, SlotAddr::Master);
        // parking_lot's try_read also fails while a writer is queued, which is
        // exactly when read() would block.
        let conn_lock = self.conn_lock.try_read().ok_or(SlotMapLocked)?;
        Ok(conn_lock.address_for_route(&route))
    }

    fn reverse_lookup_address(&self, address: &str) -> Option<String> {
        // Valkey redirects can contain raw IPs. Prefer the exact node address
        // already known from topology, including its port.
        let (host, port) = parse_cluster_address(address)?;
        let ip = host.parse::<IpAddr>().ok()?;
        let conn_lock = self.conn_lock.read();
        conn_lock
            .slot_map
            .node_address_for_ip_and_port(ip, port)
            .map(|node_address| (*node_address).clone())
    }

    /// Parses the redirect node of a MOVED/ASK error and resolves its address.
    fn resolve_redirect_node(&self, redirect_node: Option<(&str, u16)>) -> Option<RedirectNode> {
        RedirectNode::from_option_tuple(redirect_node).map(|mut redirect| {
            redirect.address = self.resolve_address(&redirect.address);
            redirect
        })
    }

    /// Whether a resolved MOVED redirect points back to `address`, the node that sent it.
    fn is_circular_moved(&self, redirect: Option<&RedirectNode>, address: &str) -> bool {
        self.is_circular_moved_redirect_prepared(
            redirect.map(|redirect| (redirect.address.as_str(), redirect.slot)),
            ReadyToDialAddress::new(address.to_owned()),
        )
    }

    pub(crate) fn is_circular_moved_redirect_prepared(
        &self,
        resolved_redirect_node: Option<(&str, u16)>,
        current_address: ReadyToDialAddress,
    ) -> bool {
        let normalized_redirect = resolved_redirect_node.map(|(address, slot)| {
            (
                self.reverse_lookup_address(address)
                    .unwrap_or_else(|| address.to_owned()),
                slot,
            )
        });
        let resolved_redirect_node = normalized_redirect
            .as_ref()
            .map(|(address, slot)| (address.as_str(), *slot));
        is_circular_moved_redirect(
            resolved_redirect_node,
            current_address.as_str(),
            |address| {
                self.reverse_lookup_address(address)
                    .unwrap_or_else(|| address.to_owned())
            },
        )
    }

    // return epoch of node
    pub(crate) async fn address_epoch(&self, node_address: &str) -> Result<u64, RedisError> {
        let command = cmd("CLUSTER").arg("INFO").to_owned();
        let node_conn = self
            .conn_lock
            .read()
            .connection_for_address(node_address)
            .ok_or(RedisError::from((
                ErrorKind::ResponseError,
                "Failed to parse cluster info",
            )))?;

        let cluster_info = node_conn.1.await.req_packed_command(&command).await;
        match cluster_info {
            Ok(value) => {
                let info_dict: Result<InfoDict, RedisError> =
                    FromRedisValue::from_redis_value(&value);
                if let Ok(info_dict) = info_dict {
                    let epoch = info_dict.get("cluster_my_epoch");
                    if let Some(epoch) = epoch {
                        Ok(epoch)
                    } else {
                        Err(RedisError::from((
                            ErrorKind::ResponseError,
                            "Failed to get epoch from cluster info",
                        )))
                    }
                } else {
                    Err(RedisError::from((
                        ErrorKind::ResponseError,
                        "Failed to parse cluster info",
                    )))
                }
            }
            Err(redis_error) => Err(redis_error),
        }
    }

    /// return slots of node
    pub(crate) async fn slots_of_address(&self, node_address: Arc<String>) -> Vec<u16> {
        self.conn_lock
            .read()
            .slot_map
            .get_slots_of_node(node_address)
    }

    /// The connection the caller-task fast path in [`ClusterConnection::route_on_fast_path`] sends
    /// `routing` on, or `None` to send it through the event loop.
    ///
    /// Only a [`SingleNodeRoutingInfo::SpecificNode`] route qualifies, and only when:
    /// - server-assisted client-side caching (`CLIENT TRACKING ... BCAST`) is off
    ///   (`server_assisted_cache`). The key's replica sends its own, later invalidation of the
    ///   client's write, which cancels or evicts a fill that started before it; the fast path
    ///   sends a read sooner after a write, so a key the client has just written would rarely be
    ///   cached. With it on, the event loop sends every request, as before the fast path;
    /// - the event loop is not in recovery (`in_recovery`);
    /// - no writer (a slot refresh, a connection refresh, a MOVED slot update) holds the slot
    ///   map's lock or waits for it;
    /// - its lookup is primary-only (`route_uses_node_rotation`): read-from-replica round
    ///   robin advances its index with one optimistic compare-exchange, exact only on the single
    ///   event-loop task, so concurrent callers would skew the rotation;
    /// - its node is in the connection map. This is the lookup the event loop's `get_connection`
    ///   makes first for the same route. Everything `get_connection` does beyond it (waiting for
    ///   a node's in-progress refresh, falling back to a random node, redirects) stays on the
    ///   event loop.
    fn fast_path_connection(
        &self,
        routing: &cluster_routing::RoutingInfo,
    ) -> Option<(String, ConnectionFuture<C>)> {
        let cluster_routing::RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route)) =
            routing
        else {
            return None;
        };
        if self.server_assisted_cache || self.is_in_recovery() {
            return None;
        }
        // Never wait for the slot map's lock on the caller's task: while a writer (a slot
        // refresh, a connection refresh, a MOVED slot update) holds it, or is waiting for it,
        // `read()` would block the caller's worker thread. The event loop's `get_connection`
        // waits for it instead, as for every request before the fast path. parking_lot's
        // `try_read` fails only then, so an uncontended lookup is unchanged.
        let conn_lock = self.conn_lock.try_read()?;
        if conn_lock.route_uses_node_rotation(route) {
            return None;
        }
        conn_lock.connection_for_route(route)
    }

    /// See [`InnerCore::in_recovery`]. Advisory: it orders no other memory, and a request that
    /// read `false` just before recovery began is sent during it.
    fn is_in_recovery(&self) -> bool {
        self.in_recovery.load(Ordering::Relaxed)
    }

    /// Close the caller-task fast path ahead of a recovery. Called by
    /// `ClusterConnInner::enter_recovery` and, before the event loop enters a recovery, by a
    /// request that answers its caller with the error that triggers it and by
    /// `ClusterConnInner::poll_complete` when a result calls for it. The caller's next command
    /// then goes through the event loop, as before the fast path, so that recovery's queue
    /// (buffering or fail-fast) applies to it.
    fn close_fast_path(&self) {
        self.in_recovery.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct ClusterConnInner<C> {
    pub(crate) inner: Core<C>,
    state: ConnectionState,
    #[allow(clippy::complexity)]
    // `FuturesUnordered` pins and heap-allocates each future in its own internal
    // node, so storing `Request` directly (instead of `Pin<Box<Request>>`) removes a
    // redundant per-request `Box` allocation on the hot path. `Request` is `!Unpin`
    // (pin-projected) but that is fine — `FuturesUnordered` pins it internally.
    in_flight_requests: stream::FuturesUnordered<Request<C>>,
    refresh_error: Option<RedisError>,
    // Handler of the periodic check task.
    periodic_checks_handler: Option<JoinHandle<()>>,
    // Handler of fast connection validation task
    connections_validation_handler: Option<JoinHandle<()>>,
    /// Requests buffered during a reconnect/recovery window.
    /// Drained to `in_flight_requests` once recovery completes.
    /// Bounded by `recovery_requests_queue_size` cluster param (default 1000).
    recovery_queue: std::collections::VecDeque<PendingRequest<C>>,
}

impl<C> Dispose for ClusterConnInner<C> {
    fn dispose(mut self) {
        // The connections leave total_connections when the ConnectionsContainer holding them
        // drops, so they are not counted out here.
        if let Some(handle) = self.periodic_checks_handler {
            #[cfg(feature = "tokio-comp")]
            handle.abort()
        }

        if let Some(handle) = self.connections_validation_handler {
            #[cfg(feature = "tokio-comp")]
            handle.abort()
        }

        // Recovery and per-node reconnect tasks each hold the core, and with it the
        // connection to every node. A task reconnecting a node that stays down retries
        // forever, so stop them here or the client's connections outlive the client.
        if let ConnectionState::Recover(recover) = &self.state {
            recover.abort();
        }
        // A blocking write on purpose: skipping the clear would leak the connections.
        let mut conn_lock = self.inner.conn_lock.write();
        // A task that is mid-poll on another thread may still ask for a reconnect;
        // `closed` makes that a no-op.
        conn_lock.closed = true;
        if let Some(refresh) = conn_lock.background_refresh.take() {
            refresh.abort();
        }
        // Each holds the core and may be dialing a node, so stop them with the client.
        for (_, handle) in conn_lock.management_completion_tasks.drain() {
            handle.abort();
        }
        conn_lock.management_dial_backoff.clear();
        conn_lock.refresh_conn_state.clear_refresh_state();
        drop(conn_lock);

        // Fail any requests buffered in the recovery queue
        fail_queued_senders(
            &mut self.recovery_queue,
            ErrorKind::ClientError,
            "Connection dropped",
        );

        // Reduce the number of clients
        Telemetry::decr_total_clients(1);
    }
}

#[derive(Clone)]
pub(crate) enum InternalRoutingInfo<C> {
    SingleNode(InternalSingleNodeRouting<C>),
    MultiNode((MultipleNodeRoutingInfo, Option<ResponsePolicy>)),
}

#[derive(PartialEq, Clone, Debug)]
/// Represents different policies for refreshing the cluster slots.
pub(crate) enum RefreshPolicy {
    /// `Throttable` indicates that the refresh operation can be throttled,
    /// meaning it can be delayed or rate-limited if necessary.
    Throttable,
    /// `NotThrottable` indicates that the refresh operation should not be throttled,
    /// meaning it should be executed immediately without any delay or rate-limiting.
    NotThrottable,
}

/// Indicates what triggered a slot refresh operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotRefreshTrigger {
    /// Initial cluster connection setup - reuse existing connections to avoid double DNS lookup
    InitialConnection,
    /// Runtime refresh - periodic checks, topology changes, error recovery
    RuntimeRefresh,
}

impl<C> From<cluster_routing::RoutingInfo> for InternalRoutingInfo<C> {
    fn from(value: cluster_routing::RoutingInfo) -> Self {
        match value {
            cluster_routing::RoutingInfo::SingleNode(route) => {
                InternalRoutingInfo::SingleNode(route.into())
            }
            cluster_routing::RoutingInfo::MultiNode(routes) => {
                InternalRoutingInfo::MultiNode(routes)
            }
        }
    }
}

impl<C> From<InternalSingleNodeRouting<C>> for InternalRoutingInfo<C> {
    fn from(value: InternalSingleNodeRouting<C>) -> Self {
        InternalRoutingInfo::SingleNode(value)
    }
}

#[derive(Clone, Default)]
pub(crate) enum InternalSingleNodeRouting<C> {
    #[default]
    Random,
    SpecificNode(Route),
    ByAddress(String),
    Connection {
        address: String,
        conn: ConnectionFuture<C>,
    },
    Redirect {
        redirect: Redirect,
        previous_routing: Box<InternalSingleNodeRouting<C>>,
    },
}

impl<C> InternalSingleNodeRouting<C> {
    /// Whether a request on this route must be sent right after `ASKING`.
    ///
    /// The node honours `ASKING` only for the next command it reads from the connection,
    /// and other requests share the connection, so the caller packs `ASKING` and the
    /// request in one write. [`ClusterConnInner::get_connection`] does not send it.
    pub(crate) fn requires_asking(&self) -> bool {
        matches!(
            self,
            InternalSingleNodeRouting::Redirect {
                redirect: Redirect::Ask(_, true),
                ..
            }
        )
    }
}

impl<C> From<SingleNodeRoutingInfo> for InternalSingleNodeRouting<C> {
    fn from(value: SingleNodeRoutingInfo) -> Self {
        match value {
            SingleNodeRoutingInfo::Random => InternalSingleNodeRouting::Random,
            SingleNodeRoutingInfo::SpecificNode(route) => {
                InternalSingleNodeRouting::SpecificNode(route)
            }
            SingleNodeRoutingInfo::RandomPrimary => {
                InternalSingleNodeRouting::SpecificNode(Route::new_random_primary())
            }
            SingleNodeRoutingInfo::ByAddress { host, port } => {
                InternalSingleNodeRouting::ByAddress(format!("{host}:{port}"))
            }
        }
    }
}

impl<C> From<Option<SingleNodeRoutingInfo>> for InternalSingleNodeRouting<C> {
    fn from(value: Option<SingleNodeRoutingInfo>) -> Self {
        match value {
            Some(single) => single.into(),
            None => InternalSingleNodeRouting::Random,
        }
    }
}

#[derive(Clone)]
enum CmdArg<C> {
    Cmd {
        cmd: Arc<Cmd>,
        routing: InternalRoutingInfo<C>,
        /// See [`ClusterConnection::route_command_with_fan_out_deadline`].
        fan_out_deadline: Option<std::time::Instant>,
    },
    Pipeline {
        pipeline: Arc<crate::Pipeline>,
        offset: usize,
        count: usize,
        route: Option<InternalSingleNodeRouting<C>>,
        sub_pipeline: bool,
        /// Configures retry behavior for pipeline commands.
        ///   - `retry_server_error`: If `true`, retries commands on server errors (may cause reordering).
        ///   - `retry_connection_error`: If `true`, retries on connection errors (may lead to duplicate executions).
        pipeline_retry_strategy: PipelineRetryStrategy,
    },
    ClusterScan {
        // struct containing the arguments for the cluster scan command - scan state cursor, match pattern, count and object type.
        cluster_scan_args: ClusterScanArgs,
    },
    // Operational requests which are connected to the internal state of the connection and not send as a command to the server.
    OperationRequest(Operation),
}

impl<C> CmdArg<C> {
    /// Whether resending this request after an error that doesn't say if the
    /// server got it could do harm: an RDMA transfer may still be using the
    /// client's memory, and a graph write may already have been applied. A
    /// pipeline or transaction is resend-unsafe if any of its commands is.
    fn resend_unsafe(&self) -> bool {
        use crate::cluster_routing::is_resend_unsafe;
        match self {
            CmdArg::Cmd { cmd, .. } => is_resend_unsafe(cmd.as_ref()),
            CmdArg::Pipeline { pipeline, .. } => pipeline
                .cmd_iter()
                .any(|cmd| is_resend_unsafe(cmd.as_ref())),
            CmdArg::ClusterScan { .. } | CmdArg::OperationRequest(_) => false,
        }
    }

    /// Mark the command as queued for watchdog diagnostics while it waits for
    /// its retry to send it.
    fn mark_waiting_to_retry(&self) {
        if let CmdArg::Cmd { cmd, .. } = self {
            cmd.watchdog_phase.store(
                crate::cmd::PHASE_QUEUED,
                std::sync::atomic::Ordering::Release,
            );
        }
    }
}

#[cfg(test)]
mod resend_unsafe_tests {
    use super::*;

    fn single(cmd: Cmd) -> CmdArg<()> {
        CmdArg::Cmd {
            cmd: Arc::new(cmd),
            routing: InternalRoutingInfo::SingleNode(InternalSingleNodeRouting::Random),
            fan_out_deadline: None,
        }
    }

    fn pipeline(pipeline: crate::Pipeline) -> CmdArg<()> {
        let count = pipeline.len();
        CmdArg::Pipeline {
            pipeline: Arc::new(pipeline),
            offset: 0,
            count,
            route: None,
            sub_pipeline: false,
            pipeline_retry_strategy: PipelineRetryStrategy::default(),
        }
    }

    #[test]
    fn a_graph_write_is_resend_unsafe_alone_or_in_a_pipeline() {
        let graph_write = || crate::cmd("GRAPH.QUERY").arg("g").arg("CREATE ()").clone();
        assert!(single(graph_write()).resend_unsafe());

        // A transaction or batch that holds a graph write could apply it twice.
        for atomic in [true, false] {
            let mut pipe = crate::pipe();
            if atomic {
                pipe.atomic();
            }
            pipe.get("k").add_command(graph_write());
            assert!(pipeline(pipe).resend_unsafe(), "atomic: {atomic}");
        }
    }

    #[test]
    fn an_rdma_transfer_in_a_pipeline_is_resend_unsafe() {
        let mut pipe = crate::pipe();
        pipe.get("k")
            .add_command(crate::cmd("BLOB.RDMA_SET").arg("k").clone());
        assert!(pipeline(pipe).resend_unsafe());
    }

    #[test]
    fn reads_are_resend_safe_alone_or_in_a_pipeline() {
        let graph_read = || {
            crate::cmd("GRAPH.RO_QUERY")
                .arg("g")
                .arg("RETURN 1")
                .clone()
        };
        assert!(!single(graph_read()).resend_unsafe());

        let mut pipe = crate::pipe();
        pipe.atomic().get("k").add_command(graph_read());
        assert!(!pipeline(pipe).resend_unsafe());
    }
}

// Operation requests which are connected to the internal state of the connection and not send as a command to the server.
#[derive(Clone)]
enum Operation {
    UpdateConnectionPassword(Option<String>),
    UpdateConnectionDatabase(i64),
    UpdateConnectionClientName(Option<String>),
    UpdateConnectionUsername(Option<String>),
    UpdateConnectionProtocol(ProtocolVersion),
    GetUsername,
}

fn boxed_sleep(duration: Duration) -> BoxFuture<'static, ()> {
    Box::pin(tokio::time::sleep(duration))
}

#[derive(Debug, Display)]
pub(crate) enum Response {
    Single(Value),
    ClusterScanResult(ScanStateRC, Vec<Value>),
    Multiple(Vec<Value>),
}

#[derive(Debug)]
pub(crate) enum OperationTarget {
    Node {
        address: String,
    },
    FanOut,
    NotFound,
    /// A cluster scan or a multi-slot command, which already retried its own steps or parts, or a
    /// non-atomic batch whose responses cannot be matched to its commands: `Request::poll` does
    /// not retry it, and only reconnects when every connection is lost.
    FatalError,
}
type OperationResult = Result<Response, (OperationTarget, RedisError)>;

impl From<String> for OperationTarget {
    fn from(address: String) -> Self {
        OperationTarget::Node { address }
    }
}

/// Represents a node to which a `MOVED` or `ASK` error redirects.
#[derive(Clone, Debug)]
pub(crate) struct RedirectNode {
    /// The address of the redirect node.
    pub address: String,
    /// The slot of the redirect node.
    pub slot: u16,
}

impl RedirectNode {
    /// Constructs a `RedirectNode` from an optional tuple containing an address and a slot number.
    pub(crate) fn from_option_tuple(option: Option<(&str, u16)>) -> Option<Self> {
        option.map(|(address, slot)| RedirectNode {
            address: address.to_string(),
            slot,
        })
    }
}

struct Message<C: Sized> {
    cmd: CmdArg<C>,
    sender: oneshot::Sender<RedisResult<Response>>,
    /// The error of an attempt the caller already made on its own task (the single-node fast
    /// path in [`ClusterConnection::route_on_fast_path`]). `start_send` puts the request into
    /// `in_flight_requests` with this as its first attempt's result, where an attempt the event
    /// loop had dispatched would be, so retries, redirects, slot refresh and reconnects run
    /// exactly as if the event loop had made that attempt. The recovery queue (meant for new
    /// requests) does not buffer, cap or fail this attempt; a retry that the event loop sends
    /// back through `pending_requests_tx` (reconnects) meets the recovery queue like any retry.
    /// Like any
    /// in-flight request, it can also be the one `send_refresh_error` answers with a failed
    /// slot refresh's error.
    first_attempt_error: Option<(OperationTarget, RedisError)>,
}

enum RecoverFuture {
    RefreshingSlots(JoinHandle<RedisResult<()>>),
    ReconnectToInitialNodes(JoinHandle<()>),
    Reconnect(JoinHandle<()>),
}

impl RecoverFuture {
    /// Stops the recovery task. Dropping a `JoinHandle` only detaches its task, which keeps
    /// running and keeps the core alive.
    fn abort(&self) {
        match self {
            RecoverFuture::RefreshingSlots(handle) => handle.abort(),
            RecoverFuture::ReconnectToInitialNodes(handle) | RecoverFuture::Reconnect(handle) => {
                handle.abort()
            }
        }
    }
}

enum ConnectionState {
    PollComplete,
    Recover(RecoverFuture),
}

impl fmt::Debug for ConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                ConnectionState::PollComplete => "PollComplete",
                ConnectionState::Recover(_) => "Recover",
            }
        )
    }
}

#[derive(Clone)]
struct RequestInfo<C> {
    cmd: CmdArg<C>,
}

impl<C> RequestInfo<C> {
    fn set_redirect(&mut self, redirect: Option<Redirect>) {
        if let Some(redirect) = redirect {
            match &mut self.cmd {
                CmdArg::Cmd { routing, .. } => match routing {
                    InternalRoutingInfo::SingleNode(route) => {
                        let redirect = InternalSingleNodeRouting::Redirect {
                            redirect,
                            previous_routing: Box::new(std::mem::take(route)),
                        }
                        .into();
                        *routing = redirect;
                    }
                    InternalRoutingInfo::MultiNode(_) => {
                        panic!("Cannot redirect multinode requests")
                    }
                },
                CmdArg::Pipeline { route, .. } => {
                    let redirect = InternalSingleNodeRouting::Redirect {
                        redirect,
                        previous_routing: Box::new(
                            route.take().unwrap_or(InternalSingleNodeRouting::Random),
                        ),
                    };
                    *route = Some(redirect);
                }
                // cluster_scan is sent as a normal command internally so we will not reach that point.
                CmdArg::ClusterScan { .. } => {
                    unreachable!()
                }
                // Operation requests are not routed.
                CmdArg::OperationRequest(_) => {
                    unreachable!()
                }
            }
        }
    }

    fn reset_routing(&mut self) {
        let fix_route = |route: &mut InternalSingleNodeRouting<C>| {
            match route {
                InternalSingleNodeRouting::Redirect {
                    previous_routing, ..
                } => {
                    let previous_routing = std::mem::take(previous_routing.as_mut());
                    *route = previous_routing;
                }
                // If a specific connection is specified, then reconnecting without resetting the routing
                // will mean that the request is still routed to the old connection.
                InternalSingleNodeRouting::Connection { address, .. } => {
                    *route = InternalSingleNodeRouting::ByAddress(address.to_string());
                }
                _ => {}
            }
        };
        match &mut self.cmd {
            CmdArg::Cmd { routing, .. } => {
                if let InternalRoutingInfo::SingleNode(route) = routing {
                    fix_route(route);
                }
            }
            CmdArg::Pipeline { route, .. } => {
                if route.is_some() {
                    let route = route.as_mut().unwrap();
                    fix_route(route);
                }
            }
            // cluster_scan is sent as a normal command internally so we will not reach that point.
            CmdArg::ClusterScan { .. } => {
                unreachable!()
            }
            // Operation requests are not routed.
            CmdArg::OperationRequest { .. } => {
                unreachable!()
            }
        }
    }
}

pin_project! {
    #[project = RequestStateProj]
    enum RequestState<F> {
        None,
        Future {
            #[pin]
            future: F,
        },
        Sleep {
            #[pin]
            sleep: BoxFuture<'static, ()>,
        },
        UpdateMoved {
            #[pin]
            future: BoxFuture<'static, RedisResult<()>>,
        },
    }
}

/// Arc-based inflight slot guard. Reserves one inflight slot on creation
/// (decrements counter), releases it when the **last** clone is dropped
/// (increments counter). Stored on `Cmd` so it flows naturally through
/// the pipeline: Cmd → Message → PendingRequest → in_flight_requests.
///
/// For fan-out commands, `Arc<Cmd>` is cloned per shard — each clone
/// shares the same tracker. The slot is released only when all
/// sub-commands finish.
struct InflightSlotGuard(Arc<AtomicIsize>);

impl Drop for InflightSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Cloneable handle to an inflight slot. Clone = Arc refcount bump.
/// Last drop triggers `InflightSlotGuard::Drop` which releases the slot.
#[derive(Clone)]
pub struct InflightRequestTracker {
    /// Held solely for its `Drop` impl which releases the inflight slot.
    _guard: Arc<InflightSlotGuard>,
}

impl InflightRequestTracker {
    /// Try to reserve one inflight slot atomically. Returns `None` if
    /// no slots are available (counter <= 0).
    pub fn try_new(counter: Arc<AtomicIsize>) -> Option<Self> {
        InflightSlot::try_new(counter).map(Self::from_slot)
    }

    /// Make a reserved [`InflightSlot`] shareable across `Cmd` clones (one
    /// allocation: the shared guard).
    pub fn from_slot(slot: InflightSlot) -> Self {
        Self {
            _guard: Arc::new(slot.0),
        }
    }
}

/// A reserved inflight slot with a single owner, released when dropped.
///
/// The same reservation as [`InflightRequestTracker`] without the shared `Arc`
/// guard, so reserving and releasing allocate nothing (only the counter `Arc` is
/// bumped). For a request whose slot is owned by one future and never travels
/// with a `Cmd` clone; convert with [`InflightRequestTracker::from_slot`] when it
/// must be shared.
pub struct InflightSlot(InflightSlotGuard);

impl InflightSlot {
    /// Try to reserve one inflight slot atomically. Returns `None` if
    /// no slots are available (counter <= 0).
    pub fn try_new(counter: Arc<AtomicIsize>) -> Option<Self> {
        loop {
            let current = counter.load(Ordering::SeqCst);
            if current <= 0 {
                return None;
            }
            if counter
                .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some(Self(InflightSlotGuard(counter)));
            }
        }
    }
}

#[cfg(test)]
mod inflight_tracker_tests {
    use super::*;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn tracker_reserves_and_releases_slot() {
        let counter = Arc::new(AtomicIsize::new(5));
        let tracker = InflightRequestTracker::try_new(counter.clone()).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 4); // reserved
        drop(tracker);
        assert_eq!(counter.load(Ordering::Relaxed), 5); // released
    }

    #[test]
    fn try_new_returns_none_when_no_slots() {
        let counter = Arc::new(AtomicIsize::new(0));
        assert!(InflightRequestTracker::try_new(counter).is_none());
    }

    #[test]
    fn unshared_slot_reserves_releases_and_converts() {
        let counter = Arc::new(AtomicIsize::new(2));
        let slot = InflightSlot::try_new(counter.clone()).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        drop(slot);
        assert_eq!(counter.load(Ordering::Relaxed), 2);

        // Converted to a shared tracker: released once, by the last clone.
        let tracker =
            InflightRequestTracker::from_slot(InflightSlot::try_new(counter.clone()).unwrap());
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        let clone = tracker.clone();
        drop(tracker);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        drop(clone);
        assert_eq!(counter.load(Ordering::Relaxed), 2);

        let _a = InflightSlot::try_new(counter.clone()).unwrap();
        let _b = InflightSlot::try_new(counter.clone()).unwrap();
        assert!(InflightSlot::try_new(counter.clone()).is_none());
    }

    #[test]
    fn cloned_tracker_releases_only_when_last_clone_drops() {
        let counter = Arc::new(AtomicIsize::new(5));
        let tracker = InflightRequestTracker::try_new(counter.clone()).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 4);

        let clone1 = tracker.clone();
        let clone2 = tracker.clone();

        drop(clone1);
        assert_eq!(counter.load(Ordering::Relaxed), 4); // still held

        drop(tracker);
        assert_eq!(counter.load(Ordering::Relaxed), 4); // still held

        drop(clone2);
        assert_eq!(counter.load(Ordering::Relaxed), 5); // last clone → released
    }
}

#[cfg(test)]
mod iam_token_refresh_tests {
    use super::*;

    /// Mock IAM token provider that returns a configurable token and tracks call count.
    struct MockTokenProvider {
        token: std::sync::Mutex<String>,
        call_count: AtomicUsize,
    }

    impl MockTokenProvider {
        fn new(token: &str) -> Arc<Self> {
            Arc::new(Self {
                token: std::sync::Mutex::new(token.to_string()),
                call_count: AtomicUsize::new(0),
            })
        }

        fn set_token(&self, token: &str) {
            *self.token.lock().unwrap() = token.to_string();
        }

        fn calls(&self) -> usize {
            self.call_count.load(Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl crate::client::IAMTokenProvider for MockTokenProvider {
        async fn get_valid_token(&self) -> Option<String> {
            self.call_count.fetch_add(1, Ordering::Relaxed);
            let token = self.token.lock().unwrap().clone();
            if token.is_empty() {
                None
            } else {
                Some(token)
            }
        }
    }

    /// Helper to build a minimal GlideConnectionOptions with an IAM provider.
    fn options_with_provider(
        provider: Option<Arc<dyn crate::client::IAMTokenProvider>>,
    ) -> GlideConnectionOptions {
        GlideConnectionOptions {
            #[cfg(feature = "rdma")]
            rdma_fabric: None,
            push_sender: None,
            disconnect_notifier: None,
            discover_az: false,
            connection_timeout: None,
            connection_retry_strategy: None,
            tcp_nodelay: false,
            pubsub_synchronizer: None,
            iam_token_provider: provider,
            cert_params_provider: None,
        }
    }

    /// Helper to build a minimal InnerCore with the given password and IAM provider.
    fn build_inner(
        initial_password: Option<String>,
        provider: Option<Arc<dyn crate::client::IAMTokenProvider>>,
    ) -> Arc<InnerCore<crate::aio::MultiplexedConnection>> {
        use crate::cluster_client::ClusterParams;
        use connections_container::ConnectionsContainer;

        let params = ClusterParams::default_for_test(initial_password);

        let (pending_requests_tx, pending_requests_rx) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::default())),
            cluster_params: ParkingLotRwLock::new(params),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: Vec::new(),
            glide_connection_options: options_with_provider(provider),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn read_password(inner: &Arc<InnerCore<crate::aio::MultiplexedConnection>>) -> Option<String> {
        inner.cluster_params.read().password.clone()
    }

    #[tokio::test]
    async fn refresh_updates_password_when_provider_returns_token() {
        let provider = MockTokenProvider::new("fresh-token-123");
        let inner = build_inner(Some("old-token".into()), Some(provider.clone()));

        ClusterConnInner::refresh_iam_token_in_cluster_params(&inner).await;

        assert_eq!(read_password(&inner), Some("fresh-token-123".into()));
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test]
    async fn refresh_does_not_change_password_when_provider_returns_none() {
        let provider = MockTokenProvider::new(""); // returns None
        let inner = build_inner(Some("old-token".into()), Some(provider.clone()));

        ClusterConnInner::refresh_iam_token_in_cluster_params(&inner).await;

        assert_eq!(read_password(&inner), Some("old-token".into()));
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test]
    async fn refresh_is_noop_when_no_provider_configured() {
        let inner = build_inner(Some("static-password".into()), None);

        ClusterConnInner::refresh_iam_token_in_cluster_params(&inner).await;

        assert_eq!(read_password(&inner), Some("static-password".into()));
    }

    #[tokio::test]
    async fn refresh_sets_password_when_initially_none() {
        let provider = MockTokenProvider::new("first-token");
        let inner = build_inner(None, Some(provider.clone()));

        ClusterConnInner::refresh_iam_token_in_cluster_params(&inner).await;

        assert_eq!(read_password(&inner), Some("first-token".into()));
    }

    #[tokio::test]
    async fn refresh_picks_up_new_token_on_second_call() {
        let provider = MockTokenProvider::new("token-v1");
        let inner = build_inner(None, Some(provider.clone()));

        ClusterConnInner::refresh_iam_token_in_cluster_params(&inner).await;
        assert_eq!(read_password(&inner), Some("token-v1".into()));

        provider.set_token("token-v2");
        ClusterConnInner::refresh_iam_token_in_cluster_params(&inner).await;
        assert_eq!(read_password(&inner), Some("token-v2".into()));
        assert_eq!(provider.calls(), 2);
    }
}

struct PendingRequest<C> {
    retry: u32,
    sender: oneshot::Sender<RedisResult<Response>>,
    info: RequestInfo<C>,
}

pin_project! {
    struct Request<C> {
        retry_params: RetryParams,
        request: Option<PendingRequest<C>>,
        core: Arc<InnerCore<C>>,
        #[pin]
        future: RequestState<BoxFuture<'static, OperationResult>>,
    }
}

/// How a reconnect treats the existing connection to a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ReconnectMode {
    /// Keep the existing connection if it passes a health check.
    CheckExisting,
    /// Replace the existing connection even if it is healthy, e.g. after a circular MOVED from an
    /// old instance kept alive behind the same endpoint.
    Replace,
}

impl ReconnectMode {
    /// The `(conn_type, existing_conn)` arguments for `trigger_refresh_connection_tasks`.
    /// Replacing also replaces the management connection, which is attached to the same node.
    pub(crate) fn refresh_args(self) -> (RefreshConnectionType, ExistingConnection) {
        match self {
            Self::CheckExisting => (
                RefreshConnectionType::OnlyUserConnection,
                ExistingConnection::HealthCheck,
            ),
            Self::Replace => (
                RefreshConnectionType::AllConnections,
                ExistingConnection::Replace,
            ),
        }
    }
}

/// What a connection refresh does with the node's existing connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExistingConnection {
    /// Keep the existing connections if they pass a health check.
    HealthCheck,
    /// Don't reuse the existing connections, e.g. because there are none or they are closed;
    /// join a refresh already in progress for the address.
    Ignore,
    /// Replace the existing connections even if they are healthy, superseding a refresh in
    /// progress that may keep them.
    Replace,
}

#[must_use]
enum Next<C> {
    Retry {
        request: PendingRequest<C>,
    },
    RetryBusyLoadingError {
        request: PendingRequest<C>,
        address: String,
    },
    Reconnect {
        // if not set, then a reconnect should happen without sending a request afterwards
        request: Option<PendingRequest<C>>,
        target: String,
        mode: ReconnectMode,
    },
    RefreshSlots {
        // if not set, then a slot refresh should happen without sending a request afterwards
        request: Option<PendingRequest<C>>,
        sleep_duration: Option<Duration>,
        moved_redirect: Option<RedirectNode>,
    },
    ReconnectToInitialNodes {
        // if not set, then a reconnect should happen without sending a request afterwards
        request: Option<PendingRequest<C>>,
    },
    Done,
}

impl<C> Next<C> {
    /// The request this outcome keeps to send again, if any.
    fn retried_request(&self) -> Option<&PendingRequest<C>> {
        match self {
            Next::Retry { request } | Next::RetryBusyLoadingError { request, .. } => Some(request),
            Next::Reconnect { request, .. }
            | Next::RefreshSlots { request, .. }
            | Next::ReconnectToInitialNodes { request } => request.as_ref(),
            Next::Done => None,
        }
    }
}

impl<C> Future for Request<C>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + 'static,
{
    type Output = Next<C>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Self::Output> {
        let mut this = self.as_mut().project();
        let Some(request) = this.request.as_mut() else {
            return Poll::Ready(Next::Done);
        };
        // If the sender is closed, the caller is no longer waiting for the reply, and it is ambiguous
        // whether they expect the side-effect of the request to happen or not. A multi-node request
        // is woken by its sub-requests (or a partial-results deadline), not by the caller, so it
        // also asks to be woken when the caller gives up. Then it drops their receivers, so that
        // they stop and a sub-request is not retried after the caller saw the command time out.
        let caller_gone = match request.info.cmd {
            CmdArg::Cmd {
                routing: InternalRoutingInfo::MultiNode(_),
                ..
            } => request.sender.poll_closed(cx).is_ready(),
            _ => request.sender.is_closed(),
        };
        if caller_gone {
            return Poll::Ready(Next::Done);
        }
        let future = match this.future.as_mut().project() {
            RequestStateProj::Future { future } => future,
            RequestStateProj::Sleep { sleep } => {
                ready!(sleep.poll(cx));
                return Next::Retry {
                    request: self.project().request.take().unwrap(),
                }
                .into();
            }
            RequestStateProj::UpdateMoved { future } => {
                if let Err(err) = ready!(future.poll(cx)) {
                    // Updating the slot map based on the MOVED error is an optimization.
                    // If it fails, proceed by retrying the request with the redirected node,
                    // and allow the slot refresh task to correct the slot map.
                    log_info_lazy!(
                        "cluster",
                        format!(
                            "Failed to update the slot map based on the received MOVED error.
                        Error: {err:?}"
                        )
                    );
                }
                if let Some(request) = self.project().request.take() {
                    return Next::Retry { request }.into();
                }
                return Next::Done.into();
            }
            _ => panic!("Request future must be Some"),
        };

        match ready!(future.poll(cx)) {
            Ok(item) => {
                self.respond(Ok(item));
                Next::Done.into()
            }
            Err((target, err)) => {
                let request = this.request.as_mut().unwrap();
                // TODO - would be nice if we didn't need to repeat this code twice, with & without retries.
                // A fatal error is not retried, but it still reconnects when every connection is
                // lost.
                if request.retry >= this.retry_params.number_of_retries
                    || (matches!(target, OperationTarget::FatalError)
                        && err.kind() == ErrorKind::AllConnectionsUnavailable)
                {
                    let retry_method = err.retry_method();
                    let next = if err.kind() == ErrorKind::AllConnectionsUnavailable {
                        Next::ReconnectToInitialNodes { request: None }.into()
                    } else if matches!(
                        err.retry_method(),
                        RetryMethod::MovedRedirect | RetryMethod::RefreshSlotsAndRetry
                    ) || matches!(target, OperationTarget::NotFound)
                    {
                        let core = this.core.clone();
                        let moved_redirect = core.resolve_redirect_node(err.redirect_node());
                        match target {
                            // Out of retries, but still replace the connection to the node that
                            // redirects to itself, so that later requests don't reuse it.
                            OperationTarget::Node { address }
                                if matches!(retry_method, RetryMethod::MovedRedirect)
                                    && core
                                        .is_circular_moved(moved_redirect.as_ref(), &address) =>
                            {
                                Next::Reconnect {
                                    request: None,
                                    target: address,
                                    mode: ReconnectMode::Replace,
                                }
                                .into()
                            }
                            _ => Next::RefreshSlots {
                                request: None,
                                sleep_duration: None,
                                moved_redirect,
                            }
                            .into(),
                        }
                    } else if matches!(retry_method, RetryMethod::Reconnect)
                        || matches!(retry_method, RetryMethod::ReconnectAndRetry)
                    {
                        if let OperationTarget::Node { address } = target {
                            Next::Reconnect {
                                request: None,
                                target: address,
                                mode: ReconnectMode::CheckExisting,
                            }
                            .into()
                        } else {
                            Next::Done.into()
                        }
                    } else {
                        Next::Done.into()
                    };
                    if !matches!(next, Poll::Ready(Next::Done)) {
                        // `poll_flush` enters recovery for `next` when this poll of the requests
                        // ends, but the caller can send its next command as soon as it has this
                        // error. Close the fast path first, so that command goes through the
                        // event loop and its recovery queue instead of a connection the
                        // recovery may replace.
                        this.core.close_fast_path();
                    }
                    self.respond(Err(err));
                    return next;
                }
                request.retry = request.retry.saturating_add(1);
                // Notify diagnostic handle of retry
                if let CmdArg::Cmd { cmd, .. } = &request.info.cmd {
                    cmd.mark_retry();
                }
                // Record retry attempts metric if telemetry is initialized
                if let Err(e) = GlideOpenTelemetry::record_retry_attempt() {
                    log_error_lazy!(
                        "OpenTelemetry:retry_error",
                        format!("Failed to record retry attempt: {e}")
                    );
                }

                if err.kind() == ErrorKind::AllConnectionsUnavailable {
                    return Next::ReconnectToInitialNodes {
                        request: Some(this.request.take().unwrap()),
                    }
                    .into();
                }

                let sleep_duration = this.retry_params.wait_time_for_retry(request.retry);

                let address = match target {
                    OperationTarget::Node { address } => address,
                    OperationTarget::FanOut => {
                        log_trace_lazy!(
                            "cluster",
                            format!("Request error `{}` multi-node request", err)
                        );

                        // Fanout operations are retried per internal request, and don't need additional retries.
                        // If the error is ConnectionNotFoundForRoute, trigger a slot refresh
                        // to discover potential topology changes (e.g., failover).
                        if err.kind() == ErrorKind::ConnectionNotFoundForRoute {
                            let mut request = this.request.take().unwrap();
                            request.info.reset_routing();
                            return Next::RefreshSlots {
                                request: Some(request),
                                sleep_duration: Some(sleep_duration),
                                moved_redirect: None,
                            }
                            .into();
                        }
                        self.respond(Err(err));
                        return Next::Done.into();
                    }
                    OperationTarget::NotFound => {
                        // TODO - this is essentially a repeat of the retirable error. probably can remove duplication.
                        let mut request = this.request.take().unwrap();
                        request.info.reset_routing();
                        return Next::RefreshSlots {
                            request: Some(request),
                            sleep_duration: Some(sleep_duration),
                            moved_redirect: None,
                        }
                        .into();
                    }
                    OperationTarget::FatalError => {
                        log_trace_lazy!("cluster", format!("Fatal error encountered: {:?}", err));
                        self.respond(Err(err));
                        return Next::Done.into();
                    }
                };

                log_warn_rate_limited!(
                    "cluster",
                    5,
                    format!("Received request error {} on node {:?}.", err, address)
                );

                let retry_method = match err.retry_method() {
                    // The error does not say whether the server got the command. If
                    // it did, an RDMA transfer may still be using the client's memory,
                    // and a reply to a second attempt would not say when the first one
                    // stops; a graph write may have been applied, and would be applied
                    // twice.
                    RetryMethod::RetryImmediately if request.info.cmd.resend_unsafe() => {
                        RetryMethod::NoRetry
                    }
                    retry_method => retry_method,
                };
                match retry_method {
                    RetryMethod::AskRedirect => {
                        let mut request = this.request.take().unwrap();
                        request
                            .info
                            .set_redirect(err.redirect_node().map(|(node, _slot)| {
                                Redirect::Ask(this.core.resolve_address(node), true)
                            }));
                        Next::Retry { request }.into()
                    }
                    RetryMethod::MovedRedirect => {
                        let mut request = this.request.take().unwrap();
                        let core = this.core.clone();
                        let resolved_redirect_node =
                            core.resolve_redirect_node(err.redirect_node());

                        // Check for circular MOVED and trigger reconnect if detected.
                        // The redirect is already resolved; normalize only the current address.
                        if core.is_circular_moved(resolved_redirect_node.as_ref(), &address) {
                            // Reset routing and reconnect with retry
                            request.info.reset_routing();
                            return Next::Reconnect {
                                request: Some(request),
                                target: address,
                                mode: ReconnectMode::Replace,
                            }
                            .into();
                        }

                        // Normal MOVED handling: set redirect and refresh slots
                        request.info.set_redirect(
                            resolved_redirect_node
                                .as_ref()
                                .map(|redirect| Redirect::Moved(redirect.address.clone())),
                        );
                        Next::RefreshSlots {
                            request: Some(request),
                            sleep_duration: None,
                            moved_redirect: resolved_redirect_node,
                        }
                        .into()
                    }
                    RetryMethod::RefreshSlotsAndRetry => {
                        let mut request = this.request.take().unwrap();
                        request.info.reset_routing();
                        Next::RefreshSlots {
                            request: Some(request),
                            sleep_duration: Some(sleep_duration),
                            moved_redirect: None,
                        }
                        .into()
                    }
                    RetryMethod::WaitAndRetry => {
                        let sleep_duration = this.retry_params.wait_time_for_retry(request.retry);
                        request.info.cmd.mark_waiting_to_retry();
                        // Sleep and retry.
                        this.future.set(RequestState::Sleep {
                            sleep: boxed_sleep(sleep_duration),
                        });
                        self.poll(cx)
                    }
                    RetryMethod::Reconnect | RetryMethod::ReconnectAndRetry => {
                        log_warn_rate_limited!(
                            "cluster",
                            5,
                            format!("disconnected from {:?}", address)
                        );
                        let request = if matches!(retry_method, RetryMethod::ReconnectAndRetry) {
                            let mut request = this.request.take().unwrap();
                            // TODO should we reset the redirect here?
                            request.info.reset_routing();
                            Some(request)
                        } else {
                            // Not retried, so the caller must get this error instead of a dropped
                            // sender. The reconnect starts when this poll ends: close the fast
                            // path first, as for an error with no retries left.
                            this.core.close_fast_path();
                            self.respond(Err(err));
                            None
                        };
                        Next::Reconnect {
                            request,
                            target: address,
                            mode: ReconnectMode::CheckExisting,
                        }
                        .into()
                    }
                    RetryMethod::WaitAndRetryOnPrimaryRedirectOnReplica => {
                        Next::RetryBusyLoadingError {
                            request: this.request.take().unwrap(),
                            address,
                        }
                        .into()
                    }
                    RetryMethod::RetryImmediately => Next::Retry {
                        request: this.request.take().unwrap(),
                    }
                    .into(),
                    RetryMethod::NoRetry => {
                        self.respond(Err(err));
                        Next::Done.into()
                    }
                }
            }
        }
    }
}

impl<C> Request<C> {
    fn respond(self: Pin<&mut Self>, msg: RedisResult<Response>) {
        // If `send` errors the receiver has dropped and thus does not care about the message
        let _ = self
            .project()
            .request
            .take()
            .expect("Result should only be sent once")
            .sender
            .send(msg);
    }
}

enum ConnectionCheck<C> {
    Found((String, ConnectionFuture<C>)),
    OnlyAddress(String),
    RandomConnection,
}

/// Drain a recovery queue, failing every buffered request with an error of `kind`
/// carrying `message`, and return the number failed.
///
/// Shared by the recovery-queue teardown paths (`fail_recovery_queue` on
/// escalation to `ReconnectToInitialNodes`, and the `Drop` impl on client
/// teardown) so the drain-and-fail behavior is defined once.
fn fail_queued_senders<C>(
    queue: &mut std::collections::VecDeque<PendingRequest<C>>,
    kind: ErrorKind,
    message: &'static str,
) -> usize {
    let mut failed = 0;
    for request in queue.drain(..) {
        let _ = request.sender.send(Err(RedisError::from((kind, message))));
        failed += 1;
    }
    failed
}

/// The error for a request on, or a recovery of, a client [`ClusterConnection::kill`] closed.
fn client_closed_error() -> RedisError {
    RedisError::from((ErrorKind::ClientClosed, "The client was closed"))
}

/// Clears `SlotRefreshState::in_progress` on drop, so a refresh future cancelled
/// mid-flight (e.g. by a `cluster_scan` timeout) cannot block all later refreshes.
struct SlotRefreshInProgressGuard<'a> {
    in_progress: &'a AtomicBool,
}

impl Drop for SlotRefreshInProgressGuard<'_> {
    fn drop(&mut self) {
        self.in_progress.store(false, Ordering::Relaxed);
    }
}

impl<C> ClusterConnInner<C>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + 'static,
{
    async fn new(
        initial_nodes: &[ConnectionInfo],
        cluster_params: ClusterParams,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
        pubsub_synchronizer: Option<Arc<dyn crate::pubsub_synchronizer::PubSubSynchronizer>>,
        iam_token_provider: Option<Arc<dyn crate::client::IAMTokenProvider>>,
        cert_params_provider: Option<Arc<dyn crate::client::CertParamsProvider>>,
    ) -> RedisResult<Disposable<Self>> {
        let disconnect_notifier = {
            #[cfg(feature = "tokio-comp")]
            {
                Some::<Box<dyn DisconnectNotifier>>(Box::new(TokioDisconnectNotifier::new()))
            }
            #[cfg(not(feature = "tokio-comp"))]
            None
        };

        let discover_az = matches!(
            cluster_params.read_from_replicas,
            crate::cluster_slotmap::ReadFromReplicaStrategy::AZAffinity(_)
                | crate::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(_)
                | crate::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(_)
        );

        let connection_retry_strategy = cluster_params.reconnect_retry_strategy.unwrap_or_default();

        let glide_connection_options = GlideConnectionOptions {
            #[cfg(feature = "rdma")]
            rdma_fabric: cluster_params.rdma_fabric.clone(),
            push_sender,
            disconnect_notifier,
            discover_az,
            connection_timeout: Some(cluster_params.connection_timeout),
            connection_retry_strategy: Some(connection_retry_strategy),
            tcp_nodelay: cluster_params.tcp_nodelay,
            pubsub_synchronizer,
            iam_token_provider,
            cert_params_provider,
        };

        let connections = Self::create_initial_connections(
            initial_nodes,
            &cluster_params,
            glide_connection_options.clone(),
        )
        .await?;

        let topology_checks_interval = cluster_params.topology_checks_interval;
        let slots_refresh_rate_limiter = cluster_params.slots_refresh_rate_limit;
        let (pending_tx, pending_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: cluster_params.server_assisted_cache,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                Default::default(),
                connections,
                cluster_params.read_from_replicas.clone(),
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(cluster_params.clone()),
            pending_requests_tx: pending_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_rx),
            slot_refresh_state: SlotRefreshState::new(slots_refresh_rate_limiter),
            initial_nodes: initial_nodes.to_vec(),
            glide_connection_options,
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        });
        let mut connection = ClusterConnInner {
            inner,
            in_flight_requests: Default::default(),
            refresh_error: None,
            state: ConnectionState::PollComplete,
            periodic_checks_handler: None,
            connections_validation_handler: None,
            recovery_queue: std::collections::VecDeque::new(),
        };
        // Initial slots and subscriptions refresh
        Self::refresh_slots_and_subscriptions_with_retries(
            connection.inner.clone(),
            &RefreshPolicy::NotThrottable,
            SlotRefreshTrigger::InitialConnection,
        )
        .await?;

        if let Some(duration) = topology_checks_interval {
            let periodic_task =
                ClusterConnInner::periodic_topology_check(connection.inner.clone(), duration);
            #[cfg(feature = "tokio-comp")]
            {
                connection.periodic_checks_handler = Some(tokio::spawn(periodic_task));
            }
        }

        let connections_validation_interval = cluster_params.connections_validation_interval;
        if let Some(duration) = connections_validation_interval {
            let connections_validation_handler =
                ClusterConnInner::connections_validation_task(connection.inner.clone(), duration);
            #[cfg(feature = "tokio-comp")]
            {
                connection.connections_validation_handler =
                    Some(tokio::spawn(connections_validation_handler));
            }
        }

        // New client added
        Telemetry::incr_total_clients(1);
        Ok(Disposable::new(connection))
    }

    /// Go through each of the initial nodes and attempt to retrieve all IP entries from them.
    /// If there's a DNS endpoint that directs to several IP addresses, add all addresses to the initial nodes list.
    /// Returns a vector of tuples, each containing a node's address (including the hostname) and its corresponding SocketAddr if retrieved.
    pub(crate) async fn try_to_expand_initial_nodes(
        initial_nodes: &[ConnectionInfo],
    ) -> Vec<(String, Option<SocketAddr>)> {
        stream::iter(initial_nodes)
            .fold(
                Vec::with_capacity(initial_nodes.len()),
                |mut acc, info| async {
                    let (host, port) = match &info.addr {
                        crate::ConnectionAddr::Tcp(host, port) => (host, port),
                        crate::ConnectionAddr::TcpTls {
                            host,
                            port,
                            insecure: _,
                            tls_params: _,
                        } => (host, port),
                        crate::ConnectionAddr::Unix(_) => {
                            // We don't support multiple addresses for a Unix address. Store the initial node address and continue
                            acc.push((info.addr.to_string(), None));
                            return acc;
                        }
                    };
                    match get_socket_addrs(host, *port).await {
                        Ok(socket_addrs) => {
                            for addr in socket_addrs {
                                acc.push((info.addr.to_string(), Some(addr)));
                            }
                        }
                        Err(_) => {
                            // Couldn't find socket addresses, store the initial node address and continue
                            acc.push((info.addr.to_string(), None));
                        }
                    };
                    acc
                },
            )
            .await
    }

    async fn create_initial_connections(
        initial_nodes: &[ConnectionInfo],
        params: &ClusterParams,
        glide_connection_options: GlideConnectionOptions,
    ) -> RedisResult<ConnectionMap<C>> {
        let expanded = Self::try_to_expand_initial_nodes(initial_nodes).await;
        Self::connect_to_expanded_initial_nodes(expanded, params, glide_connection_options).await
    }

    /// Connects to the initial nodes that [`Self::try_to_expand_initial_nodes`] returned: each
    /// seed address paired with one of its resolved socket addresses, if any.
    async fn connect_to_expanded_initial_nodes(
        expanded: Vec<(String, Option<SocketAddr>)>,
        params: &ClusterParams,
        glide_connection_options: GlideConnectionOptions,
    ) -> RedisResult<ConnectionMap<C>> {
        let initial_nodes =
            prepare_initial_connection_addresses(expanded, params.address_resolver.as_deref());
        let connection_types = initial_node_connection_types(&initial_nodes);
        let connections =
            stream::iter(initial_nodes.iter().cloned().zip(connection_types))
                .map(|((node_addr, socket_addr), connection_type)| {
                    let params: ClusterParams = params.clone();
                    let glide_connection_options = glide_connection_options.clone();
                    // set subscriptions to none, they will be applied upon the topology discovery

                    async move {
                        let resolver_configured = params.address_resolver.is_some();
                        let ready_address =
                            ClusterAddress::ReadyToDial(node_addr.clone()).prepare(None);
                        let dial_socket_addr = if ready_address.as_str() == node_addr {
                            socket_addr
                        } else {
                            None
                        };
                        let node_address = if resolver_configured {
                            ready_address.as_str().to_owned()
                        } else {
                            socket_addr
                                .map(|address| address.to_string())
                                .unwrap_or_else(|| ready_address.as_str().to_owned())
                        };
                        let result = connect_and_check_prepared::<C>(
                            &ready_address,
                            params,
                            dial_socket_addr,
                            connection_type,
                            None,
                            glide_connection_options,
                        )
                        .await
                        .get_node();
                        if node_address != ready_address.as_str() {
                            if let Ok(ref node) = result {
                                node.user_connection
                                    .conn
                                    .clone()
                                    .await
                                    .update_push_manager_node_address(node_address.clone());
                            }
                        }
                        result.map(|node| (node_address, node))
                    }
                })
                .buffer_unordered(initial_nodes.len())
                .fold(
                    (
                        ConnectionsMap(DashMap::with_capacity(initial_nodes.len())),
                        None,
                    ),
                    |connections: (ConnectionMap<C>, Option<String>),
                     addr_conn_res: RedisResult<_>| async move {
                        match addr_conn_res {
                            Ok((addr, node)) => {
                                connections.0 .0.insert(addr, node);
                                (connections.0, None)
                            }
                            Err(e) => (connections.0, Some(e.to_string())),
                        }
                    },
                )
                .await;
        if connections.0 .0.is_empty() {
            return Err(RedisError::from((
                ErrorKind::IoError,
                "Failed to create initial connections",
                connections.1.unwrap_or("".to_string()),
            )));
        }
        log_info_lazy!(
            "cluster",
            format!("Connected to initial nodes:\n{}", connections.0)
        );
        Ok(connections.0)
    }

    /// If IAM authentication is configured, refresh the token in `cluster_params` so that
    /// any subsequent connection attempts use a valid credential.
    async fn refresh_iam_token_in_cluster_params(inner: &Arc<InnerCore<C>>) {
        if let Some(ref token_provider) = inner.glide_connection_options.iam_token_provider {
            if let Some(valid_token) = token_provider.get_valid_token().await {
                inner.set_cluster_param(|params| {
                    params.password = Some(valid_token);
                });
            }
        }
    }

    /// If mTLS certificate reload is configured, refresh the client TLS params in
    /// `cluster_params` so that any subsequent connection attempts use the freshest
    /// (last-known-good) certificate/key. Mirrors
    /// [`Self::refresh_iam_token_in_cluster_params`] for the cert-rotation case.
    async fn refresh_cert_params_in_cluster_params(inner: &Arc<InnerCore<C>>) {
        if let Some(ref cert_provider) = inner.glide_connection_options.cert_params_provider {
            if let Some(params) = cert_provider.current_tls_params().await {
                inner.set_cluster_param(|cluster_params| {
                    cluster_params.tls_params = Some(params);
                });
            }
        }
    }

    // Reconnect to the initial nodes provided by the user in the creation of the client,
    // and try to refresh the slots based on the initial connections.
    // Being used when all cluster connections are unavailable.
    fn reconnect_to_initial_nodes(inner: Arc<InnerCore<C>>) -> impl Future<Output = ()> {
        let inner = inner.clone();
        Box::pin(async move {
            if inner.conn_lock.read().closed {
                return;
            }
            Self::refresh_iam_token_in_cluster_params(&inner).await;
            Self::refresh_cert_params_in_cluster_params(&inner).await;
            let cluster_params = inner.get_cluster_param(|params| params.clone());
            let connection_map = match Self::create_initial_connections(
                &inner.initial_nodes,
                &cluster_params,
                inner.glide_connection_options.clone(),
            )
            .await
            {
                Ok(map) => map,
                Err(err) => {
                    log_warn_lazy!(
                        "cluster",
                        format!("Can't reconnect to initial nodes: `{err}`")
                    );
                    return;
                }
            };
            {
                let mut connections = inner.conn_lock.write();
                if connections.closed {
                    return;
                }
                connections.extend_connection_map(connection_map);
            }
            if let Err(err) = Self::refresh_slots_and_subscriptions_with_retries(
                inner.clone(),
                &RefreshPolicy::NotThrottable,
                SlotRefreshTrigger::InitialConnection,
            )
            .await
            {
                log_warn_lazy!(
                    "cluster",
                    format!("Can't refresh slots with initial nodes: `{err}`")
                );
            };
        })
    }

    // Validate all existing user connections and try to reconnect if necessary.
    // In addition, as a safety measure, drop nodes that do not have any assigned slots.
    // This function serves as a cheap alternative to slot_refresh() and thus can be used much more frequently.
    // The function does not discover the topology from the cluster and assumes the cached topology is valid.
    // In addition, the validation is done by peeking at the state of the underlying transport w/o overhead of additional commands to server.
    // If we're during slot refresh, we skip the validation to avoid interfering with the slot refresh process.
    async fn validate_all_user_connections(inner: Arc<InnerCore<C>>) {
        // Try to acquire the topology refresh lock - if we can't, it means a slot refresh is in progress.
        let _guard = match inner.topology_refresh_lock.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                log_debug_lazy!(
                    "cluster",
                    "Skipping connection validation - topology refresh in progress"
                );
                return;
            }
        };

        let mut all_valid_conns = HashMap::new();
        // prep connections and clean out these w/o assigned slots, as we might have established connections to unwanted hosts
        let mut nodes_to_delete = Vec::new();
        let all_nodes_with_slots: HashSet<Arc<String>>;
        {
            let connections_container = inner.conn_lock.read();

            all_nodes_with_slots = connections_container.slot_map.all_node_addresses();

            connections_container
                .all_node_connections()
                .for_each(|(addr, con)| {
                    if all_nodes_with_slots.contains(&addr) {
                        all_valid_conns.insert(addr.clone(), con.clone());
                    } else {
                        nodes_to_delete.push(addr.clone());
                    }
                });

            for addr in &nodes_to_delete {
                connections_container.remove_node(addr);
            }
        }

        // identify nodes with closed connection
        let mut addrs_to_refresh: HashSet<ClusterAddress> = HashSet::new();
        for (addr, con_fut) in &all_valid_conns {
            let con = con_fut.clone().await;
            // connection object might be present despite the transport being closed
            if con.is_closed() {
                // transport is closed, need to refresh
                addrs_to_refresh.insert(ClusterAddress::ReadyToDial(addr.clone()));
            }
        }

        // identify missing nodes
        addrs_to_refresh.extend(
            all_nodes_with_slots
                .iter()
                .filter(|addr| !all_valid_conns.contains_key(addr.as_str()))
                .map(|addr| ClusterAddress::ReadyToDial(addr.to_string())),
        );

        // Identify nodes that have a healthy user connection but no management connection, so the
        // management connection can be added without disturbing the user connection. This happens
        // when a node's management connection was deferred during a slot refresh (a seed host name
        // that resolved to several addresses) and didn't finish in time, or was later dropped as
        // unhealthy; no other periodic check restores it while the topology is unchanged. Nodes
        // already queued above are skipped: an `AllConnections` refresh adds the management
        // connection too.
        let management_candidates: Vec<(String, AsyncClusterNode<C>)> = {
            let connections_container = inner.conn_lock.read();
            connections_container
                .nodes_without_management_connection()
                .into_iter()
                .filter(|(addr, _)| {
                    all_nodes_with_slots.contains(addr)
                        && !addrs_to_refresh.contains(&ClusterAddress::ReadyToDial(addr.clone()))
                })
                .collect()
        };

        if !addrs_to_refresh.is_empty() {
            // don't try existing nodes since we know a. it does not exist. b. exist but its connection is closed
            Self::trigger_refresh_connection_tasks(
                inner.clone(),
                addrs_to_refresh,
                RefreshConnectionType::AllConnections,
                ExistingConnection::Ignore,
            )
            .await;
        }

        // Dial each missing management connection out of band, so the node stays routable in the
        // map throughout, then attach it only if the node is still there and still user-only.
        // Unlike a refresh task, this never removes the live node from the map, and a node whose
        // management connection cannot be established keeps serving on its user connection. A
        // node gets one dial at a time, a node whose dials keep failing (for example, an ACL that
        // denies `CLIENT SETNAME`) is dialed with exponential backoff, and `dispose` aborts the
        // dials with the client.
        if management_candidates.is_empty() {
            if !inner.conn_lock.read().management_dial_backoff.is_empty() {
                inner.conn_lock.write().management_dial_backoff.clear();
            }
            return;
        }
        let mut conn_lock = inner.conn_lock.write();
        if conn_lock.closed {
            return;
        }
        conn_lock.prune_finished_management_tasks();
        conn_lock.retain_management_dial_backoff(|address| {
            management_candidates
                .iter()
                .any(|(candidate, _)| candidate == address)
        });
        let now = tokio::time::Instant::now();
        for (addr, node) in management_candidates {
            if conn_lock.management_completion_in_progress(&addr)
                || !conn_lock.management_dial_allowed(&addr, now)
            {
                continue;
            }
            let task_inner = inner.clone();
            let task_addr = addr.clone();
            let handle = tokio::spawn(async move {
                // Refresh auth as every other dial path does, so a token or cert that rotated while
                // the node sat user-only doesn't make the management dial fail.
                Self::refresh_iam_token_in_cluster_params(&task_inner).await;
                Self::refresh_cert_params_in_cluster_params(&task_inner).await;
                let cluster_params = task_inner.get_cluster_param(|params| params.clone());
                let prepared_addr = crate::cluster::ClusterAddress::ReadyToDial(task_addr.clone())
                    .prepare(cluster_params.address_resolver.as_deref());
                let deadline = refresh_deadline(
                    tokio::time::Instant::now(),
                    cluster_params.connection_timeout,
                );
                let completed = refresh_management_connection_until(
                    &prepared_addr,
                    node,
                    &cluster_params,
                    task_inner.glide_connection_options.clone(),
                    deadline,
                )
                .await;
                let retry_in = {
                    let mut conn_lock = task_inner.conn_lock.write();
                    let succeeded = completed.management_connection.is_some();
                    if let Some(management_connection) = completed.management_connection {
                        conn_lock.attach_management_connection_if_absent(
                            &task_addr,
                            management_connection,
                        );
                    }
                    conn_lock.record_management_dial(
                        &task_addr,
                        succeeded,
                        tokio::time::Instant::now(),
                    )
                };
                if let Some(retry_in) = retry_in {
                    log_debug_lazy!(
                        "cluster",
                        format!(
                            "Node {task_addr} keeps serving on its user connection; the next management connection attempt is in {retry_in:?}"
                        )
                    );
                }
            });
            conn_lock.register_management_completion_task(addr, handle);
        }
    }

    // Creates refresh tasks and await on the tasks' notifier.
    // Awaiting on the notifier guaranties at least one reconnect attempt on each address.
    async fn refresh_and_update_connections(
        inner: Arc<InnerCore<C>>,
        addresses: HashSet<ClusterAddress>,
        conn_type: RefreshConnectionType,
        existing_conn: ExistingConnection,
    ) {
        log_trace_lazy!(
            "cluster",
            "refresh_and_update_connections: calling trigger_refresh_connection_tasks"
        );
        let refresh_task_notifiers = Self::trigger_refresh_connection_tasks(
            inner.clone(),
            addresses,
            conn_type,
            existing_conn,
        )
        .await;

        log_trace_lazy!(
            "cluster",
            "refresh_and_update_connections: Await on all tasks' refresh notifier"
        );
        futures::future::join_all(refresh_task_notifiers).await;
    }

    // Triggers a reconnection Tokio task for each supplied address.
    // If a refresh task is already running for an address, no new task is created;
    // instead, a wait future for the existing task is returned.
    // Wait futures are created under conn_lock before completion can notify them.
    // Callers may safely await them after the task has finished or been superseded.
    async fn trigger_refresh_connection_tasks(
        inner: Arc<InnerCore<C>>,
        addresses: HashSet<ClusterAddress>,
        conn_type: RefreshConnectionType,
        existing_conn: ExistingConnection,
    ) -> Vec<OwnedNotified> {
        log_debug_lazy!(
            "cluster",
            format!("Triggering refresh connections tasks to {:?} ", addresses)
        );

        let mut notifiers = Vec::<OwnedNotified>::new();

        let resolver = inner.get_cluster_param(|p| p.address_resolver.clone());
        let mut prepared_addresses = HashSet::new();
        for address in addresses {
            let ready_address = address.prepare(resolver.as_deref());
            let address = ready_address.as_str().to_owned();
            if !prepared_addresses.insert(address.clone()) {
                continue;
            }
            let mut conn_lock = inner.conn_lock.write();
            if conn_lock.closed {
                log_debug_lazy!(
                    "cluster",
                    format!("Skipping refresh for {}: the client is closed", address)
                );
                break;
            }
            // A request to replace the connection doesn't join a task that may keep the existing
            // one; the new task supersedes it (dropping the old state aborts it and wakes waiters).
            let existing_task = conn_lock
                .refresh_conn_state
                .refresh_address_in_progress
                .get(&address)
                .filter(|task| {
                    existing_conn != ExistingConnection::Replace || !task.may_keep_existing_conn
                })
                .map(|task| match &task.status {
                    RefreshTaskStatus::Reconnecting(notifier) => {
                        Some(notifier.get_notifier().notified_owned())
                    }
                    RefreshTaskStatus::ReconnectingTooLong => {
                        log_debug_lazy!(
                            "cluster",
                            format!("Skipping refresh for {}: reconnecting too long", address)
                        );
                        None
                    }
                });

            if let Some(notifier) = existing_task {
                if let Some(notifier) = notifier {
                    notifiers.push(notifier);
                }
                log_debug_lazy!(
                    "cluster",
                    format!("Skipping refresh for {}: already in progress", address)
                );
                continue;
            }

            let inner_clone = inner.clone();
            let address_clone_for_task = address.clone();

            let mut node_option = conn_lock.remove_node(&address);

            if existing_conn != ExistingConnection::HealthCheck {
                node_option = None;
            }
            let may_keep_existing_conn = node_option.is_some();
            let held_node = node_option.clone();

            let notifier = RefreshTaskNotifier::new();
            notifiers.push(notifier.get_notifier().notified_owned());
            let task_identity = Arc::new(());
            let task_identity_for_task = task_identity.clone();
            let wake = Arc::new(tokio::sync::Notify::new());
            let wake_for_task = wake.clone();

            let handle = tokio::spawn(async move {
                log_info_rate_limited!(
                    "cluster",
                    10,
                    format!(
                        "refreshing connection task to {:?} started",
                        address_clone_for_task
                    )
                );

                // We run infinite retries to reconnect until it succeeds or it's aborted from outside.
                let infinite_backoff_iter = inner_clone
                    .glide_connection_options
                    .connection_retry_strategy
                    .unwrap_or_default()
                    .get_infinite_backoff_dur_iterator();

                let mut node_result = Err(RedisError::from((
                    ErrorKind::ClientError,
                    "No attempts performed",
                )));
                let mut first_attempt = true;
                for backoff_duration in infinite_backoff_iter {
                    Self::refresh_iam_token_in_cluster_params(&inner_clone).await;
                    Self::refresh_cert_params_in_cluster_params(&inner_clone).await;

                    let cluster_params = inner_clone.get_cluster_param(|params| params.clone());

                    node_result = get_or_create_conn(
                        &crate::cluster::ClusterAddress::ReadyToDial(
                            address_clone_for_task.clone(),
                        )
                        .prepare(cluster_params.address_resolver.as_deref()),
                        node_option.clone(),
                        &cluster_params,
                        conn_type,
                        inner_clone.glide_connection_options.clone(),
                    )
                    .await;

                    #[cfg(test)]
                    refresh_task_resolution_tests::park_after_connect_for_test(
                        Arc::as_ptr(&inner_clone) as usize,
                        &address_clone_for_task,
                    );

                    match node_result {
                        Ok(_) => {
                            break;
                        }
                        Err(ref err) => {
                            if first_attempt {
                                if let Some(ref mut conn_state) = inner_clone
                                    .conn_lock
                                    .write()
                                    .refresh_conn_state
                                    .refresh_address_in_progress
                                    .get_mut(&address_clone_for_task)
                                    .filter(|state| {
                                        state.is_same_generation(&task_identity_for_task)
                                    })
                                {
                                    conn_state.status.flip_status_to_too_long();
                                }

                                first_attempt = false;
                            }
                            log_debug_lazy!("cluster", format!("Failed to refresh connection for node {}. Error: `{:?}`. Retrying in {:?}",
                                address_clone_for_task, err, backoff_duration));
                            // A slot refresh that leaves this node to the task ends the sleep.
                            let sleep = tokio::time::sleep(backoff_duration);
                            let woken = wake_for_task.notified();
                            futures::pin_mut!(sleep, woken);
                            if let futures::future::Either::Right(_) =
                                futures::future::select(sleep, woken).await
                            {
                                log_debug_lazy!(
                                    "cluster",
                                    format!(
                                        "Reconnect task for {} woken by a slot refresh",
                                        address_clone_for_task
                                    )
                                );
                            }
                        }
                    }
                }

                match node_result {
                    Ok(node) => {
                        log_info_rate_limited!(
                            "cluster",
                            10,
                            format!(
                                "Succeeded to refresh connection for node {}.",
                                address_clone_for_task
                            )
                        );
                        let ip = node.user_connection.ip;
                        let conn_lock = inner_clone.conn_lock.write();
                        let task_is_current = conn_lock
                            .refresh_conn_state
                            .refresh_address_in_progress
                            .get(&address_clone_for_task)
                            .is_some_and(|state| state.is_same_generation(&task_identity_for_task));
                        if task_is_current {
                            conn_lock.replace_or_add_connection_for_address(
                                &address_clone_for_task,
                                node,
                            );
                            // The slot map's reverse lookup gets the new connection's IP, as for
                            // a node a slot refresh connects. `populate_ips` rebuilds the whole
                            // IP and port index, so it runs only when the node's IP in the slot
                            // map changes; the index is unchanged otherwise.
                            if let Some(ip) = ip {
                                let ip_changed = matches!(
                                    conn_lock.slot_map.nodes_map().get(&address_clone_for_task),
                                    Some(entry) if entry.0 != Some(ip)
                                );
                                if ip_changed {
                                    conn_lock
                                        .slot_map
                                        .populate_ips(vec![(address_clone_for_task.clone(), ip)]);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        log_warn_lazy!(
                            "cluster",
                            format!(
                                "Failed to refresh connection for node {}. Error: `{:?}`",
                                address_clone_for_task, err
                            )
                        );
                    }
                }

                let mut conn_lock = inner_clone.conn_lock.write();
                let task_is_current = conn_lock
                    .refresh_conn_state
                    .refresh_address_in_progress
                    .get(&address_clone_for_task)
                    .is_some_and(|state| state.is_same_generation(&task_identity_for_task));
                if task_is_current {
                    conn_lock
                        .refresh_conn_state
                        .refresh_address_in_progress
                        .remove(&address_clone_for_task);
                }

                #[cfg(test)]
                refresh_task_resolution_tests::signal_old_tail_finished_for_test(
                    Arc::as_ptr(&inner_clone) as usize,
                    &address_clone_for_task,
                );

                log_debug_lazy!(
                    "cluster",
                    format!(
                        "Refreshing connection task to {:?} is done",
                        address_clone_for_task
                    )
                );
            });

            // Keep the task handle and notifier into the RefreshState of this address
            let mut refresh_task_state =
                RefreshTaskState::new(handle, notifier, task_identity, may_keep_existing_conn);
            refresh_task_state.wake = wake;
            if let Some(node) = held_node {
                refresh_task_state.held_conn_kill = Some(Box::new(move || kill_node(&node)));
            }

            conn_lock
                .refresh_conn_state
                .refresh_address_in_progress
                .insert(address.clone(), refresh_task_state);
        }
        log_debug_lazy!("cluster", "trigger_refresh_connection_tasks: Done");
        notifiers
    }

    fn spawn_refresh_slots_task(
        inner: Arc<InnerCore<C>>,
        policy: &RefreshPolicy,
    ) -> JoinHandle<RedisResult<()>> {
        // Clone references for task
        let inner_clone = inner.clone();
        let policy_clone = policy.clone();

        // Spawn the background task and return its handle
        tokio::spawn(async move {
            Self::refresh_slots_and_subscriptions_with_retries(
                inner_clone,
                &policy_clone,
                SlotRefreshTrigger::RuntimeRefresh,
            )
            .await
        })
    }

    /// Asynchronously collects and aggregates responses from multiple cluster nodes according to a specified policy.
    ///
    /// This function drives the fan‐out of a multi‐node command, awaiting individual node replies
    /// and combining or selecting results based on `response_policy`. It covers these high‐level steps:
    ///
    /// # Arguments
    ///
    /// * `receivers`: A list of `(node_address, oneshot::Receiver<RedisResult<Response>>)` pairs.
    ///   Each receiver will yield exactly one `Response` (or error) from its node.
    /// * `routing` – The routing information of the command (e.g., multi‐slot, `AllNodes`, `AllPrimaries`).
    /// * `response_policy` – An `Option<ResponsePolicy>` that dictates how to aggregate the results from the different nodes.
    ///
    /// # Returns
    ///
    /// A `RedisResult<Value>` representing the aggregated result.
    pub async fn aggregate_results(
        receivers: Vec<(Option<String>, oneshot::Receiver<RedisResult<Response>>)>,
        routing: &MultipleNodeRoutingInfo,
        response_policy: Option<ResponsePolicy>,
    ) -> RedisResult<Value> {
        // Helper: extract a single Value from a Response::Single
        let extract_result = |response| match response {
            Response::Single(value) => value,
            Response::Multiple(_) | Response::ClusterScanResult(_, _) => unreachable!(
                "aggregate_results only handles `Response::Single` for multi-node commands"
            ),
        };

        // Converts a Result<RedisResult<Response>, _> into RedisResult<Value>
        let convert_result = |res: Result<RedisResult<Response>, _>| {
            res.map_err(|_| {
                RedisError::from((
                    ErrorKind::ResponseError,
                    "Internal failure: receiver was dropped before delivering a response",
                ))
            }) // this happens only if the result sender is dropped before usage.
            .and_then(|res| res.map(extract_result))
        };

        // Helper: await a (addr, receiver) and return (addr, RedisResult<Value>)
        let get_receiver = |(_, receiver): (_, oneshot::Receiver<RedisResult<Response>>)| async {
            convert_result(receiver.await)
        };

        if receivers.is_empty() {
            return Err(no_fan_out_connections_error());
        }

        match response_policy {
            // ────────────────────────────────────────────────────────────────
            // ResponsePolicy::OneSucceeded:
            // Waits for the *first* successful response and returns it.
            // Any other in-flight responses are dropped.
            // ────────────────────────────────────────────────────────────────
            Some(ResponsePolicy::OneSucceeded) => {
                return future::select_ok(receivers.into_iter().map(|tuple| {
                    Box::pin(get_receiver(tuple).map(|res| {
                        res.map(|val| {
                            // Each future in `receivers` represents a single response from a node.
                            // If an error occurs, the value will be a `ServerError` directly, not a structure
                            // like `Value::Array`  or `Value::Map` containing a `ServerError` inside.
                            // Therefore, checking that val is a `ServerError` is sufficient—we do not need to check for nested errors within
                            // composite values.
                            if let Value::ServerError(err) = val {
                                return Err(err.into());
                            }
                            Ok(val)
                        })
                    }))
                }))
                .await
                .map(|(result, _)| result)?;
            }
            // ────────────────────────────────────────────────────────────────
            // ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty:
            // Waits for each response:
            //   - Returns the first non-Nil success immediately.
            //   - If all are Ok(Nil), returns Value::Nil.
            //   - If any error occurs (and no success is returned), returns the last error.
            // ────────────────────────────────────────────────────────────────
            Some(ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty) => {
                // We want to see each response as it arrives, and:
                //  • If we see `Ok(Value::Nil)`, increment a counter.
                //  • If we see `Ok(other_value)`, return it immediately.
                //  • If we see `Err(e)` or `Ok(Value::ServerError)`, remember it as `last_err`.
                //
                // Once the stream is exhausted:
                //  – if all successes were Nil → return Value::Nil (indicates that all shards are empty).
                //  – else → return the last error we saw (or a generic “all‐unavailable” error).
                //
                // If we received a mix of errors and `Nil`s, we can't determine if all shards are empty, thus we return the last received error instead of `Nil`.
                let num_of_results: usize = receivers.len();
                let mut futures = receivers
                    .into_iter()
                    .map(get_receiver)
                    .collect::<FuturesUnordered<_>>();
                let mut nil_counter = 0;
                let mut last_err = None;
                while let Some(result) = futures.next().await {
                    match result {
                        Ok(Value::Nil) => nil_counter += 1,
                        // If the value is a `ServerError` → the command failed for this node.
                        Ok(Value::ServerError(err)) => {
                            last_err = Some(err.into());
                        }
                        Ok(val) => return Ok(val),
                        // If we received a RedisError, it means that this receiver returned a RecvError
                        Err(e) => last_err = Some(e),
                    }
                }

                if nil_counter == num_of_results {
                    // All received results are `Nil`
                    Ok(Value::Nil)
                } else {
                    Err(last_err.unwrap_or_else(|| {
                        (
                            ErrorKind::AllConnectionsUnavailable,
                            "Couldn't find any connection",
                        )
                            .into()
                    }))
                }
            }

            // ────────────────────────────────────────────────────────────────
            // All other policies (e.g., AllSucceeded, Aggregate, CombineArrays, etc):
            // Waits for all responses, collects them, and delegates to
            // `aggregate_resolved_results` for interpretation.
            // ────────────────────────────────────────────────────────────────
            Some(ResponsePolicy::AllSucceeded)
            | Some(ResponsePolicy::Aggregate(_))
            | Some(ResponsePolicy::AggregateArray(_))
            | Some(ResponsePolicy::AggregateLogical(_))
            | Some(ResponsePolicy::CombineArrays)
            | Some(ResponsePolicy::CombineMaps)
            | Some(ResponsePolicy::Special)
            | None => {
                let collected = future::try_join_all(receivers.into_iter().map(
                    |(addr, receiver)| async move {
                        let res = convert_result(receiver.await)?;
                        Ok::<(Option<String>, Value), RedisError>((addr, res))
                    },
                ))
                .await?;
                Self::aggregate_resolved_results(collected, routing, response_policy)
            }
        }
    }

    /// Collects a fan-out with partial results (see [`Cmd::set_allow_partial_results`])
    /// into a map of node address to that node's reply or error.
    ///
    /// Waits for every node, but no later than `deadline`. A node that has not
    /// answered by then is reported as timed out and its receiver is dropped,
    /// so its sub-request is not retried; a reply already in flight still ends
    /// at the connection's response timeout. Errors are stored as
    /// `Value::ServerError` by [`ServerError::from_error_keeping_kind`].
    /// The map has an entry for every node even when all of them failed.
    ///
    /// Also returns whether any node was unreachable ([`is_node_unreachable`]).
    async fn collect_partial_results(
        receivers: Vec<(Option<String>, oneshot::Receiver<RedisResult<Response>>)>,
        deadline: Option<std::time::Instant>,
    ) -> RedisResult<(Value, bool)> {
        let entries = future::try_join_all(receivers.into_iter().map(
            |(address, receiver)| async move {
                let address = address.ok_or_else(|| {
                    RedisError::from((
                        ErrorKind::ResponseError,
                        "No address provided for response in partial results",
                    ))
                })?;
                let result = match deadline {
                    Some(deadline) => {
                        tokio::time::timeout_at(deadline.into(), receiver)
                            .await
                            .unwrap_or_else(|_| {
                                Ok(Err(io::Error::from(io::ErrorKind::TimedOut).into()))
                            })
                    }
                    None => receiver.await,
                };
                let node_unreachable = matches!(&result, Ok(Err(err)) if is_node_unreachable(err));
                let value = match result {
                    Ok(Ok(Response::Single(value))) => value,
                    Ok(Ok(_)) => unreachable!(
                        "collect_partial_results only handles `Response::Single` for multi-node commands"
                    ),
                    Ok(Err(err)) => Value::ServerError(ServerError::from_error_keeping_kind(err)),
                    Err(_) => Value::ServerError(
                        RedisError::from((
                            ErrorKind::ResponseError,
                            "Internal failure: receiver was dropped before delivering a response",
                        ))
                        .into(),
                    ),
                };
                Ok::<_, RedisError>((
                    (Value::BulkString(address.into_bytes().into()), value),
                    node_unreachable,
                ))
            },
        ))
        .await?;
        let any_unreachable = entries
            .iter()
            .any(|(_, node_unreachable)| *node_unreachable);
        let pairs = entries.into_iter().map(|(pair, _)| pair).collect();
        Ok((Value::Map(pairs), any_unreachable))
    }

    /// Synchronously folds a fully‐collected `Vec<(Option<String>, Value)>` according to `response_policy`.
    ///
    /// This helper is called after all node replies have been received and converted to `(addr, Value)`.
    /// Each policy’s logic is applied to that vector of resolved results, returning a single `Value` or error.
    ///
    /// This function is used to handle the results of multi‐node commands, where the replies from multiple nodes are not collected using receivers,
    /// but rather already collected into a vector of `(Option<String>, Value)` pairs (e.g. within a pipeline).
    ///
    /// # Arguments
    ///
    /// * `resolved` – A vector of `(Option<String>, Value)` pairs, where:
    ///     - `Option<String>` is the node address (used for map/policy keys).
    ///     - `Value` is the node’s reply.
    /// * `routing` – The routing information of the command (e.g., multi‐slot, `AllNodes`, `AllPrimaries`).
    /// * `response_policy` – An `Option<ResponsePolicy>` that dictates how to aggregate the results from the different nodes.
    ///
    /// # Returns
    ///
    /// A `RedisResult<Value>` representing the aggregated result.
    fn aggregate_resolved_results(
        resolved: Vec<(Option<String>, Value)>,
        routing: &MultipleNodeRoutingInfo,
        response_policy: Option<ResponsePolicy>,
    ) -> RedisResult<Value> {
        // TODO: add support for returning partial results
        let should_check_errors = match response_policy {
            Some(ResponsePolicy::CombineArrays)
            | Some(ResponsePolicy::Special)
            | Some(ResponsePolicy::AllSucceeded)
            | Some(ResponsePolicy::Aggregate(_))
            | Some(ResponsePolicy::AggregateArray(_))
            | Some(ResponsePolicy::AggregateLogical(_))
            | Some(ResponsePolicy::CombineMaps)
            | None => true,
            Some(ResponsePolicy::OneSucceeded)
            | Some(ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty) => false,
        };

        // If we should check for errors, we iterate through the resolved values
        // and return the first error we find.
        if should_check_errors {
            for (_addr, val) in resolved.iter() {
                if let Value::ServerError(err) = val {
                    return Err(err.clone().into());
                }
            }
        }

        let total = resolved.len();

        match response_policy {
            // ——————————————————————————————————————————
            // AllSucceeded: fail if any Err, otherwise return the last Ok value.
            // ——————————————————————————————————————————
            Some(ResponsePolicy::AllSucceeded) => resolved
                .into_iter()
                .next_back()
                .map(|(_, val)| val)
                .ok_or_else(|| {
                    RedisError::from((
                        ErrorKind::ResponseError,
                        "No responses to aggregate for AllSucceeded",
                    ))
                }),

            // ——————————————————————————————————————————
            // Aggregate(op): fail on any Err, otherwise call cluster_routing::aggregate
            // ——————————————————————————————————————————
            Some(ResponsePolicy::Aggregate(op)) => {
                let all_vals: Vec<Value> = resolved.into_iter().map(|(_addr, val)| val).collect();
                crate::cluster_routing::aggregate(all_vals, op)
            }

            // ——————————————————————————————————————————
            // AggregateArray(op): fail on any Err, otherwise call cluster_routing::aggregate_array
            // ——————————————————————————————————————————
            Some(ResponsePolicy::AggregateArray(op)) => {
                let all_vals: Vec<Value> = resolved.into_iter().map(|(_addr, val)| val).collect();
                crate::cluster_routing::aggregate_array(all_vals, op)
            }

            // ——————————————————————————————————————————
            // AggregateLogical(op): fail on any Err, otherwise call cluster_routing::logical_aggregate
            // ——————————————————————————————————————————
            Some(ResponsePolicy::AggregateLogical(op)) => {
                let all_vals: Vec<Value> = resolved.into_iter().map(|(_addr, val)| val).collect();
                crate::cluster_routing::logical_aggregate(all_vals, op)
            }

            // ——————————————————————————————————————————
            // CombineArrays: collect all values, then call combine_array_results
            // (or combine_and_sort_array_results if `routing` is MultiSlot)
            // ——————————————————————————————————————————
            Some(ResponsePolicy::CombineArrays) => {
                let all_vals: Vec<Value> = resolved.into_iter().map(|(_addr, val)| val).collect();
                match routing {
                    MultipleNodeRoutingInfo::MultiSlot((keys_vec, args_pattern)) => {
                        crate::cluster_routing::combine_and_sort_array_results(
                            all_vals,
                            keys_vec,
                            args_pattern,
                        )
                    }
                    _ => crate::cluster_routing::combine_array_results(all_vals),
                }
            }

            // ——————————————————————————————————————————
            // CombineMaps: fail on any Err, otherwise call cluster_routing:combine_map_results
            // ——————————————————————————————————————————
            Some(ResponsePolicy::CombineMaps) => {
                let all_vals: Vec<Value> = resolved.into_iter().map(|(_addr, val)| val).collect();
                crate::cluster_routing::combine_map_results(all_vals)
            }

            // ——————————————————————————————————————————
            // Special or None:
            // ——————————————————————————————————————————
            Some(ResponsePolicy::Special) | None => {
                let mut pairs: Vec<(Value, Value)> = Vec::with_capacity(total);
                for (addr_opt, value) in resolved {
                    let key_bytes = match addr_opt {
                        Some(addr) => addr.into_bytes(),
                        None => return Err(RedisError::from((
                            ErrorKind::ResponseError,
                            "No address provided for response in Special or None response policy",
                        ))),
                    };
                    pairs.push((Value::BulkString(key_bytes.into()), value));
                }
                Ok(Value::Map(pairs))
            }

            // ——————————————————————————————————————————
            // If we reach here, it means that the replies from multiple nodes are not collected using `oneshot::Receiver`,
            // but rather already collected into a vector of `(Option<String>, Value)` pairs (e.g. within a pipeline).
            // ——————————————————————————————————————————

            // ────────────────────────────────────────────────────────────────
            // ResponsePolicy::OneSucceeded:
            // Waits for the *first* successful response and returns it.
            // Any other in-flight responses are dropped.
            // ────────────────────────────────────────────────────────────────
            Some(ResponsePolicy::OneSucceeded) => {
                // Return the first successful (non-error) response, or the last error if all failed.
                let mut last_err = None;
                for (_addr, val) in resolved {
                    match val {
                        Value::ServerError(err) => {
                            last_err = Some(err.into());
                        }
                        val => return Ok(val),
                    }
                }
                Err(last_err.unwrap_or_else(|| {
                    (
                        ErrorKind::AllConnectionsUnavailable,
                        "Couldn't find any connection",
                    )
                        .into()
                }))
            }
            // ────────────────────────────────────────────────────────────────
            // ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty:
            // Waits for each response:
            //   - Returns the first non-Nil success immediately.
            //   - If all are Ok(Nil), returns Value::Nil.
            //   - If any error occurs (and no success is returned), returns the last error.
            // ────────────────────────────────────────────────────────────────
            Some(ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty) => {
                // We want to see each response as it arrives, and:
                //  • If we see `Value::Nil`, increment a counter.
                //  • If we see `Value::ServerError`, remember it as `last_err`.
                //  • If we see `other_value`, return it immediately.
                //
                // Once the stream is exhausted:
                //  – if all successes were Nil → return Value::Nil (indicates that all shards are empty).
                //  – else → return the last error we saw (or a generic “all‐unavailable” error).
                //
                // If we received a mix of errors and `Nil`s, we can't determine if all shards are empty, thus we return the last received error instead of `Nil`.
                let mut nil_counter = 0;
                let mut last_err = None;
                let num_results = resolved.len();

                for (_addr, val) in resolved {
                    match val {
                        Value::Nil => nil_counter += 1,
                        Value::ServerError(err) => {
                            last_err = Some(err.into());
                        }
                        val => return Ok(val),
                    }
                }

                if nil_counter == num_results {
                    Ok(Value::Nil)
                } else {
                    Err(last_err.unwrap_or_else(|| {
                        (
                            ErrorKind::AllConnectionsUnavailable,
                            "Couldn't find any connection",
                        )
                            .into()
                    }))
                }
            }
        }
    }

    // Query a node to discover slot-> master mappings with retries
    async fn refresh_slots_and_subscriptions_with_retries(
        inner: Arc<InnerCore<C>>,
        policy: &RefreshPolicy,
        trigger: SlotRefreshTrigger,
    ) -> RedisResult<()> {
        let _guard = inner.topology_refresh_lock.lock().await;
        Self::refresh_slots_and_subscriptions_with_retries_inner(inner.clone(), policy, trigger)
            .await
    }

    async fn refresh_slots_and_subscriptions_with_retries_inner(
        inner: Arc<InnerCore<C>>,
        policy: &RefreshPolicy,
        trigger: SlotRefreshTrigger,
    ) -> RedisResult<()> {
        let SlotRefreshState {
            in_progress,
            last_run,
            rate_limiter,
        } = &inner.slot_refresh_state;
        // Ensure only a single slot refresh operation occurs at a time
        // Time the acquisition attempt for diagnostic visibility
        let acquire_start = std::time::Instant::now();
        if in_progress
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            log_warn_lazy!("topology_refresh", "Concurrent slot refresh rejected by compare_exchange (another refresh is already in progress)");
            return Ok(());
        }
        let _in_progress_guard = SlotRefreshInProgressGuard { in_progress };
        let acquire_elapsed = acquire_start.elapsed();
        if acquire_elapsed > Duration::from_millis(100) {
            log_warn_lazy!(
                "topology_refresh",
                format!(
                    "in_progress lock acquisition took {:?} (>100ms threshold)",
                    acquire_elapsed
                )
            );
        }

        let mut should_refresh_slots = true;
        if *policy == RefreshPolicy::Throttable {
            // Check if the current slot refresh is triggered before the wait duration has passed
            let last_run_rlock = last_run.read().await;
            if let Some(last_run_time) = *last_run_rlock {
                let passed_time = SystemTime::now()
                    .duration_since(last_run_time)
                    .unwrap_or_else(|err| {
                        log_warn_lazy!("cluster", format!("Failed to get the duration since the last slot refresh, received error: {:?}",
                            err));
                        // Setting the passed time to 0 will force the current refresh to continue and reset the stored last_run timestamp with the current one
                        Duration::from_secs(0)
                    });
                let wait_duration = rate_limiter.wait_duration();
                if passed_time <= wait_duration {
                    log_debug_lazy!("topology_refresh", format!(
                        "Throttle: skipping slot refresh. passed_time={:?}, wait_duration={:?}, policy={:?}",
                        passed_time, wait_duration, policy));
                    should_refresh_slots = false;
                }
            }
        }

        let mut res = Ok(());
        if should_refresh_slots {
            let retry_strategy = ExponentialFactorBackoff::from_millis(
                DEFAULT_REFRESH_SLOTS_RETRY_BASE_DURATION_MILLIS,
                DEFAULT_REFRESH_SLOTS_RETRY_BASE_FACTOR,
            )
            .map(jitter_range(0.8, 1.2))
            .take(DEFAULT_NUMBER_OF_REFRESH_SLOTS_RETRIES);
            let retries_counter = AtomicUsize::new(0);
            res = Retry::spawn(retry_strategy, || async {
                let curr_retry = retries_counter.fetch_add(1, atomic::Ordering::Relaxed);
                Self::refresh_slots(inner.clone(), curr_retry, trigger)
                    .await
                    .map_err(|err| {
                        log_warn_lazy!(
                            "topology_refresh",
                            format!("Slot refresh retry {} failed: {:?}", curr_retry, err)
                        );
                        if matches!(
                            err.kind(),
                            ErrorKind::AllConnectionsUnavailable
                                | ErrorKind::PermissionDenied
                                | ErrorKind::AuthenticationFailed
                                | ErrorKind::ClientClosed
                        ) {
                            RetryError::permanent(err)
                        } else {
                            RetryError::transient(err)
                        }
                    })
            })
            .await;
        }
        res
    }

    /// Determines if the cluster topology has changed and refreshes slots and subscriptions if needed.
    /// Returns `RedisResult` with `true` if changes were detected and slots were refreshed,
    /// or `false` if no changes were found. Raises an error if refreshing the topology fails.
    pub(crate) async fn check_topology_and_refresh_if_diff(
        inner: Arc<InnerCore<C>>,
        policy: &RefreshPolicy,
    ) -> RedisResult<bool> {
        let _guard = inner.topology_refresh_lock.lock().await;

        let topology_changed = Self::check_for_topology_diff(inner.clone()).await;
        if topology_changed {
            Self::refresh_slots_and_subscriptions_with_retries_inner(
                inner.clone(),
                policy,
                SlotRefreshTrigger::RuntimeRefresh,
            )
            .await?;
        }
        Ok(topology_changed)
    }

    async fn periodic_topology_check(inner: Arc<InnerCore<C>>, interval_duration: Duration) {
        loop {
            let _ = boxed_sleep(interval_duration).await;
            // Check and refresh topology if needed
            let _ = match Self::check_topology_and_refresh_if_diff(
                inner.clone(),
                &RefreshPolicy::Throttable,
            )
            .await
            {
                Ok(topology_changed) => !topology_changed,
                Err(err) => {
                    log_warn_lazy!(
                        "cluster",
                        format!(
                            "Failed to refresh slots during periodic topology checks:\n{:?}",
                            err
                        )
                    );
                    true
                }
            };
        }
    }

    async fn connections_validation_task(inner: Arc<InnerCore<C>>, interval_duration: Duration) {
        loop {
            if let Some(disconnect_notifier) =
                inner.glide_connection_options.disconnect_notifier.clone()
            {
                disconnect_notifier
                    .wait_for_disconnect_with_timeout(&interval_duration)
                    .await;
            } else {
                let _ = boxed_sleep(interval_duration).await;
            }

            Self::validate_all_user_connections(inner.clone()).await;
        }
    }

    /// Queries log2n nodes (where n represents the number of cluster nodes) to determine whether their
    /// topology view differs from the one currently stored in the connection manager.
    /// Returns true if change was detected, otherwise false.
    async fn check_for_topology_diff(inner: Arc<InnerCore<C>>) -> bool {
        let num_of_nodes = inner.conn_lock.read().len();
        let num_of_nodes_to_query =
            std::cmp::max(num_of_nodes.checked_ilog2().unwrap_or(0) as usize, 1);
        let TopologyQueryResult {
            topology_result,
            failed_connections,
        } = calculate_topology_from_random_nodes(
            &inner,
            num_of_nodes_to_query,
            DEFAULT_NUMBER_OF_REFRESH_SLOTS_RETRIES,
            SlotRefreshTrigger::RuntimeRefresh,
        )
        .await;

        if let Ok((_, found_topology_hash)) = topology_result {
            if inner.conn_lock.read().get_current_topology_hash() != found_topology_hash {
                return true;
            }
        }

        if let Some(failed) = failed_connections {
            if !failed.is_empty() {
                log_trace_lazy!(
                    "cluster",
                    "check_for_topology_diff: calling trigger_refresh_connection_tasks"
                );
                Self::trigger_refresh_connection_tasks(
                    inner,
                    failed,
                    RefreshConnectionType::OnlyManagementConnection,
                    ExistingConnection::HealthCheck,
                )
                .await;
            }
        }

        false
    }

    async fn refresh_slots(
        inner: Arc<InnerCore<C>>,
        curr_retry: usize,
        trigger: SlotRefreshTrigger,
    ) -> RedisResult<()> {
        if inner.conn_lock.read().closed {
            return Err(client_closed_error());
        }
        // Update the slot refresh last run timestamp
        let now = SystemTime::now();
        let mut last_run_wlock = inner.slot_refresh_state.last_run.write().await;
        *last_run_wlock = Some(now);
        drop(last_run_wlock);
        Self::refresh_slots_inner(inner, curr_retry, trigger).await
    }

    /// Finds the existing connections to `addr`, by address or by its resolved IPs, checks them
    /// and replaces unhealthy ones, or connects to a new node, for `refresh_slots_inner`. Takes up
    /// to `connection_timeout`.
    async fn refresh_node_connections(
        inner: Arc<InnerCore<C>>,
        addr: String,
        cluster_params: ClusterParams,
        glide_connection_options: GlideConnectionOptions,
    ) -> (String, RedisResult<AsyncClusterNode<C>>) {
        let connection_timeout = cluster_params.connection_timeout;
        // TODO: Expose separate `dns_timeout` configuration in advanced settings
        // to allow users to control DNS resolution timeout independently from connection timeout.
        // Issue: https://github.com/valkey-io/valkey-glide/issues/5298
        let deadline = refresh_deadline(tokio::time::Instant::now(), connection_timeout);
        let prepared_addr = crate::cluster::ClusterAddress::ReadyToDial(addr.clone())
            .prepare(cluster_params.address_resolver.as_deref());
        let result = tokio::time::timeout_at(deadline, async {
            // Check for existing connection by direct address
            let node = inner.conn_lock.read().node_for_address(&addr);

            let node = match node {
                Some(n) => Some(n),
                None => {
                    // If it's a DNS endpoint, it could have been stored in the existing connections vector
                    // using the resolved IP address instead of the DNS endpoint's name.
                    // We shall check if a connection already exists under the resolved IP name.
                    let conn = if let Some((host, port)) = get_host_and_port_from_addr(&addr) {
                        if let Ok(mut socket_addresses) = get_socket_addrs(host, port).await {
                            let conn_lock = inner.conn_lock.read();
                            socket_addresses.find_map(|socket_addr| {
                                conn_lock.node_for_address(&socket_addr.to_string())
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    // If we found a connection by IP lookup, update the PushManager. This ensures
                    // the PushManager stores the DNS address (which matches the connection_map key)
                    // instead of the old IP or config endpoint address, which is needed for pubsub tracking.
                    if let Some(ref node) = conn {
                        node.user_connection
                            .conn
                            .clone()
                            .await
                            .update_push_manager_node_address(addr.clone());
                    }
                    conn
                }
            };

            // A missing or unhealthy management connection is added after this timeout,
            // in the time left, so that a slow one can't cost the node its user connection.
            get_or_create_conn_deferring_management(
                &prepared_addr,
                node,
                &cluster_params,
                RefreshConnectionType::AllConnections,
                glide_connection_options.clone(),
                true,
            )
            .await
        })
        .await
        .unwrap_or_else(|e| Err(e.into()));
        let result = match result {
            Ok((node, true)) => Ok(refresh_management_connection_until(
                &prepared_addr,
                node,
                &cluster_params,
                glide_connection_options,
                deadline,
            )
            .await),
            Ok((node, false)) => Ok(node),
            Err(err) => Err(err),
        };

        (addr, result)
    }

    /// Whether `node`'s user connection is made and its transport is open. The connection a
    /// reconnect task puts in the map is made, so this does not wait; one that is still being
    /// made counts as not usable.
    fn has_open_user_connection(node: &AsyncClusterNode<C>) -> bool {
        node.user_connection
            .conn
            .clone()
            .now_or_never()
            .is_some_and(|conn| !conn.is_closed())
    }

    // Query a node to discover slot-> master mappings
    async fn refresh_slots_inner(
        inner: Arc<InnerCore<C>>,
        curr_retry: usize,
        trigger: SlotRefreshTrigger,
    ) -> RedisResult<()> {
        let num_of_nodes = inner.conn_lock.read().len();
        const MAX_REQUESTED_NODES: usize = 10;
        let num_of_nodes_to_query = num_of_nodes.min(MAX_REQUESTED_NODES);

        let (new_slots, topology_hash) = calculate_topology_from_random_nodes(
            &inner,
            num_of_nodes_to_query,
            curr_retry,
            trigger,
        )
        .await
        .topology_result?;

        // Create a new connection vector of the found nodes
        let nodes = new_slots.all_node_addresses();
        let nodes_len = nodes.len();

        // Ensure cluster_params has a fresh IAM token and reloaded cert before creating connections
        Self::refresh_iam_token_in_cluster_params(&inner).await;
        Self::refresh_cert_params_in_cluster_params(&inner).await;
        let cluster_params = inner.get_cluster_param(|params| params.clone());
        let glide_connection_options = &inner.glide_connection_options;

        // A node the client has lost (no connection, and a reconnect task for it in progress) is
        // left to that task, which keeps it when the new topology is installed. Dialing it here
        // too would hold the refresh, and every request queued behind it, for up to
        // `connection_timeout` when the node does not answer, and then install the topology
        // read before that wait. Its task is woken, so that it dials now, in the background, rather
        // than at the end of its backoff. If no node of the topology has a connection now, all of
        // them are dialed, lost nodes included.
        let lost_nodes: HashSet<String> = {
            let conn_lock = inner.conn_lock.read();
            let lost: HashSet<String> = if nodes
                .iter()
                .any(|addr| conn_lock.node_for_address(addr.as_str()).is_some())
            {
                nodes
                    .iter()
                    .filter(|addr| {
                        conn_lock.node_for_address(addr.as_str()).is_none()
                            && conn_lock
                                .refresh_conn_state
                                .refresh_address_in_progress
                                .contains_key(addr.as_str())
                    })
                    .map(|addr| addr.to_string())
                    .collect()
            } else {
                HashSet::new()
            };
            for addr in &lost {
                if let Some(task) = conn_lock
                    .refresh_conn_state
                    .refresh_address_in_progress
                    .get(addr.as_str())
                {
                    task.wake.notify_one();
                }
            }
            lost
        };
        if !lost_nodes.is_empty() {
            log_info_lazy!(
                "cluster",
                format!("refresh_slots: leaving nodes to their reconnect tasks: {lost_nodes:?}")
            );
        }

        // Find existing connections (by address or DNS resolution) or create new ones
        let connection_futures = nodes
            .into_iter()
            .filter(|addr| !lost_nodes.contains(addr.as_str()))
            .map(|addr| {
                Self::refresh_node_connections(
                    Arc::clone(&inner),
                    addr.to_string(),
                    cluster_params.clone(),
                    glide_connection_options.clone(),
                )
            });

        // Await all connection futures, this is bounded by `connection_timeout`.
        let mut results = futures::future::join_all(connection_futures).await;

        // None of the nodes the refresh checked has a usable connection, and no lost node's task
        // has connected yet: the lost nodes are dialed here too, as when none is lost, rather than
        // install a topology with no connection. They stay in `lost_nodes`, so that a task which
        // connects while these dials run, and whose node's dial here fails, still has its
        // connection installed. A task's connection whose transport has closed since counts as
        // none.
        let mut left_to_connected_tasks = false;
        if !lost_nodes.is_empty() && results.iter().all(|(_, result)| result.is_err()) {
            let task_connected = {
                let conn_lock = inner.conn_lock.read();
                lost_nodes.iter().any(|addr| {
                    conn_lock
                        .node_for_address(addr)
                        .is_some_and(|node| Self::has_open_user_connection(&node))
                })
            };
            left_to_connected_tasks = task_connected;
            if !task_connected {
                log_info_lazy!(
                    "cluster",
                    format!("refresh_slots: no other node is connected, dialing: {lost_nodes:?}")
                );
                let lost_futures = lost_nodes.iter().cloned().map(|addr| {
                    Self::refresh_node_connections(
                        Arc::clone(&inner),
                        addr,
                        cluster_params.clone(),
                        glide_connection_options.clone(),
                    )
                });
                results.extend(futures::future::join_all(lost_futures).await);
            }
        }

        // Collect successful connections and extract resolved IPs for reverse lookup.
        let new_connections = ConnectionsMap(DashMap::with_capacity(nodes_len));
        let mut resolved_ips: Vec<(String, IpAddr)> = Vec::new();
        for (addr, result) in results {
            if let Ok(node) = result {
                if let Some(ip) = node.user_connection.ip {
                    resolved_ips.push((addr.clone(), ip));
                }
                new_connections.0.insert(addr, node);
            }
        }

        log_info_lazy!(
            "cluster",
            format!("refresh_slots found nodes:\n{new_connections}")
        );
        // Populate IP→address reverse lookup from DNS-resolved IPs,
        // then carry over any IPs from the previous slot map that weren't re-resolved.
        new_slots.populate_ips(resolved_ips);

        #[cfg(test)]
        refresh_task_resolution_tests::before_install_for_test(Arc::as_ptr(&inner) as usize);

        // Reset the current slot map and connection vector with the new ones
        let orphaned = {
            let mut write_guard = inner.conn_lock.write();
            // Killed while the new connections were made: they are dropped unused.
            if write_guard.closed {
                return Err(client_closed_error());
            }
            let old_topology_hash = write_guard.get_current_topology_hash();
            // A reconnect task that succeeded during this refresh put its node in the old map. Its
            // connection's IP is registered as for the nodes this refresh connected, before the old
            // map's IPs are carried over. A node the refresh dialed itself, with success, keeps that
            // connection. A task's connection whose transport has closed is not carried over.
            let mut carried_over_ips: Vec<(String, IpAddr)> = Vec::new();
            for addr in &lost_nodes {
                if new_connections.0.contains_key(addr) {
                    continue;
                }
                if let Some(node) = write_guard.node_for_address(addr) {
                    if !Self::has_open_user_connection(&node) {
                        continue;
                    }
                    if let Some(ip) = node.user_connection.ip {
                        carried_over_ips.push((addr.clone(), ip));
                    }
                    new_connections.0.insert(addr.clone(), node);
                }
            }
            // The lost nodes were not dialed because a task's connection was in the map, and every
            // such connection has since been removed (a replica's LOADING error removes its node by
            // address, and a closed one is not carried over): installing would leave no connection.
            // The refresh fails instead, so that it is retried, and the retry dials the nodes that
            // have neither a connection nor a task. A removed connection is not put back.
            if left_to_connected_tasks && new_connections.0.is_empty() {
                return Err(RedisError::from((
                    ErrorKind::IoError,
                    "Slot refresh found no usable connection",
                    format!("the connections of {lost_nodes:?} were removed during the refresh"),
                )));
            }
            if !carried_over_ips.is_empty() {
                new_slots.populate_ips(carried_over_ips);
            }
            let reconnecting =
                std::mem::take(&mut write_guard.refresh_conn_state.refresh_address_in_progress);
            // A lost node left to its task that has neither a connection to install nor a task any
            // more (the task connected and ended, and its connection was then removed or closed) is
            // dialed by a new reconnect task once the topology is installed, as the refresh would
            // have dialed it had it not been lost. A removed connection is not put back.
            let orphaned: HashSet<ClusterAddress> = lost_nodes
                .iter()
                .filter(|addr| {
                    !new_connections.0.contains_key(addr.as_str())
                        && !reconnecting.contains_key(addr.as_str())
                })
                .map(|addr| ClusterAddress::ReadyToDial(addr.clone()))
                .collect();
            new_slots.carry_over_ips_from(&write_guard.slot_map);
            let read_from_replicas =
                inner.get_cluster_param(|params| params.read_from_replicas.clone());
            write_guard.container = ConnectionsContainer::new(
                new_slots,
                new_connections,
                read_from_replicas,
                topology_hash,
            );
            write_guard.adopt_reconnect_tasks(reconnecting);

            // Notify the PubSub synchronizer about the new topology (using same lock)
            // Since handle_topology_refresh is sync, no other task can benefit from us
            // holding a read lock instead - hence, we continue with the write lock.
            if let Some(sync) = &inner.glide_connection_options.pubsub_synchronizer {
                sync.handle_topology_refresh(&write_guard.slot_map);
            }

            log_info_lazy!(
                "slot_refresh",
                format!(
                    "ConnectionsContainer replaced: old_topology_hash={:?}, new_topology_hash={:?}",
                    old_topology_hash, topology_hash
                )
            );
            orphaned
        };
        if !orphaned.is_empty() {
            log_info_lazy!(
                "cluster",
                format!(
                    "refresh_slots: reconnecting lost nodes left with no connection: {orphaned:?}"
                )
            );
            Self::trigger_refresh_connection_tasks(
                inner,
                orphaned,
                RefreshConnectionType::AllConnections,
                ExistingConnection::Ignore,
            )
            .await;
        }
        Ok(())
    }

    /// Handles MOVED errors by updating the client's slot and node mappings based on the new primary's role:
    ///
    /// 1. **No Change**: If the new primary is already the current slot owner, no updates are needed.
    /// 2. **Failover**: If the new primary is a replica within the same shard (indicating a failover),
    ///    the slot ownership is updated by promoting the replica to the primary in the existing shard addresses.
    /// 3. **Slot Migration**: If the new primary is an existing primary in another shard, this indicates a slot migration,
    ///    and the slot mapping is updated to point to the new shard addresses.
    /// 4. **Replica Moved to a Different Shard**: If the new primary is a replica in a different shard, it can be due to:
    ///    - The replica became the primary of its shard after a failover, with new slots migrated to it.
    ///    - The replica has moved to a different shard as the primary.
    ///      Since further information is unknown, the replica is removed from its original shard and added as the primary of a new shard.
    /// 5. **New Node**: If the new primary is unknown, it is added as a new node in a new shard, possibly indicating scale-out.
    ///
    /// # Arguments
    /// * `inner` - Shared reference to InnerCore containing connection and slot state.
    /// * `slot` - The slot number reported as moved.
    /// * `new_primary` - The address of the node now responsible for the slot.
    ///
    /// # Returns
    /// * `RedisResult<()>` indicating success or failure in updating slot mappings.
    async fn update_upon_moved_error(
        inner: Arc<InnerCore<C>>,
        slot: u16,
        new_primary: Arc<String>,
    ) -> RedisResult<()> {
        // No slot exists past SLOT_SIZE - 1, and the slot map and cluster SCAN assume none
        // does, so leave the map unchanged.
        if slot >= crate::cluster_topology::SLOT_SIZE {
            log_warn_rate_limited!(
                "moved_error",
                10,
                format!("Ignoring MOVED for slot {slot} to {new_primary}: no such slot")
            );
            return Ok(());
        }
        let curr_shard_addrs = inner.conn_lock.read().slot_map.shard_addrs_for_slot(slot);
        // let curr_shard_addrs = connections_container.slot_map.shard_addrs_for_slot(slot);
        // Check if the new primary is part of the current shard and update if required
        if let Some(curr_shard_addrs) = curr_shard_addrs {
            match curr_shard_addrs.attempt_shard_role_update(new_primary.clone()) {
                // Scenario 1: No changes needed as the new primary is already the current slot owner.
                // Scenario 2: Failover occurred and the new primary was promoted from a replica.
                ShardUpdateResult::AlreadyPrimary => {
                    log_info_rate_limited!("moved_error", 10, format!(
                        "Scenario 1 (No Change): slot={}, new_primary={} is already the current slot owner",
                        slot, new_primary));
                    return Ok(());
                }
                ShardUpdateResult::Promoted => {
                    log_info_rate_limited!("moved_error", 10, format!(
                        "Scenario 2 (Failover): slot={}, new_primary={} promoted from replica within same shard",
                        slot, new_primary));
                    return Ok(());
                }
                // The node was not found in this shard, proceed with further scenarios.
                ShardUpdateResult::NodeNotFound => {}
            }
        }

        // Scenario 3 & 4: Check if the new primary exists in other shards

        let mut wlock_conn_container = inner.conn_lock.write();
        let mut nodes_iter = wlock_conn_container.slot_map_nodes();
        for (node_addr, (ip_addr, shard_addrs_arc)) in &mut nodes_iter {
            if node_addr == new_primary {
                let is_existing_primary = shard_addrs_arc.primary().eq(&new_primary);
                if is_existing_primary {
                    // Scenario 3: Slot Migration - The new primary is an existing primary in another shard
                    // Update the associated addresses for `slot` to `shard_addrs`.
                    log_info_rate_limited!("moved_error", 10, format!(
                        "Scenario 3 (Slot Migration): slot={}, new_primary={} is an existing primary in another shard",
                        slot, new_primary));
                    drop(nodes_iter);
                    return wlock_conn_container
                        .slot_map
                        .update_slot_range(slot, shard_addrs_arc.clone());
                } else {
                    // Scenario 4: The MOVED error redirects to `new_primary` which is known as a replica in a shard that doesn’t own `slot`.
                    // Remove the replica from its existing shard and treat it as a new node in a new shard.
                    log_info_rate_limited!("moved_error", 10, format!(
                        "Scenario 4 (Replica Moved to Different Shard): slot={}, new_primary={} was a replica in a different shard",
                        slot, new_primary));
                    shard_addrs_arc.remove_replica(new_primary.clone())?;
                    drop(nodes_iter);
                    return wlock_conn_container.slot_map.add_new_primary(
                        slot,
                        new_primary,
                        ip_addr,
                    );
                }
            }
        }

        drop(nodes_iter);
        // Scenario 5: New Node - The new primary is not present in the current slots map, add it as a primary of a new shard.
        log_info_rate_limited!("moved_error", 10, format!(
            "Scenario 5 (New Node): slot={}, new_primary={} is unknown, adding as new shard primary",
            slot, new_primary));
        wlock_conn_container
            .slot_map
            .add_new_primary(slot, new_primary, None)
    }

    async fn execute_on_multiple_nodes<'a>(
        cmd: &'a Arc<Cmd>,
        routing: &'a MultipleNodeRoutingInfo,
        core: Core<C>,
        response_policy: Option<ResponsePolicy>,
        fan_out_deadline: Option<std::time::Instant>,
    ) -> OperationResult {
        log_trace_lazy!("cluster", "execute_on_multiple_nodes");

        fn by_connection<C>(
            (address, conn): ConnectionAndAddress<ConnectionFuture<C>>,
        ) -> (String, InternalSingleNodeRouting<C>) {
            (
                address.clone(),
                InternalSingleNodeRouting::Connection { address, conn },
            )
        }

        // An `Ok` item is a target and the address its reply is keyed by. An `Err` item is the
        // address of a target with no connection.
        #[allow(clippy::type_complexity)]
        fn into_channels<C>(
            iterator: impl Iterator<
                Item = Result<(Arc<Cmd>, (String, InternalSingleNodeRouting<C>)), String>,
            >,
        ) -> (
            Vec<(Option<String>, Receiver<Result<Response, RedisError>>)>,
            Vec<Option<PendingRequest<C>>>,
        ) {
            iterator
                .map(|item| {
                    let (sender, receiver) = oneshot::channel();
                    match item {
                        Ok((cmd, (address, routing))) => (
                            (Some(address), receiver),
                            Some(PendingRequest {
                                retry: 0,
                                sender,
                                info: RequestInfo {
                                    cmd: CmdArg::Cmd {
                                        cmd,
                                        routing: routing.into(),
                                        fan_out_deadline: None,
                                    },
                                },
                            }),
                        ),
                        Err(address) => {
                            let _ = sender.send(Err((
                                ErrorKind::ConnectionNotFoundForRoute,
                                "Connection not found",
                            )
                                .into()));
                            ((Some(address), receiver), None)
                        }
                    }
                })
                .unzip()
        }
        let partial_results =
            cmd.allow_partial_results() && routing.allows_partial_results(response_policy);
        let (receivers, requests): (Vec<_>, Vec<_>);
        {
            let connections_container = core.conn_lock.read();
            if connections_container.is_empty() {
                return OperationResult::Err((
                    OperationTarget::FanOut,
                    (
                        ErrorKind::AllConnectionsUnavailable,
                        "No connections found for multi-node operation",
                    )
                        .into(),
                ));
            }

            (receivers, requests) = match routing {
                // Partial results also report the slot-map nodes that have no
                // connection, which the default path skips.
                MultipleNodeRoutingInfo::AllNodes | MultipleNodeRoutingInfo::AllMasters
                    if partial_results =>
                {
                    let primaries_only = matches!(routing, MultipleNodeRoutingInfo::AllMasters);
                    let (connections, unconnected) =
                        connections_container.connections_and_unconnected_nodes(primaries_only);
                    // With no node reachable, fail as the default path does, so
                    // the request refreshes slots and retries.
                    if connections.is_empty() {
                        return OperationResult::Err((
                            OperationTarget::FanOut,
                            no_fan_out_connections_error(),
                        ));
                    }
                    into_channels(
                        connections
                            .into_iter()
                            .map(|tuple| Ok((cmd.clone(), by_connection(tuple))))
                            .chain(unconnected.into_iter().map(Err)),
                    )
                }
                MultipleNodeRoutingInfo::AllNodes => into_channels(
                    connections_container
                        .all_node_connections()
                        .map(|tuple| Ok((cmd.clone(), by_connection(tuple)))),
                ),
                MultipleNodeRoutingInfo::AllMasters => into_channels(
                    connections_container
                        .all_primary_connections()
                        .map(|tuple| Ok((cmd.clone(), by_connection(tuple)))),
                ),
                MultipleNodeRoutingInfo::MultiSlot((slots, _)) => {
                    // multi_shard never emits an empty slots vec, so an empty
                    // one here is a caller bug, not a connectivity failure.
                    // Return a ClientError rather than the connection error
                    // aggregate_results gives when no node was reached.
                    if slots.is_empty() {
                        return OperationResult::Err((
                            OperationTarget::FanOut,
                            (
                                ErrorKind::ClientError,
                                "MultiSlot routing plan is empty; no routes to fan out to",
                            )
                                .into(),
                        ));
                    }
                    // Each sub-command is routed by its slot, as a single-key command is. When
                    // the slot has no connected owner, it waits for a reconnect to the owner
                    // that is in progress, then goes to a random node, whose MOVED reply updates
                    // the slot map without waiting for the throttled slot refresh (#7950).
                    // `aggregate_resolved_results` keys replies by node only with no response
                    // policy or a special one; such a reply is keyed by the slot's primary, even
                    // when a replica answers the part, or by an empty address when no node owns
                    // the slot.
                    let keyed_by_node = ResponsePolicy::keys_replies_by_node(response_policy);
                    into_channels(slots.iter().map(|(route, indices)| {
                        let address = if keyed_by_node {
                            connections_container
                                .address_for_route(route)
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        let mut new_cmd = crate::cluster_routing::command_for_multi_slot_indices(
                            cmd.as_ref(),
                            indices.iter(),
                        );
                        // A part holds the command's inflight slot too, so the slot is not
                        // released while a part is still in flight after the caller gave up.
                        if let Some(tracker) = cmd.inflight_tracker() {
                            new_cmd.set_inflight_tracker(tracker.clone());
                        }
                        Ok((
                            Arc::new(new_cmd),
                            (address, InternalSingleNodeRouting::SpecificNode(*route)),
                        ))
                    }))
                }
            };
        }
        // The sub-commands of a multi-slot command have already retried on their own, so the
        // command is not retried again, as a scan is not.
        let target = if matches!(routing, MultipleNodeRoutingInfo::MultiSlot(_)) {
            OperationTarget::FatalError
        } else {
            OperationTarget::FanOut
        };
        let mut sent = false;
        for request in requests.into_iter().flatten() {
            sent = true;
            let _ = core.pending_requests_tx.send(request);
        }
        if sent {
            // Mark the command as sent for watchdog diagnostics. A multi-slot
            // command's parts are commands of their own, so only this marks it.
            cmd.watchdog_phase
                .store(crate::cmd::PHASE_SENT, std::sync::atomic::Ordering::Release);
        }

        let result = if partial_results {
            let collected = Self::collect_partial_results(receivers, fan_out_deadline).await;
            if matches!(collected, Ok((_, true))) {
                // The node may have failed over, so ask for a throttled slot
                // refresh in the background. The command is not retried.
                let mut connections = core.conn_lock.write();
                if !connections.closed
                    && connections
                        .background_refresh
                        .as_ref()
                        .map_or(true, JoinHandle::is_finished)
                {
                    connections.background_refresh = Some(Self::spawn_refresh_slots_task(
                        core.clone(),
                        &RefreshPolicy::Throttable,
                    ));
                }
            }
            collected.map(|(value, _)| value)
        } else {
            Self::aggregate_results(receivers, routing, response_policy).await
        };
        result.map(Response::Single).map_err(|err| (target, err))
    }

    pub(crate) async fn try_cmd_request(
        cmd: Arc<Cmd>,
        routing: InternalRoutingInfo<C>,
        fan_out_deadline: Option<std::time::Instant>,
        core: Core<C>,
    ) -> OperationResult {
        let routing = match routing {
            InternalRoutingInfo::MultiNode((multi_node_routing, response_policy)) => {
                return Self::execute_on_multiple_nodes(
                    &cmd,
                    &multi_node_routing,
                    core,
                    response_policy,
                    fan_out_deadline,
                )
                .await;
            }

            InternalRoutingInfo::SingleNode(routing) => routing,
        };
        log_trace_lazy!("cluster", "route request to single node");

        let asking = routing.requires_asking();
        let asking_in_same_write = asking && C::sends_asking_with_command();
        let (address, mut conn) = Self::get_connection(routing, core, Some(cmd.clone()))
            .await
            .map_err(|err| (OperationTarget::NotFound, err))?;
        if asking && !asking_in_same_write {
            // A connection that has not opted in gets `ASKING` as a request of its own.
            let _ = conn.req_packed_command(&crate::cmd::cmd("ASKING")).await;
        }
        if let Some(span) = cmd.span() {
            set_routed_node_on_span(&span, &address);
        }

        // Mark command as sent for watchdog diagnostics
        cmd.watchdog_phase
            .store(crate::cmd::PHASE_SENT, std::sync::atomic::Ordering::Release);

        let result = if asking_in_same_write {
            // Pack `ASKING` before the command, in the same write: a separate `ASKING` can be
            // consumed by another request on this shared connection, and the node then
            // answers the command with MOVED back to the slot's owner. The copy keeps the
            // command's timeout, blocking and fencing flags.
            let mut asking_cmd = Cmd::clone(&cmd);
            asking_cmd.set_asking(true);
            conn.req_packed_command(&asking_cmd).await
        } else {
            conn.req_packed_command(&cmd).await
        };
        result
            .map(Response::Single)
            .map_err(|err| (address.into(), err))
    }

    async fn try_pipeline_request(
        pipeline: Arc<crate::Pipeline>,
        offset: usize,
        count: usize,
        conn: impl Future<Output = RedisResult<(String, C)>>,
    ) -> OperationResult {
        log_trace_lazy!("cluster", "try_pipeline_request");
        let (address, mut conn) = conn.await.map_err(|err| (OperationTarget::NotFound, err))?;
        if let Some(span) = pipeline.span() {
            set_routed_node_on_span(&span, &address);
        }

        // Mark diagnostic handles on pipeline commands as sent
        for cmd in pipeline.cmd_iter() {
            cmd.watchdog_phase
                .store(crate::cmd::PHASE_SENT, std::sync::atomic::Ordering::Release);
        }

        conn.req_packed_commands(&pipeline, offset, count, None)
            .await
            .map(Response::Multiple)
            .map_err(|err| (OperationTarget::Node { address }, err))
    }

    async fn try_request(info: RequestInfo<C>, core: Core<C>) -> OperationResult {
        match info.cmd {
            CmdArg::Cmd {
                cmd,
                routing,
                fan_out_deadline,
            } => Self::try_cmd_request(cmd, routing, fan_out_deadline, core).await,
            CmdArg::Pipeline {
                pipeline,
                offset,
                count,
                route,
                sub_pipeline,
                pipeline_retry_strategy,
            } => {
                if pipeline.is_atomic() || sub_pipeline {
                    let asking = route
                        .as_ref()
                        .is_some_and(InternalSingleNodeRouting::requires_asking);
                    // Only an atomic pipeline gets `ASKING` in the same write (before `MULTI`), as
                    // single commands do; the connection discards its reply, so `offset` stays
                    // as it is. In a non-atomic sub-pipeline it would cover only the first
                    // command, so that keeps the standalone `ASKING`.
                    let asking_in_same_write =
                        asking && pipeline.is_atomic() && C::sends_asking_with_command();
                    let pipeline = if asking_in_same_write {
                        Arc::new(pipeline.with_asking())
                    } else {
                        pipeline
                    };
                    let connection = Self::get_connection(
                        route.unwrap_or(InternalSingleNodeRouting::Random),
                        core,
                        Self::cursor_cmd_in(&pipeline),
                    );
                    Self::try_pipeline_request(pipeline, offset, count, async move {
                        let (address, mut conn) = connection.await?;
                        if asking && !asking_in_same_write {
                            // A connection that has not opted in gets `ASKING` as a request
                            // of its own.
                            let _ = conn.req_packed_command(&crate::cmd::cmd("ASKING")).await;
                        }
                        Ok((address, conn))
                    })
                    .await
                } else {
                    // The pipeline is not atomic and not already splitted, we need to split it into sub-pipelines and send them separately.
                    Self::handle_non_atomic_pipeline_request(
                        pipeline,
                        core,
                        0,
                        pipeline_retry_strategy,
                        route,
                    )
                    .await
                }
            }
            CmdArg::ClusterScan {
                cluster_scan_args, ..
            } => {
                let core = core;
                let scan_result = cluster_scan(core, cluster_scan_args).await;
                match scan_result {
                    Ok((scan_state_ref, values)) => {
                        Ok(Response::ClusterScanResult(scan_state_ref, values))
                    }
                    // `try_scan` already retried with the client's `retries`, so don't retry
                    // again here.
                    Err(err) => Err((OperationTarget::FatalError, err)),
                }
            }
            CmdArg::OperationRequest(operation_request) => match operation_request {
                Operation::UpdateConnectionPassword(password) => {
                    core.set_cluster_param(|params| params.password = password);
                    Ok(Response::Single(Value::Okay))
                }
                Operation::UpdateConnectionDatabase(database_id) => {
                    core.set_cluster_param(|params| params.database_id = database_id);
                    Ok(Response::Single(Value::Okay))
                }
                Operation::UpdateConnectionClientName(client_name) => {
                    core.set_cluster_param(|params| params.client_name = client_name);
                    Ok(Response::Single(Value::Okay))
                }
                Operation::UpdateConnectionUsername(username) => {
                    core.set_cluster_param(|params| params.username = username);
                    Ok(Response::Single(Value::Okay))
                }
                Operation::UpdateConnectionProtocol(protocol) => {
                    core.set_cluster_param(|params| params.protocol = protocol);
                    Ok(Response::Single(Value::Okay))
                }
                Operation::GetUsername => {
                    let username = match core.get_cluster_param(|params| params.username.clone()) {
                        Some(username) => Value::SimpleString(username),
                        None => Value::Nil,
                    };
                    Ok(Response::Single(username))
                }
            },
        }
    }

    /// Handles the execution of a non-atomic pipeline request by splitting it into sub-pipelines and sending them to the appropriate cluster nodes.
    ///
    /// This function distributes the commands in the pipeline across the cluster nodes based on routing information, collects the responses,
    /// and aggregates them if necessary according to the specified response policies.
    async fn handle_non_atomic_pipeline_request(
        pipeline: Arc<crate::Pipeline>,
        core: Core<C>,
        retry: u32,
        pipeline_retry_strategy: PipelineRetryStrategy,
        route: Option<InternalSingleNodeRouting<C>>,
    ) -> OperationResult {
        // Distribute pipeline commands across cluster nodes based on routing information.
        // Returns:
        // - pipelines_by_node: Map of node addresses to their pipeline contexts
        // - response_policies: Map of routing info and response aggregation policies for multi-node commands (by command's index).
        let (pipelines_by_node, mut response_policies) =
            map_pipeline_to_nodes(&pipeline, core.clone(), route).await?;

        // Send the requests to each node and collect the responses
        // Returns a tuple containing:
        // - A vector of results for each sub-pipeline execution.
        // - A vector of (address, indices, ignore) tuples indicating where each response should be placed, or if the response should be ignored (e.g. ASKING command).
        let (responses, addresses_and_indices) = collect_and_send_pending_requests(
            pipelines_by_node,
            core.clone(),
            retry,
            pipeline_retry_strategy,
        )
        .await;

        // Process the responses and update the pipeline_responses, retrying the commands if needed.
        let pipeline_responses = process_and_retry_pipeline_responses(
            responses,
            addresses_and_indices,
            &pipeline,
            core,
            &mut response_policies,
            pipeline_retry_strategy,
        )
        .await?;

        // Process response policies after all tasks are complete and aggregate the relevant commands.
        Ok(Response::Multiple(
            Self::aggregate_pipeline_multi_node_commands(pipeline_responses, response_policies)
                .await,
        ))
    }

    /// Aggregates pipeline responses for multi-node commands and produces a final vector of responses.
    ///
    /// Pipeline commands with multi-node routing info, will be splitted into multiple pipelines, therefore, after executing each pipeline and storing the results in `pipeline_responses`,
    /// the multi-node commands will contain more than one response (one for each sub-pipeline that contained the command). This responses must be aggregated into a single response, based on the proper response policy.
    ///
    /// This function processes the provided `response_policies`, which  is a sorted (by command index) vector containing, for each multi-node command:
    /// - The index of the command in the pipeline.
    /// - The routing information (`MultipleNodeRoutingInfo`) for that command.
    /// - An optional `ResponsePolicy` specifying how to aggregate the responses (e.g., sum, all succeeded).
    ///
    /// For each command:
    /// - If a response policy exists for that command, the function aggregates the multiple responses
    ///   (collected from the sub-pipelines) into a single response using the provided routing info and response policy.
    /// - If no response policy is provided, the function simply takes the last response (which is a single response, removing its node address).
    ///
    /// The aggregated result replaces the multiple responses for each command, ensuring that every entry in
    /// the final output vector corresponds to a single, aggregated response for the original pipeline command.
    ///
    /// # Arguments
    ///
    /// * `pipeline_responses` - A vector of vectors, where each inner vector holds tuples of
    ///   `(Value, String)`, representing the responses from the sub-pipelines along with their node addresses.
    /// * `response_policies` - A `ResponsePoliciesMap` containing:
    ///     - An entry of the index of the command in the pipeline with multi-node routing information.
    ///     - The routing information (`MultipleNodeRoutingInfo`) for the command.
    ///     - An optional `ResponsePolicy` that dictates how the responses should be aggregated.
    ///
    /// # Returns
    ///
    /// * `Vec<Value>` - A vector of aggregated responses, one for each command in the original pipeline.
    ///
    /// # Example
    /// ```rust,compile_fail
    /// // Example pipeline responses for multi-node commands:
    /// let mut pipeline_responses = vec![
    ///     vec![(Value::Int(1), "node1".to_string()), (Value::Int(2), "node2".to_string()), (Value::Int(3), "node3".to_string())], // represents `DBSIZE command split across nodes
    ///     vec![(Value::Int(3), "node3".to_string())],
    ///     vec![(Value::SimpleString("PONG".to_string()), "node1".to_string()), (Value::SimpleString("PONG".to_string()), "node2".to_string()), (Value::SimpleString("PONG".to_string()), "node3".to_string())], // represents `PING` command split across nodes
    /// ];
    ///
    /// let response_policies = HashMap::from([
    ///     (0, (MultipleNodeRoutingInfo::AllNodes, Some(ResponsePolicy::Aggregate(AggregateOp::Sum)))),
    ///     (2, (MultipleNodeRoutingInfo::AllNodes, Some(ResponsePolicy::AllSucceeded))),
    /// ]);
    ///
    /// // Aggregation of responses
    /// let final_responses = aggregate_pipeline_multi_node_commands(pipeline_responses, response_policies).await.unwrap();
    ///
    /// // After aggregation, each command has a single aggregated response:
    /// assert_eq!(final_responses[0], Value::Int(6)); // Sum of 1+2+3
    /// assert_eq!(final_responses[1], Value::Int(3));
    /// assert_eq!(final_responses[2], Value::SimpleString("PONG".to_string()));
    /// ```
    async fn aggregate_pipeline_multi_node_commands(
        pipeline_responses: PipelineResponses,
        response_policies: ResponsePoliciesMap,
    ) -> Vec<Value> {
        let mut final_responses = Vec::with_capacity(pipeline_responses.len());

        for (index, mut responses) in pipeline_responses.into_iter().enumerate() {
            // If the first policy in the sorted vector matches the current command index, use it.
            if let Some(&(ref routing_info, response_policy)) = response_policies.get(&index) {
                let aggregated_response = match Self::aggregate_resolved_results(
                    responses,
                    routing_info,
                    response_policy,
                ) {
                    Ok(value) => value,
                    Err(err) => Value::ServerError(err.into()),
                };

                final_responses.push(aggregated_response);
            } else {
                // If there's no policy for this index, use the first response if available.
                if responses.len() == 1 {
                    final_responses.push(responses.pop().unwrap().1);
                } else {
                    final_responses.push(Value::ServerError(ServerError::ExtensionError {
                        code: "PipelineResponseError".to_string(),
                        detail: Some(format!(
                            "Expected exactly one response for command {}, got {}",
                            index,
                            responses.len(),
                        )),
                    }));
                }
            }
        }

        final_responses
    }

    /// The first cursor command of `pipeline`. A pipeline reaches `get_connection` without a
    /// command, so this lets it keep a cursor command off the random-node fallback.
    pub(crate) fn cursor_cmd_in(pipeline: &crate::Pipeline) -> Option<Arc<Cmd>> {
        pipeline
            .cmd_iter()
            .find(|cmd| cmd.arg_idx(0).is_some_and(is_cursor_cmd))
            .cloned()
    }

    pub(crate) async fn get_connection(
        routing: InternalSingleNodeRouting<C>,
        core: Core<C>,
        cmd: Option<Arc<Cmd>>,
    ) -> RedisResult<(String, C)> {
        let conn_check = match routing {
            InternalSingleNodeRouting::Redirect {
                redirect: Redirect::Moved(moved_addr),
                ..
            } => core
                .conn_lock
                .read()
                .connection_for_address(moved_addr.as_str())
                .map_or(
                    ConnectionCheck::OnlyAddress(moved_addr),
                    ConnectionCheck::Found,
                ),
            InternalSingleNodeRouting::Redirect {
                redirect: Redirect::Ask(ask_addr, _),
                ..
            } => core
                .conn_lock
                .read()
                .connection_for_address(ask_addr.as_str())
                .map_or(
                    ConnectionCheck::OnlyAddress(ask_addr),
                    ConnectionCheck::Found,
                ),
            InternalSingleNodeRouting::SpecificNode(route) => {
                // Step 1: Attempt to get the connection directly using the route.
                let conn_check = {
                    let conn_lock = core.conn_lock.read();
                    conn_lock
                        .connection_for_route(&route)
                        .map(ConnectionCheck::Found)
                };

                if let Some(conn_check) = conn_check {
                    conn_check
                } else {
                    // Step 2: Handle cases where no connection is found for the route.
                    // - For key-based commands, attempt redirection to a random node,
                    //   hopefully to be redirected afterwards by a MOVED error.
                    // - For non-key-based commands, avoid attempting redirection to a random node
                    //   as it wouldn't result in MOVED hints and can lead to unwanted results
                    //   (e.g., sending management command to a different node than the user asked for); instead, raise the error.
                    let routable_cmd = cmd.and_then(|cmd| Routable::command(&*cmd));
                    let not_found = || -> RedisError {
                        (
                            ErrorKind::ConnectionNotFoundForRoute,
                            "Requested connection not found for route",
                            format!("{route:?}"),
                        )
                            .into()
                    };
                    // Cursor commands wait for a pending reconnect like key commands. `SCAN` has
                    // no key, but it still must not go to a random node.
                    if routable_cmd.as_deref().is_some_and(|cmd| {
                        !RoutingInfo::is_key_routing_command(cmd) && !is_cursor_cmd(cmd)
                    }) {
                        return Err(not_found());
                    }

                    log_debug_lazy!(
                        "cluster",
                        format!(
                            "SpecificNode: No connection found for route `{route:?}`.
                        Checking for reconnect tasks before redirecting to a random node."
                        )
                    );

                    // Step 3: Wait for any in-progress reconnect tasks for this route.
                    // The node may be missing while its connection is being refreshed, e.g. replaced
                    // after a circular MOVED or during topology reconnection. Register for each
                    // notification under the same read guard as the lookup, so that no refresh-state
                    // transition or superseding task can fire the notifier in between. Keep waiting
                    // while a refresh for the route is still in progress across supersessions.
                    let conn_option = loop {
                        let refreshed = {
                            let conn_lock = core.conn_lock.read();
                            if let Some(found) = conn_lock.connection_for_route(&route) {
                                break Some(found);
                            }
                            conn_lock
                                .notifier_for_route(&route)
                                .map(|notifier| notifier.notified_owned())
                        };
                        match refreshed {
                            Some(refreshed) => {
                                log_debug_lazy!(
                                    "cluster",
                                    format!("SpecificNode: Waiting on reconnect notifier for route `{route:?}`.")
                                );
                                refreshed.await;
                                log_debug_lazy!(
                                    "cluster",
                                    format!("SpecificNode: Finished waiting on notifier for route `{route:?}`. Retrying connection lookup.")
                                );
                            }
                            None => break None,
                        }
                    };

                    if let Some(found) = conn_option {
                        ConnectionCheck::Found(found)
                    } else if routable_cmd.as_deref().is_some_and(is_cursor_cmd) {
                        // A random node may be a READONLY replica, which would answer with a
                        // cursor it did not issue. Failing refreshes the slot map instead.
                        return Err(not_found());
                    } else {
                        log_debug_lazy!(
                            "cluster",
                            format!("SpecificNode: No active reconnect task for route `{route:?}`. Proceeding to random node.")
                        );
                        ConnectionCheck::RandomConnection
                    }
                }
            }
            InternalSingleNodeRouting::Random => ConnectionCheck::RandomConnection,
            InternalSingleNodeRouting::Connection { address, conn } => {
                return Ok((address, conn.await));
            }
            InternalSingleNodeRouting::ByAddress(address) => {
                // The node may be missing while its connection is being refreshed, e.g. replaced
                // after a circular MOVED. Wait for the refresh rather than failing the request,
                // and keep waiting if a newer refresh supersedes it. Register for each
                // notification under the same read guard as the lookup, so that no refresh-state
                // write can fire the notifier in between.
                let conn_option = loop {
                    let refreshed = {
                        let conn_lock = core.conn_lock.read();
                        if let Some(found) = conn_lock.connection_for_address(&address) {
                            break Some(found);
                        }
                        conn_lock
                            .notifier_for_address(&address)
                            .map(|notifier| notifier.notified_owned())
                    };
                    match refreshed {
                        Some(refreshed) => refreshed.await,
                        None => break None,
                    }
                };
                if let Some((address, conn)) = conn_option {
                    return Ok((address, conn.await));
                } else {
                    return Err((
                        ErrorKind::ConnectionNotFoundForRoute,
                        "Requested connection not found",
                        address,
                    )
                        .into());
                }
            }
        };

        let (address, conn) = match conn_check {
            ConnectionCheck::Found((address, connection)) => (address, connection.await),
            ConnectionCheck::OnlyAddress(address) => {
                log_warn_rate_limited!("moved_error", 10, format!(
                    "MOVED target address {} not found in current connection map, triggering refresh",
                    address));
                // Trigger refresh task and get the single notifier
                let mut notifiers = Self::trigger_refresh_connection_tasks(
                    core.clone(),
                    HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
                    RefreshConnectionType::AllConnections,
                    ExistingConnection::Ignore,
                )
                .await;

                // Extract the single notifier (if any)
                if let Some(refresh_notifier) = notifiers.pop() {
                    log_debug_lazy!(
                        "cluster",
                        format!(
                            "get_connection: Waiting on the refresh notifier for address: {}",
                            address
                        )
                    );
                    // Wait for the refresh task to notify that it's done reconnecting (or transitioning).
                    refresh_notifier.await;
                    log_debug_lazy!(
                        "cluster",
                        format!(
                            "get_connection: After waiting on the refresh notifier for address: {}",
                            address
                        )
                    );
                } else {
                    log_debug_lazy!(
                        "cluster",
                        format!(
                            "get_connection: No notifier to wait on for address: {}",
                            address
                        )
                    );
                }

                // Try fetching the connection after the notifier resolves
                let conn_option = core.conn_lock.read().connection_for_address(&address);

                if let Some((address, conn)) = conn_option {
                    log_debug_lazy!(
                        "cluster",
                        format!("get_connection: Connection found for address: {}", address)
                    );
                    (address, conn.await)
                } else {
                    return Err((
                        ErrorKind::ConnectionNotFoundForRoute,
                        "Requested connection not found",
                        address,
                    )
                        .into());
                }
            }
            ConnectionCheck::RandomConnection => {
                let random_conn = core
                    .conn_lock
                    .read()
                    .random_connections(1, ConnectionType::User);
                let (random_address, random_conn_future) =
                    match random_conn.and_then(|conn_iter| conn_iter.into_iter().next()) {
                        Some((address, future)) => (address, future),
                        None => {
                            return Err(RedisError::from((
                                ErrorKind::AllConnectionsUnavailable,
                                "No random connection found",
                            )));
                        }
                    };

                (random_address, random_conn_future.await)
            }
        };

        Ok((address, conn))
    }

    /// Switch to `ConnectionState::Recover` and stop the caller-task fast path, so requests
    /// reach the event loop (and its recovery queue) until recovery ends. The fast path opens
    /// again in `poll_flush`, after the requests buffered during recovery have been polled.
    fn enter_recovery(&mut self, recover_future: RecoverFuture) {
        self.inner.close_fast_path();
        self.state = ConnectionState::Recover(recover_future);
    }

    /// Buffer incoming requests into the recovery queue while recovery is in progress.
    /// This covers both fast reconnect and slot refresh (the `Reconnect` and
    /// `RefreshingSlots` states); the `ReconnectToInitialNodes` state fails fast instead.
    /// Requests beyond the queue cap are immediately failed to provide bounded memory usage.
    /// The cap is configured via `recovery_requests_queue_size` in `ClusterParams` (default 1000).
    fn buffer_pending_requests_to_recovery_queue(&mut self) {
        let cap = self
            .inner
            .get_cluster_param(|p| p.recovery_requests_queue_size)
            .unwrap_or(DEFAULT_RECOVERY_REQUESTS_QUEUE_SIZE) as usize;

        let mut rx_guard = self
            .inner
            .pending_requests_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Pre-emptively reclaim slots held by requests whose callers have already
        // given up (e.g. timed out), freeing space before we try to enqueue new ones.
        if self.recovery_queue.len() >= cap {
            self.recovery_queue
                .retain(|queued| !queued.sender.is_closed());
        }

        let mut overflow_count = 0usize;
        while let Ok(request) = rx_guard.try_recv() {
            if request.sender.is_closed() {
                continue; // caller already gave up (e.g. client-side timeout)
            }
            if self.recovery_queue.len() < cap {
                self.recovery_queue.push_back(request);
            } else {
                // Fail inline to avoid accumulating an unbounded overflow Vec.
                let _ = request.sender.send(Err(RedisError::from((
                    ErrorKind::ClientError,
                    "Connection in recovery",
                ))));
                overflow_count += 1;
            }
        }
        drop(rx_guard);

        if overflow_count > 0 {
            log_warn_rate_limited!(
                "cluster",
                5,
                format!(
                    "buffer_pending_requests_to_recovery_queue: recovery queue full (cap={}), \
                     failed {} overflow requests",
                    cap, overflow_count
                )
            );
        }
    }

    /// Drain the recovery queue into `in_flight_requests` now that recovery is complete.
    /// Requests are dispatched in FIFO order (the order they arrived while recovering).
    fn drain_recovery_queue_to_inflight(&mut self) {
        if self.recovery_queue.is_empty() {
            return;
        }
        let retry_params = self.inner.cluster_params.read().retry_params.clone();
        let count = self.recovery_queue.len();
        log_info_rate_limited!(
            "cluster",
            10,
            format!(
                "drain_recovery_queue_to_inflight: dispatching {} queued requests after recovery",
                count
            )
        );
        while let Some(request) = self.recovery_queue.pop_front() {
            if request.sender.is_closed() {
                continue; // caller gave up
            }
            let future = Self::try_request(request.info.clone(), self.inner.clone()).boxed();
            self.in_flight_requests.push(Request {
                retry_params: retry_params.clone(),
                request: Some(request),
                core: self.inner.clone(),
                future: RequestState::Future { future },
            });
        }
    }

    /// Fail all requests currently buffered in the recovery queue.
    /// Called when escalating from RefreshingSlots to ReconnectToInitialNodes
    /// so queued requests follow the documented fail-fast policy.
    fn fail_recovery_queue(&mut self) {
        let count = self.recovery_queue.len();
        if count > 0 {
            log_warn_rate_limited!(
                "cluster",
                5,
                format!(
                    "fail_recovery_queue: failing {} buffered requests on escalation to ReconnectToInitialNodes",
                    count
                )
            );
            fail_queued_senders(
                &mut self.recovery_queue,
                ErrorKind::ClientError,
                "Connection in recovery",
            );
        }
    }

    /// Fail all pending requests immediately with ClientError.
    /// Called when entering recovery to prevent requests from waiting for slow
    /// reconnection cycles (e.g., ReconnectToInitialNodes). Requests during
    /// `RefreshingSlots` are buffered into the recovery queue instead, so this
    /// runs only for the non-buffered states.
    fn fail_pending_requests(inner: &Core<C>) {
        let mut rx_guard = inner
            .pending_requests_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut requests = Vec::new();
        while let Ok(request) = rx_guard.try_recv() {
            requests.push(request);
        }
        drop(rx_guard);
        let count = requests.len();
        if count > 0 {
            log_warn_rate_limited!(
                "cluster",
                5,
                format!(
                    "fail_pending_requests: failing {} pending requests (Connection in recovery)",
                    count
                )
            );
        }
        for request in requests {
            let _ = request.sender.send(Err(RedisError::from((
                ErrorKind::ClientError,
                "Connection in recovery",
            ))));
        }
    }

    fn poll_recover(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), RedisError>> {
        log_trace_lazy!("cluster", "entered poll_recover");

        if let ConnectionState::Recover(recover_future) = &self.state {
            if self.inner.conn_lock.read().closed {
                recover_future.abort();
                fail_queued_senders(
                    &mut self.recovery_queue,
                    ErrorKind::ClientClosed,
                    "The client was closed",
                );
                self.state = ConnectionState::PollComplete;
                return Poll::Ready(Ok(()));
            }
        }

        let recover_future = match &mut self.state {
            ConnectionState::PollComplete => return Poll::Ready(Ok(())),
            ConnectionState::Recover(future) => future,
        };

        match recover_future {
            RecoverFuture::RefreshingSlots(handle) => {
                // Use poll() instead of now_or_never() to properly register the waker.
                // now_or_never() returns None without waking, causing poll_flush to busy-spin.
                match Pin::new(handle).poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Ok(Ok(()))) => {
                        // Task succeeded
                        log_info_rate_limited!(
                            "slot_refresh",
                            10,
                            "poll_recover: slot refresh completed successfully, recovery complete"
                        );
                        self.state = ConnectionState::PollComplete;
                        Poll::Ready(Ok(()))
                    }
                    Poll::Ready(Ok(Err(e))) => {
                        // Task completed but returned an engine error
                        log_trace_lazy!("cluster", format!("Slot refresh failed: {:?}", e));

                        if e.kind() == ErrorKind::AllConnectionsUnavailable {
                            // If all connections unavailable, try reconnect.
                            // Fail any requests buffered during RefreshingSlots: they must
                            // follow the fail-fast policy of ReconnectToInitialNodes.
                            self.fail_recovery_queue();
                            let inner = self.inner.clone();
                            let handle = tokio::spawn(async move {
                                ClusterConnInner::reconnect_to_initial_nodes(inner).await
                            });
                            self.enter_recovery(RecoverFuture::ReconnectToInitialNodes(handle));
                            Poll::Ready(Err(e))
                        } else {
                            // Retry refresh
                            let new_handle = Self::spawn_refresh_slots_task(
                                self.inner.clone(),
                                &RefreshPolicy::Throttable,
                            );
                            self.enter_recovery(RecoverFuture::RefreshingSlots(new_handle));
                            cx.waker().wake_by_ref(); // ensure we are polled again to check the new handle
                            Poll::Pending // stay in recovery, do NOT drain the queue yet
                        }
                    }
                    Poll::Ready(Err(join_err)) => {
                        if join_err.is_cancelled() {
                            // Task was intentionally aborted - don't treat as an error
                            log_trace_lazy!("cluster", "Slot refresh task was aborted");
                            self.state = ConnectionState::PollComplete;
                            Poll::Ready(Ok(()))
                        } else {
                            // Task panicked - try reconnecting to initial nodes as a recovery strategy
                            log_warn_lazy!("cluster", format!("Slot refresh task panicked: {:?} - attempting recovery by reconnecting to initial nodes", join_err));

                            // TODO - consider a gracefully closing of the client
                            // Since a panic indicates a bug in the refresh logic,
                            // it might be safer to close the client entirely
                            // Fail any requests buffered during RefreshingSlots: they must
                            // follow the fail-fast policy of ReconnectToInitialNodes.
                            self.fail_recovery_queue();
                            let inner = self.inner.clone();
                            let handle = tokio::spawn(async move {
                                ClusterConnInner::reconnect_to_initial_nodes(inner).await
                            });
                            self.enter_recovery(RecoverFuture::ReconnectToInitialNodes(handle));

                            // Report this critical error to clients
                            let err = RedisError::from((
                                ErrorKind::ClientError,
                                "Slot refresh task panicked",
                                format!("{join_err:?}"),
                            ));
                            Poll::Ready(Err(err))
                        }
                    }
                }
            }
            RecoverFuture::ReconnectToInitialNodes(ref mut handle) => {
                match Pin::new(handle).poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Ok(())) => {
                        log_trace_lazy!("cluster", "Reconnected to initial nodes");
                        self.state = ConnectionState::PollComplete;
                        Poll::Ready(Ok(()))
                    }
                    Poll::Ready(Err(join_err)) => {
                        if join_err.is_cancelled() {
                            log_trace_lazy!(
                                "cluster",
                                "Reconnect to initial nodes task was aborted"
                            );
                        } else {
                            log_warn_lazy!("cluster", format!("Reconnect to initial nodes task panicked: {:?} - marking recovery as complete", join_err));
                        }
                        self.state = ConnectionState::PollComplete;
                        Poll::Ready(Ok(()))
                    }
                }
            }
            RecoverFuture::Reconnect(ref mut handle) => match Pin::new(handle).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(())) => {
                    log_trace_lazy!("cluster", "Reconnected connections");
                    self.state = ConnectionState::PollComplete;
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(join_err)) => {
                    if join_err.is_cancelled() {
                        log_trace_lazy!("cluster", "Reconnect task was aborted");
                    } else {
                        log_warn_lazy!(
                            "cluster",
                            format!(
                                "Reconnect task panicked: {:?} - marking recovery as complete",
                                join_err
                            )
                        );
                    }
                    self.state = ConnectionState::PollComplete;
                    Poll::Ready(Ok(()))
                }
            },
        }
    }

    async fn handle_loading_error_and_retry(
        core: Core<C>,
        info: RequestInfo<C>,
        address: String,
        retry: u32,
        retry_params: RetryParams,
    ) -> OperationResult {
        Self::handle_loading_error(core.clone(), address, retry, retry_params).await;
        Self::try_request(info, core).await
    }

    async fn handle_loading_error(
        core: Core<C>,
        address: String,
        retry: u32,
        retry_params: RetryParams,
    ) {
        let is_primary = core.conn_lock.read().is_primary(&address);

        if !is_primary {
            // If the connection is a replica, remove the connection and retry.
            // The connection will be established again on the next call to refresh slots once the replica is no longer in loading state.
            core.conn_lock.read().remove_node(&address);
        } else {
            // If the connection is primary, just sleep and retry
            let sleep_duration = retry_params.wait_time_for_retry(retry);
            boxed_sleep(sleep_duration).await;
        }
    }

    fn poll_complete(&mut self, cx: &mut task::Context<'_>) -> Poll<PollFlushAction> {
        let retry_params = self.inner.cluster_params.read().retry_params.clone();
        let mut poll_flush_action = PollFlushAction::None;

        let mut pending_requests = Vec::new();
        let mut rx_guard = self
            .inner
            .pending_requests_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Drain with `try_recv`, which does not spend tokio's coop budget, so a burst is
        // never left in the channel. Then `poll_recv` on the empty channel makes sure that a
        // request queued while the in-flight requests are polled below (a multi-node command
        // or pipeline queues one per node) wakes the driver: it registers this task's waker,
        // or, if the coop budget is spent, schedules the task to run again.
        loop {
            while let Ok(request) = rx_guard.try_recv() {
                pending_requests.push(request);
            }
            match rx_guard.poll_recv(cx) {
                Poll::Ready(Some(request)) => pending_requests.push(request),
                _ => break,
            }
        }
        drop(rx_guard);

        for request in pending_requests.drain(..) {
            // Drop the request if none is waiting for a response to free up resources for
            // requests callers care about (load shedding). It will be ambiguous whether the
            // request actually goes through regardless.
            if request.sender.is_closed() {
                continue;
            }

            let future = Self::try_request(request.info.clone(), self.inner.clone()).boxed();
            self.in_flight_requests.push(Request {
                retry_params: retry_params.clone(),
                request: Some(request),
                core: self.inner.clone(),
                future: RequestState::Future { future },
            });
        }

        loop {
            let retry_params = retry_params.clone();
            let result = match Pin::new(&mut self.in_flight_requests).poll_next(cx) {
                Poll::Ready(Some(result)) => result,
                Poll::Ready(None) | Poll::Pending => break,
            };
            if let Some(request) = result.retried_request() {
                request.info.cmd.mark_waiting_to_retry();
            }
            match result {
                Next::Done => {}
                // A closed client retries nothing and starts no recovery. Checked only off the
                // success path; no writer holds `conn_lock` across an await, so this can't stall.
                next if self.inner.conn_lock.read().closed => Self::fail_closed(next),
                Next::Retry { request } => {
                    let future = Self::try_request(request.info.clone(), self.inner.clone());
                    self.in_flight_requests.push(Request {
                        retry_params: retry_params.clone(),
                        request: Some(request),
                        core: self.inner.clone(),
                        future: RequestState::Future {
                            future: Box::pin(future),
                        },
                    });
                }
                Next::RetryBusyLoadingError { request, address } => {
                    // TODO - do we also want to try and reconnect to replica if it is loading?
                    let future = Self::handle_loading_error_and_retry(
                        self.inner.clone(),
                        request.info.clone(),
                        address,
                        request.retry,
                        retry_params.clone(),
                    );
                    self.in_flight_requests.push(Request {
                        retry_params: retry_params.clone(),
                        request: Some(request),
                        core: self.inner.clone(),
                        future: RequestState::Future {
                            future: Box::pin(future),
                        },
                    });
                }
                Next::RefreshSlots {
                    request,
                    sleep_duration,
                    moved_redirect,
                } => {
                    // `poll_flush` enters recovery for this when the poll ends. Close the fast
                    // path now: this loop goes on polling other requests (a retry sent here can
                    // wait for its connection), and a caller whose command arrives meanwhile must
                    // meet that recovery's queue, as it would through the event loop.
                    self.inner.close_fast_path();
                    poll_flush_action =
                        poll_flush_action.change_state(PollFlushAction::RebuildSlots);
                    let future: Option<
                        RequestState<Pin<Box<dyn Future<Output = OperationResult> + Send>>>,
                    > = if let Some(moved_redirect) = moved_redirect {
                        Some(RequestState::UpdateMoved {
                            future: Box::pin(ClusterConnInner::update_upon_moved_error(
                                self.inner.clone(),
                                moved_redirect.slot,
                                moved_redirect.address.into(),
                            )),
                        })
                    } else if let Some(ref request) = request {
                        match sleep_duration {
                            Some(sleep_duration) => Some(RequestState::Sleep {
                                sleep: boxed_sleep(sleep_duration),
                            }),
                            None => Some(RequestState::Future {
                                future: Box::pin(Self::try_request(
                                    request.info.clone(),
                                    self.inner.clone(),
                                )),
                            }),
                        }
                    } else {
                        None
                    };
                    if let Some(future) = future {
                        self.in_flight_requests.push(Request {
                            retry_params,
                            request,
                            core: self.inner.clone(),
                            future,
                        });
                    }
                }
                Next::Reconnect {
                    request,
                    target,
                    mode,
                } => {
                    // As for `RefreshSlots`.
                    self.inner.close_fast_path();
                    poll_flush_action = poll_flush_action
                        .change_state(PollFlushAction::Reconnect(HashMap::from([(target, mode)])));
                    if let Some(request) = request {
                        let _ = self.inner.pending_requests_tx.send(request);
                    }
                }
                Next::ReconnectToInitialNodes { request } => {
                    // As for `RefreshSlots`.
                    self.inner.close_fast_path();
                    poll_flush_action = poll_flush_action
                        .change_state(PollFlushAction::ReconnectFromInitialConnections);
                    if let Some(request) = request {
                        let _ = self.inner.pending_requests_tx.send(request);
                    }
                }
            }
        }

        if matches!(poll_flush_action, PollFlushAction::None) {
            if self.in_flight_requests.is_empty() {
                Poll::Ready(poll_flush_action)
            } else {
                Poll::Pending
            }
        } else {
            Poll::Ready(poll_flush_action)
        }
    }

    fn fail_closed(next: Next<C>) {
        let request = match next {
            Next::Retry { request } | Next::RetryBusyLoadingError { request, .. } => Some(request),
            Next::Reconnect { request, .. }
            | Next::RefreshSlots { request, .. }
            | Next::ReconnectToInitialNodes { request } => request,
            Next::Done => None,
        };
        if let Some(request) = request {
            let _ = request.sender.send(Err(client_closed_error()));
        }
    }

    fn send_refresh_error(&mut self) {
        if self.refresh_error.is_some() {
            if let Some(mut request) = Pin::new(&mut self.in_flight_requests)
                .iter_pin_mut()
                .find(|request| request.request.is_some())
            {
                request
                    .as_mut()
                    .respond(Err(self.refresh_error.take().unwrap()));
            } else {
                let mut rx_guard = self
                    .inner
                    .pending_requests_rx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Ok(request) = rx_guard.try_recv() {
                    let _ = request.sender.send(Err(self.refresh_error.take().unwrap()));
                }
            }
        }
    }
}

/// Picks the connections to open to each initial node.
///
/// A seed host name that resolves to several addresses becomes one initial node per address, and
/// only the nodes found in the topology are kept. Those nodes get only a user connection, since a
/// management connection to a node that is then dropped would be wasted; `refresh_slots` adds the
/// management connection to each node it keeps. Any other seed is kept when it is in the topology,
/// so it gets both connections at once.
fn initial_node_connection_types(
    initial_nodes: &[(String, Option<SocketAddr>)],
) -> Vec<RefreshConnectionType> {
    let mut nodes_per_seed: HashMap<&str, usize> = HashMap::new();
    for (node_addr, _) in initial_nodes {
        *nodes_per_seed.entry(node_addr.as_str()).or_default() += 1;
    }
    initial_nodes
        .iter()
        .map(|(node_addr, _)| {
            if nodes_per_seed[node_addr.as_str()] > 1 {
                RefreshConnectionType::OnlyUserConnection
            } else {
                RefreshConnectionType::AllConnections
            }
        })
        .collect()
}

fn prepare_initial_connection_addresses(
    initial_nodes: Vec<(String, Option<SocketAddr>)>,
    resolver: Option<&dyn crate::types::AddressResolver>,
) -> Vec<(String, Option<SocketAddr>)> {
    let mut prepared = HashMap::new();
    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(initial_nodes.len());
    for (raw, socket) in initial_nodes {
        let ready = prepared
            .entry(raw.clone())
            .or_insert_with(|| ClusterAddress::Raw(raw.clone()).prepare(resolver))
            .clone();
        let changed = ready.as_str() != raw;
        let candidate = if changed {
            (ready.as_str().to_owned(), None)
        } else {
            (ready.as_str().to_owned(), socket)
        };
        if seen.insert(candidate.clone()) {
            result.push(candidate);
        }
    }
    result
}

enum PollFlushAction {
    None,
    RebuildSlots,
    Reconnect(HashMap<String, ReconnectMode>),
    ReconnectFromInitialConnections,
}

impl PollFlushAction {
    fn change_state(self, next_state: PollFlushAction) -> PollFlushAction {
        match (self, next_state) {
            (PollFlushAction::None, next_state) => next_state,
            (next_state, PollFlushAction::None) => next_state,
            (PollFlushAction::ReconnectFromInitialConnections, _)
            | (_, PollFlushAction::ReconnectFromInitialConnections) => {
                PollFlushAction::ReconnectFromInitialConnections
            }

            (PollFlushAction::RebuildSlots, _) | (_, PollFlushAction::RebuildSlots) => {
                PollFlushAction::RebuildSlots
            }

            (PollFlushAction::Reconnect(mut addrs), PollFlushAction::Reconnect(new_addrs)) => {
                for (address, mode) in new_addrs {
                    let merged = addrs.entry(address).or_insert(mode);
                    if mode == ReconnectMode::Replace {
                        *merged = mode;
                    }
                }
                Self::Reconnect(addrs)
            }
        }
    }
}

impl<C> Sink<Message<C>> for Disposable<ClusterConnInner<C>>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + Unpin + 'static,
{
    type Error = ();

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut task::Context) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, msg: Message<C>) -> Result<(), Self::Error> {
        let Message {
            cmd,
            sender,
            first_attempt_error,
        } = msg;

        let info = RequestInfo { cmd };
        let request = PendingRequest {
            retry: 0,
            sender,
            info,
        };

        match first_attempt_error {
            // The caller already made this request's first attempt on its own task (the fast
            // path in `ClusterConnection::route_on_fast_path`). The request joins
            // `in_flight_requests` with that attempt's result, which is where an attempt the
            // event loop had dispatched would be: `poll_complete` handles it with the normal
            // retry machinery, after any recovery in progress. It is not a new request, so the
            // recovery queue does not buffer, cap or fail it.
            Some(error) => {
                let retry_params = self.inner.cluster_params.read().retry_params.clone();
                let core = self.inner.clone();
                self.in_flight_requests.push(Request {
                    retry_params,
                    request: Some(request),
                    core,
                    future: RequestState::Future {
                        future: futures::future::ready(Err(error)).boxed(),
                    },
                });
            }
            None => {
                let _ = self.inner.pending_requests_tx.send(request);
            }
        }
        Ok(())
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context,
    ) -> Poll<Result<(), Self::Error>> {
        log_trace_lazy!("cluster", format!("poll_flush: {:?}", self.state));
        // Adaptive health snapshot: healthy=5min, recovery=10s
        static LAST_HEALTH_LOG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        self.send_refresh_error();

        match self.as_mut().poll_recover(cx) {
            Poll::Pending => {
                // Only `Recover` is pending, and every way into it closes the fast path.
                debug_assert!(self.inner.is_in_recovery());
                // Buffer during fast reconnects (circular MOVED) and slot refresh paths.
                // For ReconnectToInitialNodes, fail fast to preserve throughput.
                if matches!(
                    &self.state,
                    ConnectionState::Recover(RecoverFuture::Reconnect(_))
                        | ConnectionState::Recover(RecoverFuture::RefreshingSlots(_))
                ) {
                    self.buffer_pending_requests_to_recovery_queue();
                } else {
                    ClusterConnInner::fail_pending_requests(&self.inner);
                }
                return Poll::Pending;
            }
            Poll::Ready(Err(err)) => {
                // Same: only buffer during fast Reconnect or RefreshingSlots paths.
                if matches!(
                    &self.state,
                    ConnectionState::Recover(RecoverFuture::Reconnect(_))
                        | ConnectionState::Recover(RecoverFuture::RefreshingSlots(_))
                ) {
                    self.buffer_pending_requests_to_recovery_queue();
                } else {
                    ClusterConnInner::fail_pending_requests(&self.inner);
                }
                self.refresh_error = Some(err);
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {
                self.drain_recovery_queue_to_inflight();
            }
        }

        let mut flush_action = self.poll_complete(cx);
        // A `Next` handled just before the client was closed may still ask for a recovery.
        if matches!(&flush_action, Poll::Ready(action) if !matches!(action, PollFlushAction::None))
            && self.inner.conn_lock.read().closed
        {
            flush_action = if self.in_flight_requests.is_empty() {
                Poll::Ready(PollFlushAction::None)
            } else {
                Poll::Pending
            };
        }
        // Any recovery has ended and the poll above has polled the requests drained from the
        // recovery queue: open the caller-task fast path again, unless this flush is about to
        // enter recovery anew. Clearing only now, not when `poll_recover` leaves `Recover`, lets
        // the drained requests reach their connections first: `FuturesUnordered` polls each of
        // them once in that poll (tokio defers the wake of a task out of cooperative budget, so
        // running out does not end the poll early), and a request is written into its
        // connection's pipeline channel when first polled if the channel has room. If a channel
        // is full, a drained request polled after the budget ran out does not queue for room in
        // that poll, so a new fast-path request may get it first. The drained and new requests
        // come from different callers and are concurrent; nothing orders them beyond this.
        let entering_recovery = matches!(
            &flush_action,
            Poll::Ready(action) if !matches!(action, PollFlushAction::None)
        );
        if !entering_recovery && self.inner.is_in_recovery() {
            self.inner.in_recovery.store(false, Ordering::Relaxed);
        }
        match ready!(flush_action) {
            PollFlushAction::None => {
                // Adaptive health snapshot
                let now_secs = SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let last_health = LAST_HEALTH_LOG.load(Ordering::Relaxed);
                let in_recovery = matches!(self.state, ConnectionState::Recover(_));
                let interval = if in_recovery { 10 } else { 300 };
                if now_secs >= last_health + interval {
                    LAST_HEALTH_LOG.store(now_secs, Ordering::Relaxed);
                    let in_flight = self.in_flight_requests.len();
                    if in_recovery {
                        log_info_lazy!(
                            "cluster",
                            format!(
                                "poll_flush health (recovery): in_flight_requests={}",
                                in_flight
                            )
                        );
                    } else {
                        log_debug_lazy!(
                            "cluster",
                            format!(
                                "poll_flush health (healthy): in_flight_requests={}",
                                in_flight
                            )
                        );
                    }
                }
                Poll::Ready(Ok(()))
            }
            PollFlushAction::RebuildSlots => {
                let in_flight = self.in_flight_requests.len();
                log_info_rate_limited!(
                    "cluster",
                    10,
                    format!(
                        "poll_flush: transitioning to RebuildSlots, in_flight_requests={}",
                        in_flight
                    )
                );
                let task_handle = ClusterConnInner::spawn_refresh_slots_task(
                    self.inner.clone(),
                    &RefreshPolicy::Throttable,
                );
                self.enter_recovery(RecoverFuture::RefreshingSlots(task_handle));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            PollFlushAction::ReconnectFromInitialConnections => {
                let in_flight = self.in_flight_requests.len();
                log_info_rate_limited!("cluster", 10, format!(
                    "poll_flush: transitioning to ReconnectFromInitialConnections, in_flight_requests={}",
                    in_flight));
                let inner = self.inner.clone();
                let handle = tokio::spawn(async move {
                    ClusterConnInner::reconnect_to_initial_nodes(inner).await
                });
                self.enter_recovery(RecoverFuture::ReconnectToInitialNodes(handle));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            PollFlushAction::Reconnect(addresses) => {
                let in_flight = self.in_flight_requests.len();
                log_info_rate_limited!(
                    "cluster",
                    10,
                    format!(
                    "poll_flush: transitioning to Reconnect(addresses={:?}), in_flight_requests={}",
                    addresses, in_flight)
                );
                let mut addresses_by_mode = HashMap::<ReconnectMode, HashSet<_>>::new();
                for (address, mode) in addresses {
                    addresses_by_mode
                        .entry(mode)
                        .or_default()
                        .insert(ClusterAddress::ReadyToDial(address));
                }
                let inner = self.inner.clone();
                let handle = tokio::spawn(async move {
                    for (mode, addresses) in addresses_by_mode {
                        let (conn_type, existing_conn) = mode.refresh_args();
                        ClusterConnInner::trigger_refresh_connection_tasks(
                            inner.clone(),
                            addresses,
                            conn_type,
                            existing_conn,
                        )
                        .await;
                    }
                });
                self.enter_recovery(RecoverFuture::Reconnect(handle));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        _cx: &mut task::Context,
    ) -> Poll<Result<(), Self::Error>> {
        // A caller holds a handle while it waits, so once the last handle is gone a request in
        // flight is awaited by nobody, or only by another request nobody awaits (a batch waits for
        // its sub-requests). Close at once, skipping any reconnection attempts, as waiting for one
        // would keep every node's connection open until the server answers it.
        // Fail any requests buffered during recovery — we are closing, they won't be retried.
        for request in self.recovery_queue.drain(..) {
            let _ = request.sender.send(Err(RedisError::from((
                ErrorKind::ClientError,
                "Connection closed",
            ))));
        }
        Poll::Ready(Ok(()))
    }
}

/// Result of attempting to get connections from initial seed nodes.
struct InitialNodeConnectionsResult<C> {
    /// Successfully found connections with their addresses
    #[allow(clippy::type_complexity)]
    connections: Vec<(String, Shared<Pin<Box<dyn Future<Output = C> + Send>>>)>,
    /// Addresses that need connection refresh (exists in slot map but not in connection map)
    addresses_needing_refresh: HashSet<ClusterAddress>,
}

/// Returns connections found for randomly selected initial nodes, along with addresses
/// that needs to be refreshed.
///
/// # Lookup and Retry Logic
///
/// 1. **Resolve initial nodes**: Expand the configured initial nodes to their underlying addresses.
///    A single initial node may resolve to multiple addresses (e.g., DNS hostnames resolving to
///    multiple IP addresses).
/// 2. **Random selection**: Pick `num_of_nodes_to_query` random nodes from the resolved list
/// 3. **Connection lookup**: For each selected node, attempt to find an existing connection,
///    preferring a management connection when available.
///
/// ## Retry Mechanism
///
/// If **no connections** are found in the initial lookup (all selected nodes need refresh),
/// the function performs a single retry:
///
/// 1. Trigger connection refresh for all missing addresses
/// 2. Wait for refresh to complete (with `connection_timeout`)
/// 3. Retry the connection lookup for those addresses
///
/// # Returns
///
/// * `connections` - List of found connections (may be empty if all lookups failed)
/// * `addresses_needing_refresh` - Addresses that needs to be refreshed
async fn get_random_connections_from_initial_nodes<C>(
    inner: &Core<C>,
    num_of_nodes_to_query: usize,
) -> RedisResult<InitialNodeConnectionsResult<C>>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + 'static,
{
    if inner.initial_nodes.is_empty() {
        return Err(RedisError::from((
            ErrorKind::InvalidClientConfig,
            "Cannot refresh topology from initial nodes: no initial nodes configured",
        )));
    }

    // Resolve initial nodes and select random addresses for topology query.
    let selected_pairs = {
        let resolved =
            ClusterConnInner::<C>::try_to_expand_initial_nodes(&inner.initial_nodes).await;
        let mut rng = rand::rng();
        resolved
            .into_iter()
            .choose_multiple(&mut rng, num_of_nodes_to_query)
    };

    // Find existing connections for selected addresses
    let mut connections = Vec::with_capacity(selected_pairs.len());
    let mut addresses_needing_refresh = HashSet::new();

    for (original_addr, socket_addr) in selected_pairs {
        match lookup_management_connection(inner, &original_addr, socket_addr) {
            ConnectionLookupResult::Found(conn) => connections.push(conn),
            ConnectionLookupResult::NeedsConnectionRefresh(addr) => {
                addresses_needing_refresh.insert(addr);
            }
        }
    }

    // Only refresh and retry if we have no connections at all
    if connections.is_empty() && !addresses_needing_refresh.is_empty() {
        let connection_timeout = inner.get_cluster_param(|p| p.connection_timeout);
        let resolver = inner.get_cluster_param(|p| p.address_resolver.clone());
        let prepared_addresses: HashSet<ClusterAddress> = addresses_needing_refresh
            .iter()
            .map(|addr| {
                ClusterAddress::ReadyToDial(
                    addr.clone()
                        .prepare(resolver.as_deref())
                        .as_str()
                        .to_owned(),
                )
            })
            .collect();
        addresses_needing_refresh = prepared_addresses;

        // Wait for connection refresh to complete (with timeout)
        let _ = tokio::time::timeout(
            connection_timeout,
            ClusterConnInner::refresh_and_update_connections(
                inner.clone(),
                addresses_needing_refresh.clone(),
                RefreshConnectionType::AllConnections,
                ExistingConnection::HealthCheck,
            ),
        )
        .await;

        let mut still_need_refresh = HashSet::new();
        for addr in addresses_needing_refresh.drain() {
            if let ConnectionLookupResult::Found(conn) = lookup_management_connection(
                inner,
                match &addr {
                    ClusterAddress::Raw(a) | ClusterAddress::ReadyToDial(a) => a,
                },
                None,
            ) {
                connections.push(conn);
            } else {
                still_need_refresh.insert(addr);
            }
        }
        addresses_needing_refresh = still_need_refresh;
    }

    Ok(InitialNodeConnectionsResult {
        connections,
        addresses_needing_refresh,
    })
}

/// Result of attempting to find a connection for a node
#[allow(clippy::type_complexity)]
enum ConnectionLookupResult<C> {
    /// Connection found - returns the node address as stored in the connection map and the connection future
    Found((String, Shared<Pin<Box<dyn Future<Output = C> + Send>>>)),
    /// Connection not found - needs refresh for the given address
    NeedsConnectionRefresh(ClusterAddress),
}

/// Finds a management connection for a node or indicates it needs refresh.
/// Returns the management connection if available, otherwise falls back to user connection.
///
/// **Warning** ⚠️: This function may have O(n) time complexity. Where `n` is the number of nodes in the slot map.
///
/// # Arguments
///
/// * `original_addr` - The address as provided by the user, either as a hostname (DNS)
///   or as a direct IP address (e.g., `"cluster.example.com:6379"` or `"127.0.0.1:6379"`).
/// * `socket_addr` - The resolved socket address if DNS resolution succeeded, or `None`
///   if resolution failed.
///
/// # Lookup Logic
/// Resolves the node's canonical address from the slot map. The canonical address is how
/// the node is stored in the `slot_map`, which is our source of truth (e.g., `"my-cluster-001-001.xyz:6379"`).
/// The caller may provide `original_addr` as an IP, but the slot map may store the same node with its DNS name.
///
/// The address resolution follows these steps:
///
/// 1. **Direct match**: If `original_addr` exists in the slot map, it is treated as
///    the canonical address (O(1)).
/// 2. **IP-based match**: Otherwise, if `socket_addr` is available, attempt to find
///    a canonical address in the slot map that matches its IP (O(n)); the seed
///    socket port is intentionally ignored because topology resolution may rewrite it.
/// 3. **Default address selection**: If no canonical address is found in the slot map,
///    select an address to use for a potential new connection:
///    - With an address resolver, preserve `original_addr` so hostname-sensitive
///      resolution sees the configured seed and deduplicates socket candidates
///    - Without a resolver, prefer `socket_addr` if available
///    - Otherwise, use `original_addr` as-is
///
/// # Connection Lookup
/// After resolving the canonical address, the function attempts to retrieve a connection
/// for that address, preferring the management connection but falling back to the
/// user connection if the management connection is unavailable.
/// If not found, it indicates that a new connection needs to be established.
///
/// # Returns
/// * `Found` - Connection was found
/// * `NeedsConnectionRefresh` - Connection is missing and needs to be refreshed
fn lookup_management_connection<C>(
    inner: &Core<C>,
    original_addr: &str,
    socket_addr: Option<SocketAddr>,
) -> ConnectionLookupResult<C>
where
    C: ConnectionLike + Connect + Clone + Send + Sync + 'static,
{
    let original_addr_key = Arc::new(original_addr.to_string());

    let (canonical_addr, conn_opt) = {
        let conn_lock = inner.conn_lock.read();

        // Resolve canonical address using the lookup chain:
        let canonical_addr = if conn_lock
            .slot_map
            .nodes_map()
            .contains_key(&original_addr_key)
            || conn_lock.connection_for_address(original_addr).is_some()
        {
            // Step 1: Direct match
            Some(original_addr.to_string())
        } else {
            socket_addr
                // Step 2: IP-based match
                .and_then(|addr| {
                    conn_lock
                        .slot_map
                        .node_address_for_ip(addr.ip())
                        .map(|a| (*a).clone())
                })
        };

        // Look up management connection, fall back to user connection if not available
        let conn_opt = canonical_addr
            .as_deref()
            .and_then(|addr| conn_lock.management_connection_for_address(addr));
        (canonical_addr, conn_opt)
    };

    match conn_opt {
        Some(conn) => ConnectionLookupResult::Found(conn),
        None => ConnectionLookupResult::NeedsConnectionRefresh(match canonical_addr {
            Some(addr) => ClusterAddress::ReadyToDial(addr),
            None => {
                let resolver_configured = inner.get_cluster_param(|p| p.address_resolver.is_some());
                ClusterAddress::Raw(if resolver_configured {
                    original_addr.to_owned()
                } else {
                    socket_addr
                        .map(|addr| addr.to_string())
                        .unwrap_or_else(|| original_addr.to_owned())
                })
            }
        }),
    }
}
/// Result of querying random cluster nodes for topology calculation.
struct TopologyQueryResult {
    /// The calculated topology (slot map and hash), or an error if calculation failed
    topology_result: RedisResult<(SlotMap, TopologyHash)>,
    /// Optionally addresses of connections that failed during the query and need refresh
    failed_connections: Option<HashSet<ClusterAddress>>,
}

/// Queries random cluster nodes to calculate the current topology.
///
/// Selects up to `num_of_nodes_to_query` random nodes and queries them for their
/// view of the cluster topology. The results are aggregated to determine the
/// most common topology view.
///
/// When `trigger` is `SlotRefreshTrigger::RuntimeRefresh` and `refresh_topology_from_initial_nodes`
/// is enabled, connections are obtained from initial seed nodes rather than
/// existing cluster connections.
async fn calculate_topology_from_random_nodes<C>(
    inner: &Core<C>,
    num_of_nodes_to_query: usize,
    curr_retry: usize,
    trigger: SlotRefreshTrigger,
) -> TopologyQueryResult
where
    C: ConnectionLike + Connect + Clone + Send + Sync + 'static,
{
    let refresh_topology_from_initial_nodes =
        inner.get_cluster_param(|p| p.refresh_topology_from_initial_nodes);

    // During initial connection, use existing connections to avoid double DNS lookup
    let use_initial_nodes_lookup = refresh_topology_from_initial_nodes
        && !matches!(trigger, SlotRefreshTrigger::InitialConnection);

    log_info_lazy!("slot_refresh", format!(
        "calculate_topology_from_random_nodes: use_initial_nodes={}, num_to_query={}, trigger={:?}, retry={}",
        use_initial_nodes_lookup, num_of_nodes_to_query, trigger, curr_retry));

    // Get connections either from seed nodes or random existing connections.
    let (requested_nodes, mut failed_addresses) = if use_initial_nodes_lookup {
        match get_random_connections_from_initial_nodes(inner, num_of_nodes_to_query).await {
            Ok(InitialNodeConnectionsResult {
                connections,
                addresses_needing_refresh,
            }) => {
                if connections.is_empty() {
                    log_info_lazy!("slot_refresh",
                        "Initial nodes returned no connections, falling back to existing cluster connections");
                    if let Some(random_conns) = inner
                        .conn_lock
                        .read()
                        .random_connections(num_of_nodes_to_query, ConnectionType::PreferManagement)
                    {
                        (random_conns, addresses_needing_refresh)
                    } else {
                        (connections, addresses_needing_refresh)
                    }
                } else {
                    (connections, addresses_needing_refresh)
                }
            }
            Err(err) => {
                log_info_lazy!("slot_refresh",
                    format!("Initial nodes query failed ({}), falling back to existing cluster connections", err));
                if let Some(random_conns) = inner
                    .conn_lock
                    .read()
                    .random_connections(num_of_nodes_to_query, ConnectionType::PreferManagement)
                {
                    (random_conns, HashSet::new())
                } else {
                    return TopologyQueryResult {
                        topology_result: Err(err),
                        failed_connections: None,
                    };
                }
            }
        }
    } else if let Some(random_conns) = inner
        .conn_lock
        .read()
        .random_connections(num_of_nodes_to_query, ConnectionType::PreferManagement)
    {
        (random_conns, HashSet::new())
    } else {
        return TopologyQueryResult {
            topology_result: Err(RedisError::from((
                ErrorKind::AllConnectionsUnavailable,
                "No available connections to refresh slots from",
            ))),
            failed_connections: None,
        };
    };

    let topology_join_results =
        futures::future::join_all(requested_nodes.into_iter().map(|(addr, conn)| async move {
            let mut conn: C = conn.await;
            let res = conn.req_packed_command(&slot_cmd()).await;
            (addr, res)
        }))
        .await;

    // Add topology command failures (with unrecoverable errors) to the existing connection failures set.
    failed_addresses.extend(
        topology_join_results
            .iter()
            .filter_map(|(address, res)| match res {
                Err(err) if err.is_unrecoverable_error() => {
                    Some(ClusterAddress::ReadyToDial(address.clone()))
                }
                _ => None,
            }),
    );

    // Check for PermissionDenied errors (NOPERM) and return early if found
    // Note: NOPERM is an ACL error. ACL permissions are expected to be applied cluster wide.
    // If NOPERM is found it should be surfaced first, otherwise we continue.
    if let Some(noperm_err) = topology_join_results.iter().find_map(|(_, res)| {
        res.as_ref()
            .err()
            .filter(|err| err.kind() == ErrorKind::PermissionDenied)
    }) {
        return TopologyQueryResult {
            topology_result: Err(noperm_err.clone_mostly("")),
            failed_connections: Some(failed_addresses),
        };
    }

    // If all queried nodes failed and at least one returned AllConnectionsUnavailable,
    // propagate it as a permanent error. This ensures the caller (poll_recover) can
    // distinguish "no connections left" from a transient topology-parse failure and
    // take the appropriate escalation path (fail_recovery_queue + ReconnectToInitialNodes)
    // instead of endlessly retrying the slot refresh.
    let all_failed = topology_join_results.iter().all(|(_, res)| res.is_err());
    if all_failed {
        if let Some(all_conn_err) = topology_join_results.iter().find_map(|(_, res)| {
            res.as_ref()
                .err()
                .filter(|err| err.kind() == ErrorKind::AllConnectionsUnavailable)
        }) {
            return TopologyQueryResult {
                topology_result: Err(all_conn_err.clone_mostly("")),
                failed_connections: Some(failed_addresses),
            };
        }
    }

    let topology_values = topology_join_results.iter().filter_map(|(addr, res)| {
        res.as_ref()
            .ok()
            .and_then(|value| get_host_and_port_from_addr(addr).map(|(host, _)| (host, value)))
    });
    let tls_mode = inner.get_cluster_param(|params| params.tls);

    let read_from_replicas = inner.get_cluster_param(|params| params.read_from_replicas.clone());
    let address_resolver = inner.get_cluster_param(|params| params.address_resolver.clone());
    TopologyQueryResult {
        topology_result: calculate_topology(
            topology_values,
            curr_retry,
            tls_mode,
            num_of_nodes_to_query,
            read_from_replicas,
            address_resolver.as_ref().map(Arc::as_ref),
        ),
        failed_connections: Some(failed_addresses),
    }
}

impl<C> ConnectionLike for ClusterConnection<C>
where
    C: ConnectionLike + Send + Clone + Unpin + Sync + Connect + 'static,
{
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        let search_coordinator = self
            .inner_core
            .get_cluster_param(|params| params.search_coordinator);
        let routing = cluster_routing::RoutingInfo::for_routable_with_search_coordinator(
            cmd,
            search_coordinator,
        )
        .unwrap_or(cluster_routing::RoutingInfo::SingleNode(
            SingleNodeRoutingInfo::Random,
        ));
        self.route_command(cmd, routing).boxed()
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a crate::Pipeline,
        offset: usize,
        count: usize,
        pipeline_retry_strategy: Option<PipelineRetryStrategy>,
    ) -> RedisFuture<'a, Vec<Value>> {
        async move {
            let route = route_for_pipeline(pipeline)?;
            self.route_pipeline(
                pipeline,
                offset,
                count,
                route.map(|r| Some(r).into()),
                pipeline_retry_strategy,
            )
            .await
        }
        .boxed()
    }

    fn get_db(&self) -> i64 {
        0
    }

    fn is_closed(&self) -> bool {
        false
    }
}

/// Implements the process of connecting to a Redis server
/// and obtaining a connection handle.
pub trait Connect: Sized {
    /// Connect to a node.
    /// For TCP connections, returning a tuple of handle for command execution and the node's IP address.
    /// For UNIX connections, returning a tuple of handle for command execution and None.
    fn connect<'a, T>(
        info: T,
        response_timeout: Duration,
        connection_timeout: Duration,
        socket_addr: Option<SocketAddr>,
        glide_connection_options: GlideConnectionOptions,
    ) -> RedisFuture<'a, (Self, Option<IpAddr>)>
    where
        T: IntoConnectionInfo + Send + 'a;

    /// Whether the client may hand this connection a command that is to be sent after
    /// `ASKING` as one command, with `ASKING` packed in front of it in the same write.
    ///
    /// The node honours `ASKING` only for the next command it reads from the connection, so
    /// on a connection that other requests share, `ASKING` and the command must not be
    /// separate requests. A connection that returns `true` must write the command's packed
    /// bytes as they are (they start with `ASKING`) and discard the first reply, returning
    /// the command's own reply; [`MultiplexedConnection`] does both, and a wrapper that
    /// passes the command to it unchanged may return `true` as well. The default, `false`,
    /// keeps sending `ASKING` as a request of its own before the command.
    ///
    /// The contract is the same for atomic pipelines retried after ASK: the client sends
    /// `Pipeline::with_asking` (`ASKING` before `MULTI`, in the same write) with the same
    /// `offset` and `count` as without `ASKING`. The connection must write the pipeline's
    /// packed bytes as they are and discard the first reply (`ASKING`'s, also when it is an
    /// error) before it aggregates the pipeline's replies, as
    /// [`MultiplexedConnection::send_packed_commands`] does. Otherwise an `ASKING` error
    /// would be reported as the pipeline's, although the transaction may have run.
    fn sends_asking_with_command() -> bool {
        false
    }

    /// Closes the connection now, without waiting for replies in flight, so the server drops
    /// a command blocked on it. Used by [`ClusterConnection::kill`].
    fn kill(&self);
}

impl Connect for MultiplexedConnection {
    fn sends_asking_with_command() -> bool {
        true
    }

    fn kill(&self) {
        MultiplexedConnection::kill(self)
    }

    fn connect<'a, T>(
        info: T,
        response_timeout: Duration,
        connection_timeout: Duration,
        socket_addr: Option<SocketAddr>,
        glide_connection_options: GlideConnectionOptions,
    ) -> RedisFuture<'a, (MultiplexedConnection, Option<IpAddr>)>
    where
        T: IntoConnectionInfo + Send + 'a,
    {
        // The connect below is limited by `connection_timeout`; the dial needs it to space out
        // attempts to several addresses.
        let mut glide_connection_options = glide_connection_options;
        glide_connection_options.connection_timeout = Some(
            glide_connection_options
                .connection_timeout
                .map_or(connection_timeout, |timeout| {
                    timeout.min(connection_timeout)
                }),
        );
        async move {
            let connection_info = info.into_connection_info()?;
            let client = crate::Client::open(connection_info)?;

            match Runtime::locate() {
                #[cfg(feature = "tokio-comp")]
                rt @ Runtime::Tokio => {
                    rt.timeout(
                        connection_timeout,
                        client.get_multiplexed_async_connection_inner::<crate::aio::tokio::Tokio>(
                            response_timeout,
                            socket_addr,
                            glide_connection_options,
                        ),
                    )
                    .await?
                }
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod partial_results_tests {
    use super::{ClusterConnInner, Response};
    use crate::{aio::MultiplexedConnection, ErrorKind, RedisError, RedisResult, Value};
    use std::time::{Duration, Instant};
    use tokio::sync::oneshot;

    type Receivers = Vec<(Option<String>, oneshot::Receiver<RedisResult<Response>>)>;

    fn ready(
        address: &str,
        result: RedisResult<Value>,
    ) -> (Option<String>, oneshot::Receiver<RedisResult<Response>>) {
        let (sender, receiver) = oneshot::channel();
        let _ = sender.send(result.map(Response::Single));
        (Some(address.to_string()), receiver)
    }

    async fn collect_with_flag(
        receivers: Receivers,
        deadline: Option<Instant>,
    ) -> RedisResult<(Value, bool)> {
        ClusterConnInner::<MultiplexedConnection>::collect_partial_results(receivers, deadline)
            .await
    }

    async fn collect(receivers: Receivers, deadline: Option<Instant>) -> RedisResult<Value> {
        collect_with_flag(receivers, deadline)
            .await
            .map(|(value, _)| value)
    }

    fn entries(value: Value) -> Vec<(String, Value)> {
        let Value::Map(pairs) = value else {
            panic!("expected a map, got {value:?}");
        };
        pairs
            .into_iter()
            .map(|(k, v)| match k {
                Value::BulkString(k) => (String::from_utf8(k.to_vec()).unwrap(), v),
                other => panic!("unexpected key {other:?}"),
            })
            .collect()
    }

    fn error_of(value: &Value) -> RedisError {
        match value {
            Value::ServerError(err) => err.clone().into(),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn keeps_replies_and_errors_per_node() {
        let receivers = vec![
            ready("a:1", Ok(Value::BulkString(b"info a".to_vec().into()))),
            ready(
                "b:1",
                Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()),
            ),
        ];
        let entries = entries(collect(receivers, None).await.unwrap());

        assert_eq!(
            entries[0],
            ("a:1".into(), Value::BulkString(b"info a".to_vec().into()))
        );
        let b = error_of(&entries[1].1);
        assert!(b.is_timeout(), "timeout kind must survive: {b:?}");
    }

    #[tokio::test]
    async fn reports_unanswered_nodes_as_timed_out_at_the_deadline() {
        let (silent_sender, silent_receiver) = oneshot::channel();
        let receivers = vec![
            ready("a:1", Ok(Value::Okay)),
            (Some("b:1".to_string()), silent_receiver),
        ];
        let start = Instant::now();
        let entries = entries(
            collect(receivers, Some(start + Duration::from_millis(50)))
                .await
                .unwrap(),
        );

        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(entries[0], ("a:1".into(), Value::Okay));
        assert!(error_of(&entries[1].1).is_timeout());
        // Dropping the receiver is what stops the node's sub-request.
        assert!(silent_sender.is_closed());
    }

    #[tokio::test]
    async fn flags_only_nodes_the_client_could_not_reach() {
        let Value::ServerError(server) =
            crate::parse_redis_value(b"-NOPERM no permissions\r\n").unwrap()
        else {
            panic!("expected a server error");
        };
        let cases: Vec<(RedisResult<Value>, bool)> = vec![
            (
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into()),
                true,
            ),
            (
                Err((
                    ErrorKind::ConnectionNotFoundForRoute,
                    "Connection not found",
                )
                    .into()),
                true,
            ),
            (
                Err((ErrorKind::FatalSendError, "Connection dropped").into()),
                true,
            ),
            (
                Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()),
                false,
            ),
            (Err(server.into()), false),
            (Ok(Value::Okay), false),
        ];
        for (result, expected) in cases {
            let label = format!("{result:?}");
            let (_, any_unreachable) = collect_with_flag(vec![ready("a:1", result)], None)
                .await
                .unwrap();
            assert_eq!(any_unreachable, expected, "{label}");
        }
    }

    #[tokio::test]
    async fn connection_error_entries_keep_the_plain_error_kind() {
        let plain_errors: Vec<RedisError> = vec![
            std::io::Error::from(std::io::ErrorKind::ConnectionReset).into(),
            (
                ErrorKind::FatalReceiveError,
                "Failed to receive",
                "closed".into(),
            )
                .into(),
            (ErrorKind::FatalSendError, "Connection dropped").into(),
            (ErrorKind::ProtocolDesync, "Response synchronization lost").into(),
            (
                ErrorKind::ConnectionNotFoundForRoute,
                "Connection not found",
            )
                .into(),
        ];
        for plain in plain_errors {
            let class = |e: &RedisError| {
                (
                    e.kind(),
                    e.is_io_error(),
                    e.is_connection_dropped(),
                    e.is_unrecoverable_error(),
                    e.is_server_reply(),
                )
            };
            let expected = class(&plain);
            let entries = entries(collect(vec![ready("a:1", Err(plain))], None).await.unwrap());
            let entry = error_of(&entries[0].1);
            assert_eq!(class(&entry), expected, "{entry:?}");
        }
    }

    #[tokio::test]
    async fn dropped_sender_becomes_an_error_entry() {
        let (sender, receiver) = oneshot::channel::<RedisResult<Response>>();
        drop(sender);
        let entries = entries(
            collect(vec![(Some("a:1".into()), receiver)], None)
                .await
                .unwrap(),
        );
        assert!(error_of(&entries[0].1)
            .to_string()
            .contains("receiver was dropped"));
    }

    #[test]
    fn server_reply_coded_timeout_is_not_a_client_timeout() {
        let Value::ServerError(err) =
            crate::parse_redis_value(b"-Timeout limit was reached\r\n").unwrap()
        else {
            panic!("expected a server error");
        };
        let err: RedisError = err.into();
        assert!(!err.is_timeout(), "{err:?}");
        assert!(err.to_string().contains("Timeout"), "{err}");
    }

    #[tokio::test]
    async fn server_error_entry_has_the_plain_error_message() {
        let Value::ServerError(server) = crate::parse_redis_value(
            b"-NOPERM User rv has no permissions to run the 'info' command\r\n",
        )
        .unwrap() else {
            panic!("expected a server error");
        };
        let plain: RedisError = server.into();
        let expected = plain.to_string();
        let entries = entries(collect(vec![ready("a:1", Err(plain))], None).await.unwrap());
        let entry = error_of(&entries[0].1);
        assert_eq!(entry.to_string(), expected);
        assert_eq!(entry.kind(), ErrorKind::PermissionDenied);
    }
}

#[cfg(test)]
mod pipeline_routing_tests {
    use std::collections::HashMap;

    use futures::executor::block_on;

    use super::pipeline_routing::route_for_pipeline;
    use crate::{
        aio::MultiplexedConnection,
        cluster_async::{pipeline_routing::PipelineResponses, ClusterConnInner},
        cluster_routing::{
            AggregateOp, MultiSlotArgPattern, MultipleNodeRoutingInfo, ResponsePolicy, Route,
            SlotAddr,
        },
        cmd,
        types::{ServerError, ServerErrorKind},
        Value,
    };

    #[test]
    fn test_first_route_is_found() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();

        pipeline
            .add_command(cmd("FLUSHALL")) // route to all masters
            .get("foo") // route to slot 12182
            .add_command(cmd("EVAL")); // route randomly

        assert_eq!(
            route_for_pipeline(&pipeline),
            Ok(Some(Route::new(12182, SlotAddr::ReplicaOptional)))
        );
    }

    #[test]
    fn test_numerical_response_aggregation_logic() {
        let pipeline_responses: PipelineResponses = vec![
            vec![
                (Some("node1".to_string()), Value::Int(3)),
                (Some("node2".to_string()), Value::Int(7)),
                (Some("node3".to_string()), Value::Int(0)),
            ],
            vec![(
                Some("node3".to_string()),
                Value::BulkString(b"unchanged".to_vec().into()),
            )],
            vec![
                (Some("node1".to_string()), Value::Int(5)),
                (Some("node2".to_string()), Value::Int(11)),
            ],
        ];
        let response_policies = HashMap::from([
            (
                0,
                (
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(ResponsePolicy::Aggregate(AggregateOp::Sum)),
                ),
            ),
            (
                2,
                (
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::Aggregate(AggregateOp::Min)),
                ),
            ),
        ]);
        let responses = block_on(
            ClusterConnInner::<MultiplexedConnection>::aggregate_pipeline_multi_node_commands(
                pipeline_responses,
                response_policies,
            ),
        );

        // Command 0 should be aggregated to 3 + 7 + 0 = 10.
        // Command 1 should remain unchanged.
        assert_eq!(
            responses,
            vec![
                Value::Int(10),
                Value::BulkString(b"unchanged".to_vec().into()),
                Value::Int(5)
            ],
            "{responses:?}"
        );
    }

    #[test]
    fn test_combine_arrays_response_aggregation_logic() {
        let pipeline_responses: PipelineResponses = vec![
            vec![
                (Some("node1".to_string()), Value::Array(vec![Value::Int(1)])),
                (Some("node2".to_string()), Value::Array(vec![Value::Int(2)])),
            ],
            vec![
                (
                    Some("node2".to_string()),
                    Value::Array(vec![
                        Value::BulkString("key1".into()),
                        Value::BulkString("key3".into()),
                    ]),
                ),
                (
                    Some("node1".to_string()),
                    Value::Array(vec![
                        Value::BulkString("key2".into()),
                        Value::BulkString("key4".into()),
                    ]),
                ),
            ],
        ];
        let response_policies = HashMap::from([
            (
                0,
                (
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(ResponsePolicy::CombineArrays),
                ),
            ),
            (
                1,
                (
                    MultipleNodeRoutingInfo::MultiSlot((
                        vec![
                            (Route::new(1, SlotAddr::Master), vec![0, 2]),
                            (Route::new(2, SlotAddr::Master), vec![1, 3]),
                        ],
                        MultiSlotArgPattern::KeysOnly,
                    )),
                    Some(ResponsePolicy::CombineArrays),
                ),
            ),
        ]);

        let responses = block_on(
            ClusterConnInner::<MultiplexedConnection>::aggregate_pipeline_multi_node_commands(
                pipeline_responses,
                response_policies,
            ),
        );

        let mut expected = Value::Array(vec![Value::Int(1), Value::Int(2)]);
        assert_eq!(
            responses[0], expected,
            "Expected combined array to include all elements"
        );
        expected = Value::Array(vec![
            Value::BulkString("key1".into()),
            Value::BulkString("key2".into()),
            Value::BulkString("key3".into()),
            Value::BulkString("key4".into()),
        ]);
        assert_eq!(
            responses[1], expected,
            "Expected combined array to include all elements"
        );
    }

    #[test]
    fn test_aggregate_pipeline_multi_node_commands_with_error_response() {
        let pipeline_responses: PipelineResponses = vec![
            vec![
                (Some("node1".to_string()), Value::Int(3)),
                (Some("node2".to_string()), Value::Int(7)),
                (
                    Some("node3".to_string()),
                    Value::ServerError(ServerError::KnownError {
                        kind: ServerErrorKind::Moved,
                        detail: Some("127.0.0.1".to_string()),
                    }),
                ),
            ],
            vec![(
                Some("node3".to_string()),
                Value::BulkString(b"unchanged".to_vec().into()),
            )],
        ];
        let mut response_policies = HashMap::new();
        response_policies.insert(
            0,
            (
                MultipleNodeRoutingInfo::AllNodes,
                Some(ResponsePolicy::CombineArrays),
            ),
        );

        let responses = block_on(
            ClusterConnInner::<MultiplexedConnection>::aggregate_pipeline_multi_node_commands(
                pipeline_responses,
                response_policies,
            ),
        );

        assert_eq!(
            responses,
            vec![
                Value::ServerError(ServerError::KnownError {
                    kind: ServerErrorKind::Moved,
                    detail: Some("An error was signalled by the server: 127.0.0.1".to_string()),
                }),
                Value::BulkString(b"unchanged".to_vec().into()),
            ]
        );
    }

    #[test]
    fn test_aggregate_pipeline_multi_node_commands_with_no_response_for_command() {
        let pipeline_responses: PipelineResponses =
            vec![vec![(Some("node1".to_string()), Value::Int(1))], vec![]];
        let response_policies = HashMap::new();

        let responses = block_on(
            ClusterConnInner::<MultiplexedConnection>::aggregate_pipeline_multi_node_commands(
                pipeline_responses,
                response_policies,
            ),
        );

        assert_eq!(
            responses,
            vec![
                Value::Int(1),
                Value::ServerError(ServerError::ExtensionError {
                    code: "PipelineResponseError".to_string(),
                    detail: Some("Expected exactly one response for command 1, got 0".to_string())
                })
            ]
        );
    }

    #[test]
    fn test_aggregate_pipeline_responses_with_multiple_responses_for_command() {
        let pipeline_responses: PipelineResponses = vec![
            vec![(Some("node1".to_string()), Value::Int(1))],
            vec![
                (Some("node2".to_string()), Value::Int(2)),
                (Some("node3".to_string()), Value::Int(3)),
            ],
        ];
        let response_policies = HashMap::new();

        let responses = block_on(
            ClusterConnInner::<MultiplexedConnection>::aggregate_pipeline_multi_node_commands(
                pipeline_responses,
                response_policies,
            ),
        );

        assert_eq!(
            responses,
            vec![
                Value::Int(1),
                Value::ServerError(ServerError::ExtensionError {
                    code: "PipelineResponseError".to_string(),
                    detail: Some("Expected exactly one response for command 1, got 2".to_string())
                })
            ]
        );
    }

    #[test]
    fn test_return_none_if_no_route_is_found() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();
        pipeline
            .add_command(cmd("FLUSHALL")) // route to all masters
            .add_command(cmd("EVAL")); // route randomly

        assert_eq!(route_for_pipeline(&pipeline), Ok(None));
    }

    #[test]
    fn test_prefer_primary_route_over_replica() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();
        pipeline
            .get("foo") // route to replica of slot 12182
            .add_command(cmd("FLUSHALL")) // route to all masters
            .add_command(cmd("EVAL")) // route randomly
            .cmd("CONFIG")
            .arg("GET")
            .arg("timeout") // unkeyed command
            .set("foo", "bar"); // route to primary of slot 12182

        assert_eq!(
            route_for_pipeline(&pipeline),
            Ok(Some(Route::new(12182, SlotAddr::Master)))
        );
    }

    #[test]
    fn test_raise_cross_slot_error_on_conflicting_slots() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();
        pipeline
            .add_command(cmd("FLUSHALL")) // route to all masters
            .set("baz", "bar") // route to slot 4813
            .get("foo"); // route to slot 12182

        assert_eq!(
            route_for_pipeline(&pipeline).unwrap_err().kind(),
            crate::ErrorKind::CrossSlot
        );
    }

    #[test]
    fn unkeyed_commands_dont_affect_route() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();
        pipeline
            .set("{foo}bar", "baz") // route to primary of slot 12182
            .cmd("CONFIG")
            .arg("GET")
            .arg("timeout") // unkeyed command
            .set("foo", "bar") // route to primary of slot 12182
            .cmd("DEBUG")
            .arg("PAUSE")
            .arg("100") // unkeyed command
            .cmd("ECHO")
            .arg("hello world"); // unkeyed command

        assert_eq!(
            route_for_pipeline(&pipeline),
            Ok(Some(Route::new(12182, SlotAddr::Master)))
        );
    }

    fn keyless_search_pipeline() -> crate::Pipeline {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();
        pipeline
            .set("{foo}bar", "baz")
            .cmd("FT.SEARCH")
            .arg("idx")
            .arg("*")
            .cmd("FT.AGGREGATE")
            .arg("idx")
            .arg("*")
            .cmd("FT.PROFILE")
            .arg("idx")
            .arg("SEARCH")
            .arg("QUERY")
            .arg("*");
        pipeline
    }

    #[test]
    fn search_queries_constrain_atomic_pipeline_route_by_index_slot() {
        assert_eq!(
            route_for_pipeline(&keyless_search_pipeline()),
            Err((
                crate::ErrorKind::CrossSlot,
                "Received crossed slots in pipeline"
            )
                .into())
        );
    }

    #[test]
    fn search_queries_alone_route_atomic_pipeline_by_index_slot() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.atomic();
        pipeline.cmd("FT.SEARCH").arg("{idx}a").arg("*");

        assert_eq!(
            route_for_pipeline(&pipeline),
            Ok(Some(Route::new(
                crate::cluster_topology::get_slot(b"{idx}a"),
                SlotAddr::ReplicaOptional
            )))
        );
    }

    // Regression for #6759. Neither path into the empty branch (a remove_node
    // race, or a slot map listing nodes the connection map lacks) is easy to
    // force in an integration test, so call aggregate_results with an empty
    // receivers vec directly and check it returns ConnectionNotFoundForRoute
    // with RetryMethod::Reconnect and a connectivity message.
    #[test]
    fn empty_receivers_is_retryable_connection_not_found() {
        use crate::{types::RetryMethod, ErrorKind};

        for routing in [
            MultipleNodeRoutingInfo::AllNodes,
            MultipleNodeRoutingInfo::AllMasters,
            MultipleNodeRoutingInfo::MultiSlot((
                vec![(Route::new(0, SlotAddr::Master), vec![1usize])],
                MultiSlotArgPattern::KeysOnly,
            )),
        ] {
            let err = block_on(
                ClusterConnInner::<MultiplexedConnection>::aggregate_results(
                    Vec::new(),
                    &routing,
                    None,
                ),
            )
            .expect_err("empty receivers must fail");

            assert_eq!(
                err.kind(),
                ErrorKind::ConnectionNotFoundForRoute,
                "kind mismatch for routing {routing:?}: err={err:?}",
            );
            assert_eq!(
                err.retry_method(),
                RetryMethod::Reconnect,
                "retry_method mismatch for routing {routing:?}: err={err:?}",
            );
            assert!(
                err.to_string()
                    .contains("No connections available for multi-node fan-out"),
                "message mismatch for routing {routing:?}: {err}",
            );
        }
    }
}

#[cfg(test)]
mod recovery_queue_tests {
    use super::{fail_queued_senders, CmdArg, Operation, PendingRequest, RequestInfo, Response};
    use crate::{aio::MultiplexedConnection, ErrorKind};
    use std::collections::VecDeque;
    use tokio::sync::oneshot;

    // A PendingRequest whose command needs no routing or live connection, so the
    // queue can be built in isolation. fail_queued_senders only touches `sender`.
    fn dummy_request() -> (
        PendingRequest<MultiplexedConnection>,
        oneshot::Receiver<crate::RedisResult<Response>>,
    ) {
        let (sender, receiver) = oneshot::channel();
        let request = PendingRequest {
            retry: 0,
            sender,
            info: RequestInfo {
                cmd: CmdArg::OperationRequest(Operation::GetUsername),
            },
        };
        (request, receiver)
    }

    // Locks in the drain behavior both escalation tests miss (PR #6770 review):
    // fail_queued_senders must fail every buffered request with a ClientError
    // carrying the given message and leave the queue empty. If the drain call is
    // ever removed or turned into a no-op, this fails deterministically.
    #[tokio::test]
    async fn fail_queued_senders_fails_all_with_client_error_and_empties() {
        let mut queue: VecDeque<PendingRequest<MultiplexedConnection>> = VecDeque::new();
        let mut receivers = Vec::new();
        for _ in 0..5 {
            let (req, rx) = dummy_request();
            queue.push_back(req);
            receivers.push(rx);
        }

        let failed =
            fail_queued_senders(&mut queue, ErrorKind::ClientError, "Connection in recovery");

        assert_eq!(failed, 5, "should report every buffered request as failed");
        assert!(queue.is_empty(), "queue must be drained");

        for rx in receivers {
            let result = rx.await.expect("sender should have sent, not dropped");
            let err = result.expect_err("buffered request must fail");
            assert_eq!(err.kind(), ErrorKind::ClientError);
            assert!(
                err.to_string().contains("Connection in recovery"),
                "unexpected message: {err}"
            );
        }
    }

    #[tokio::test]
    async fn fail_queued_senders_on_empty_queue_is_noop() {
        let mut queue: VecDeque<PendingRequest<MultiplexedConnection>> = VecDeque::new();
        let failed =
            fail_queued_senders(&mut queue, ErrorKind::ClientError, "Connection in recovery");
        assert_eq!(failed, 0);
        assert!(queue.is_empty());
    }
}

#[cfg(test)]
mod parse_node_address_tests {
    use super::parse_node_address;

    #[test]
    fn host_and_port() {
        assert_eq!(
            parse_node_address("127.0.0.1:6379"),
            Some(("127.0.0.1", 6379))
        );
    }

    #[test]
    fn hostname_and_port() {
        assert_eq!(
            parse_node_address("redis.example.com:6380"),
            Some(("redis.example.com", 6380))
        );
    }

    #[test]
    fn ipv6_and_port() {
        // rsplit_once splits on the last colon, giving the IPv6 prefix as host
        assert_eq!(parse_node_address("::1:6379"), Some(("::1", 6379)));
    }

    #[test]
    fn no_colon_returns_none() {
        assert_eq!(parse_node_address("localhost"), None);
    }

    #[test]
    fn invalid_port_returns_none() {
        assert_eq!(parse_node_address("host:notaport"), None);
    }

    #[test]
    fn empty_string_returns_none() {
        assert_eq!(parse_node_address(""), None);
    }

    #[test]
    fn port_only() {
        // ":6379" → host="", port=6379
        assert_eq!(parse_node_address(":6379"), Some(("", 6379)));
    }
}

#[cfg(test)]
mod is_circular_moved_redirect_tests {
    use super::is_circular_moved_redirect;

    // Identity resolver for simple tests (no address translation)
    fn identity_resolver(addr: &str) -> String {
        addr.to_string()
    }

    #[test]
    fn exact_match_is_circular() {
        assert!(is_circular_moved_redirect(
            Some(("127.0.0.1:6379", 5000)),
            "127.0.0.1:6379",
            identity_resolver
        ));
    }

    #[test]
    fn different_port_is_not_circular() {
        assert!(!is_circular_moved_redirect(
            Some(("127.0.0.1:6379", 5000)),
            "127.0.0.1:6380",
            identity_resolver
        ));
    }

    #[test]
    fn different_host_is_not_circular() {
        assert!(!is_circular_moved_redirect(
            Some(("10.0.0.1:6379", 5000)),
            "10.0.0.2:6379",
            identity_resolver
        ));
    }

    #[test]
    fn none_redirect_is_not_circular() {
        assert!(!is_circular_moved_redirect(
            None,
            "127.0.0.1:6379",
            identity_resolver
        ));
    }

    #[test]
    fn resolved_redirect_and_raw_current_should_detect_circular() {
        // Redirect targets are already resolved before this check. Only the
        // current raw IP should be reverse-mapped for comparison.
        fn current_address_resolver(addr: &str) -> String {
            if addr == "127.0.0.1:6379" {
                "localhost:6379".to_string()
            } else {
                "unexpected-second-resolution:6379".to_string()
            }
        }

        // The redirect is already final, while the current connection is still
        // keyed by its raw IP. Resolving the redirect again would change it.
        assert!(
            is_circular_moved_redirect(
                Some(("localhost:6379", 5000)),
                "127.0.0.1:6379",
                current_address_resolver
            ),
            "Should compare the final redirect with the resolved current address"
        );
    }

    #[test]
    fn ip_vs_hostname_without_resolver_does_not_detect() {
        // Without a proper resolver, IP vs hostname won't match
        // This demonstrates the limitation when no IP mapping is available
        assert!(
            !is_circular_moved_redirect(
                Some(("127.0.0.1:6379", 5000)),
                "localhost:6379",
                identity_resolver
            ),
            "Without resolver, IP vs hostname won't be detected as circular"
        );
    }
}

#[cfg(test)]
mod circular_moved_address_normalization_tests {
    use super::*;
    use crate::cluster_async::connections_container::{
        ClusterNode, ConnectionDetails, ConnectionsContainer, ConnectionsMap,
    };
    use crate::cluster_routing::Slot;
    use crate::cluster_slotmap::{ReadFromReplicaStrategy, SlotMap};
    use crate::types::AddressResolver;
    use futures::FutureExt;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    #[derive(Debug)]
    struct CurrentAddressResolver;

    impl AddressResolver for CurrentAddressResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            if host == "seed" {
                ("node1".to_owned(), port)
            } else {
                (host.to_owned(), port)
            }
        }
    }

    #[derive(Debug)]
    struct CountingResolver(AtomicUsize);

    impl AddressResolver for CountingResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            self.0.fetch_add(1, Ordering::SeqCst);
            (if host == "seed" { "node1" } else { host }.to_owned(), port)
        }
    }

    fn core_with_ip_mapping() -> Arc<InnerCore<crate::aio::MultiplexedConnection>> {
        let slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, "node1:6379".to_owned(), vec![])],
            HashMap::from([("node1:6379".to_owned(), "10.0.0.1".parse().unwrap())]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let (pending_requests_tx, pending_requests_rx) = mpsc::unbounded_channel();

        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                ConnectionsMap(DashMap::new()),
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(ClusterParams::default_for_test(None)),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: Vec::new(),
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    #[test]
    fn raw_current_address_is_normalized_before_circular_comparison() {
        let core = core_with_ip_mapping();

        assert!(core.is_circular_moved_redirect_prepared(
            Some(("node1:6379", 5000)),
            ReadyToDialAddress::new("10.0.0.1:6379".into())
        ));
    }

    #[test]
    fn raw_hostname_current_address_is_not_resolved_before_circular_comparison() {
        let core = core_with_ip_mapping();
        core.cluster_params.write().address_resolver = Some(Arc::new(CurrentAddressResolver));

        assert!(!core.is_circular_moved_redirect_prepared(
            Some(("node1:6379", 5000)),
            ReadyToDialAddress::new("seed:6379".into())
        ));
    }

    #[test]
    fn canonical_slot_map_current_address_is_not_resolved() {
        let core = core_with_ip_mapping();
        let resolver = Arc::new(CountingResolver(AtomicUsize::new(0)));
        core.cluster_params.write().address_resolver = Some(resolver.clone());

        assert!(core.is_circular_moved_redirect_prepared(
            Some(("node1:6379", 5000)),
            ReadyToDialAddress::new("node1:6379".into())
        ));
        assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn connection_map_only_current_address_is_not_resolved() {
        let core = core_with_ip_mapping();
        let resolver = Arc::new(CountingResolver(AtomicUsize::new(0)));
        core.cluster_params.write().address_resolver = Some(resolver.clone());
        let conn: ConnectionFuture<crate::aio::MultiplexedConnection> =
            async { panic!("connection must not be polled") }
                .boxed()
                .shared();
        core.conn_lock.write().connection_map().insert(
            "connection-only:6379".to_owned(),
            ClusterNode::new(
                ConnectionDetails {
                    conn,
                    ip: None,
                    az: None,
                },
                None,
            ),
        );

        assert!(core.is_circular_moved_redirect_prepared(
            Some(("connection-only:6379", 5000)),
            ReadyToDialAddress::new("connection-only:6379".into())
        ));
        assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reverse_lookup_matches_exact_ip_and_port() {
        let slot_map = SlotMap::new(
            vec![
                Slot::new(0, 8191, "node-a:6379".to_owned(), vec![]),
                Slot::new(8192, 16383, "node-b:6380".to_owned(), vec![]),
            ],
            HashMap::from([
                ("node-a:6379".to_owned(), "10.0.0.1".parse().unwrap()),
                ("node-b:6380".to_owned(), "10.0.0.1".parse().unwrap()),
            ]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let (tx, rx) =
            mpsc::unbounded_channel::<PendingRequest<crate::aio::MultiplexedConnection>>();
        let core = Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                ConnectionsMap(DashMap::new()),
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(ClusterParams::default_for_test(None)),
            pending_requests_tx: tx,
            pending_requests_rx: std::sync::Mutex::new(rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: Vec::new(),
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        });

        assert_eq!(
            core.reverse_lookup_address("10.0.0.1:6380").unwrap(),
            "node-b:6380"
        );
    }

    #[test]
    fn try_address_for_slot_declines_while_the_slot_map_is_write_locked() {
        let core = core_with_ip_mapping();
        let write_guard = core.conn_lock.write();
        let (started_tx, started_rx) = std_mpsc::channel();
        let (result_tx, result_rx) = std_mpsc::channel();
        let lookup_core = core.clone();
        let lookup_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx.send(lookup_core.try_address_for_slot(0)).unwrap();
        });

        started_rx.recv().unwrap();
        let locked_result = result_rx.recv_timeout(Duration::from_secs(2));
        drop(write_guard);
        lookup_thread.join().unwrap();
        assert_eq!(locked_result.unwrap(), Err(SlotMapLocked));
        assert_eq!(
            core.try_address_for_slot(0),
            Ok(Some("node1:6379".to_owned()))
        );
    }

    #[test]
    fn reverse_lookup_hostname_does_not_acquire_connection_read_lock() {
        let core = core_with_ip_mapping();
        let write_guard = core.conn_lock.write();
        let (started_tx, started_rx) = std_mpsc::channel();
        let (result_tx, result_rx) = std_mpsc::channel();
        let lookup_core = core.clone();
        let lookup_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(lookup_core.reverse_lookup_address("hostname:6379"))
                .unwrap();
        });

        started_rx.recv().unwrap();
        let lookup_result = result_rx.recv_timeout(Duration::from_secs(2));
        drop(write_guard);
        lookup_thread.join().unwrap();
        assert_eq!(lookup_result.unwrap(), None);
    }

    #[test]
    fn ready_redirect_is_not_resolved_again() {
        let core = core_with_ip_mapping();
        let resolver = Arc::new(CountingResolver(AtomicUsize::new(0)));
        core.cluster_params.write().address_resolver = Some(resolver.clone());

        assert!(!core.is_circular_moved_redirect_prepared(
            Some(("node1:6379", 5000)),
            ReadyToDialAddress::new("seed:6379".into())
        ));
        assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn prepared_ip_redirect_and_current_are_normalized_symmetrically() {
        let core = core_with_ip_mapping();
        let resolver = Arc::new(CountingResolver(AtomicUsize::new(0)));
        core.cluster_params.write().address_resolver = Some(resolver.clone());

        assert!(core.is_circular_moved_redirect_prepared(
            Some(("10.0.0.1:6379", 5000)),
            ReadyToDialAddress::new("10.0.0.1:6379".into())
        ));
        assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
pub(super) mod refresh_task_resolution_tests {
    use super::*;
    use crate::cluster::ClusterAddress;
    use crate::cluster_async::connections_container::{
        ClusterNode, ConnectionDetails, ConnectionsContainer, ConnectionsMap,
    };
    use crate::cluster_routing::Slot;
    use crate::cluster_slotmap::{ReadFromReplicaStrategy, SlotMap};
    use crate::types::AddressResolver;
    use crate::ConnectionAddr;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use tokio::sync::{Mutex as TokioMutex, Notify, Semaphore};

    #[test]
    fn refresh_deadline_does_not_overflow_without_a_connection_timeout() {
        let now = tokio::time::Instant::now();
        assert!(refresh_deadline(now, Duration::MAX) > now + Duration::from_secs(86400 * 365));
        assert_eq!(
            refresh_deadline(now, Duration::from_secs(1)),
            now + Duration::from_secs(1)
        );
    }

    /// `RecordingConnection::connect` to this port never finishes
    const HANGING_CONNECT_PORT: u16 = 7999;
    /// A `RecordingConnection` to this port fails every command
    const FAILING_COMMANDS_PORT: u16 = 7998;
    /// A `RecordingConnection` to this port never answers a command
    const HANGING_COMMANDS_PORT: u16 = 7997;
    static POISON_CONNECT_STARTED: Notify = Notify::const_new();
    static RELEASE_POISON_CONNECT: Semaphore = Semaphore::const_new(0);
    pub(super) static RESOLVER_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug)]
    struct CountingSeedResolver(AtomicUsize);

    impl AddressResolver for CountingSeedResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            self.0.fetch_add(1, Ordering::SeqCst);
            match port {
                6379 => (host.to_owned(), 6382),
                6382 => (host.to_owned(), 6383),
                _ => (host.to_owned(), port),
            }
        }
    }

    #[test]
    fn initial_seed_with_multiple_socket_candidates_is_prepared_once() {
        let resolver = CountingSeedResolver(AtomicUsize::new(0));
        let candidates = prepare_initial_connection_addresses(
            vec![
                (
                    "127.0.0.1:6379".to_owned(),
                    Some("127.0.0.1:6379".parse().unwrap()),
                ),
                (
                    "127.0.0.1:6379".to_owned(),
                    Some("127.0.0.2:6379".parse().unwrap()),
                ),
            ],
            Some(&resolver),
        );
        assert_eq!(candidates, vec![("127.0.0.1:6382".to_owned(), None)]);
        assert_eq!(resolver.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn only_seeds_with_several_addresses_get_user_only_connections() {
        let node = |addr: &str, socket: Option<&str>| {
            (
                addr.to_owned(),
                socket.map(|s| s.parse::<SocketAddr>().unwrap()),
            )
        };
        let types = initial_node_connection_types(&[
            node("localhost:6379", Some("[::1]:6379")),
            node("10.0.0.1:6379", Some("10.0.0.1:6379")),
            node("localhost:6379", Some("127.0.0.1:6379")),
            node("unresolved:6379", None),
        ]);
        assert_eq!(
            types,
            vec![
                RefreshConnectionType::OnlyUserConnection,
                RefreshConnectionType::AllConnections,
                RefreshConnectionType::OnlyUserConnection,
                RefreshConnectionType::AllConnections,
            ]
        );
    }
    // RecordingConnection uses process-wide gates because Connect has no test
    // context. Serialize the tests which exercise those gates and remove
    // permits left by a previous test before starting.
    static GATED_TEST_LOCK: TokioMutex<()> = TokioMutex::const_new(());
    static POST_CONNECT_GATE: Mutex<Option<Arc<PostConnectGate>>> = Mutex::new(None);

    struct PostConnectGate {
        core_id: usize,
        address: String,
        entered: Notify,
        generation: AtomicUsize,
        tail_generation: AtomicUsize,
        old_tail_finished: Notify,
        release_old: GateRelease,
        release_new: GateRelease,
    }

    struct GateRelease {
        released: Mutex<bool>,
        condvar: Condvar,
    }
    impl GateRelease {
        fn new() -> Self {
            Self {
                released: Mutex::new(false),
                condvar: Condvar::new(),
            }
        }
        fn wait(&self) {
            let mut released = self.released.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                released = self
                    .condvar
                    .wait(released)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        fn release(&self) {
            *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.condvar.notify_all();
        }
    }
    struct PostConnectGateRegistration(Arc<PostConnectGate>);
    impl Drop for PostConnectGateRegistration {
        fn drop(&mut self) {
            self.0.release_old.release();
            self.0.release_new.release();
            let mut current = POST_CONNECT_GATE.lock().unwrap_or_else(|e| e.into_inner());
            if current
                .as_ref()
                .is_some_and(|gate| Arc::ptr_eq(gate, &self.0))
            {
                *current = None;
            }
        }
    }

    pub(super) fn park_after_connect_for_test(core_id: usize, address: &str) {
        let gate = POST_CONNECT_GATE
            .lock()
            .expect("post-connect gate is healthy")
            .clone();
        let Some(gate) = gate else { return };
        if gate.core_id != core_id || gate.address != address {
            return;
        }
        let generation = gate.generation.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        if generation == 0 {
            gate.release_old.wait();
        } else {
            gate.release_new.wait();
        }
    }

    pub(super) fn signal_old_tail_finished_for_test(core_id: usize, address: &str) {
        let gate = POST_CONNECT_GATE
            .lock()
            .expect("post-connect gate is healthy")
            .clone();
        if let Some(gate) = gate {
            if gate.core_id != core_id || gate.address != address {
                return;
            }
            if gate.tail_generation.fetch_add(1, Ordering::SeqCst) == 0 {
                gate.old_tail_finished.notify_one();
            }
        }
    }

    async fn gated_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = GATED_TEST_LOCK.lock().await;
        while let Ok(permit) = RELEASE_POISON_CONNECT.try_acquire() {
            permit.forget();
        }
        guard
    }

    #[derive(Clone, Debug)]
    pub(crate) struct RecordingConnection {
        port: u16,
    }

    #[tokio::test]
    async fn initial_connection_key_is_prepared_for_circular_moved() {
        let resolver = Arc::new(CountingSeedResolver(AtomicUsize::new(0)));
        let mut params = ClusterParams::default_for_test(None);
        params.address_resolver = Some(resolver.clone());
        let initial = "redis://127.0.0.1:6379".into_connection_info().unwrap();

        let connection_map = ClusterConnInner::<RecordingConnection>::create_initial_connections(
            &[initial],
            &params,
            GlideConnectionOptions::default(),
        )
        .await
        .expect("initial connection should succeed");
        let current_address = connection_map
            .0
            .iter()
            .next()
            .expect("one initial connection")
            .key()
            .clone();
        assert_eq!(current_address, "127.0.0.1:6382");
        assert_eq!(resolver.0.load(Ordering::SeqCst), 1);

        let slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, "127.0.0.1:6382".to_owned(), vec![])],
            HashMap::from([("127.0.0.1:6382".to_owned(), "127.0.0.1".parse().unwrap())]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let (pending_requests_tx, pending_requests_rx) = mpsc::unbounded_channel();
        let core = Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                connection_map,
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(params),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: Vec::new(),
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        });
        resolver.0.store(0, Ordering::SeqCst);
        assert!(core.is_circular_moved_redirect_prepared(
            Some(("127.0.0.1:6382", 5000)),
            ReadyToDialAddress::new(current_address.clone())
        ));
        assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn initial_connection_map_key_uses_resolved_hostname_when_resolver_is_configured() {
        let resolver_calls = Arc::new(AtomicUsize::new(0));
        let resolver = Arc::new(CountingHostnameResolver(resolver_calls.clone()));
        let mut params = ClusterParams::default_for_test(None);
        params.address_resolver = Some(resolver);
        let initial = "redis://localhost:6379".into_connection_info().unwrap();

        let connection_map = ClusterConnInner::<RecordingConnection>::create_initial_connections(
            &[initial],
            &params,
            GlideConnectionOptions::default(),
        )
        .await
        .expect("initial connection should succeed");

        let keys: Vec<_> = connection_map
            .0
            .iter()
            .map(|node| node.key().clone())
            .collect();
        assert_eq!(keys, vec!["localhost:6379"]);
        assert_eq!(resolver_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn seed_with_several_addresses_gets_management_connection_when_kept() {
        let params = ClusterParams::default_for_test(None);
        let node = |addr: &str, socket: &str| (addr.to_owned(), Some(socket.parse().unwrap()));
        // `localhost:6379` resolved to two addresses, `10.0.0.1:6380` to itself.
        let connection_map =
            ClusterConnInner::<RecordingConnection>::connect_to_expanded_initial_nodes(
                vec![
                    node("localhost:6379", "[::1]:6379"),
                    node("localhost:6379", "127.0.0.1:6379"),
                    node("10.0.0.1:6380", "10.0.0.1:6380"),
                ],
                &params,
                GlideConnectionOptions::default(),
            )
            .await
            .expect("initial connection should succeed");

        // One node per address of `localhost`, with only a user connection; both connections
        // to the seed with a single address.
        let mut keys: Vec<_> = connection_map.0.iter().map(|e| e.key().clone()).collect();
        keys.sort();
        assert_eq!(keys, ["10.0.0.1:6380", "127.0.0.1:6379", "[::1]:6379"]);
        for entry in connection_map.0.iter() {
            let has_management = entry.value().management_connection.is_some();
            assert_eq!(
                has_management,
                entry.key() == "10.0.0.1:6380",
                "{}",
                entry.key()
            );
        }

        // `refresh_slots` refreshes each node it keeps with `AllConnections`, which adds the
        // missing management connection.
        let node = connection_map.0.get("127.0.0.1:6379").unwrap().clone();
        let node = get_or_create_conn(
            &ReadyToDialAddress::new("127.0.0.1:6379".to_owned()),
            Some(node),
            &params,
            RefreshConnectionType::AllConnections,
            GlideConnectionOptions::default(),
        )
        .await
        .expect("refresh should succeed");
        assert!(node.management_connection.is_some());
    }

    fn user_only_node(port: u16) -> ClusterNode<ConnectionFuture<RecordingConnection>> {
        let connection = ConnectionDetails {
            conn: async move { RecordingConnection { port } }.boxed().shared(),
            ip: None,
            az: None,
        };
        ClusterNode::new(connection, None)
    }

    #[tokio::test]
    async fn refresh_defers_a_missing_management_connection() {
        let params = ClusterParams::default_for_test(None);
        let addr = ReadyToDialAddress::new(format!("127.0.0.1:{HANGING_CONNECT_PORT}"));

        // Deferred, a node with a healthy user connection comes back as is, flagged for a
        // management connection check, without dialing; a dial to this port would never finish.
        let (node, needs_management) = get_or_create_conn_deferring_management(
            &addr,
            Some(user_only_node(HANGING_CONNECT_PORT)),
            &params,
            RefreshConnectionType::AllConnections,
            GlideConnectionOptions::default(),
            true,
        )
        .await
        .expect("a healthy user connection should be kept");
        assert!(needs_management);
        assert!(node.management_connection.is_none());

        // An unhealthy user connection is replaced at once, keeping the healthy management
        // connection.
        let user = ConnectionDetails {
            conn: async {
                RecordingConnection {
                    port: FAILING_COMMANDS_PORT,
                }
            }
            .boxed()
            .shared(),
            ip: None,
            az: None,
        };
        let management = ConnectionDetails {
            conn: async { RecordingConnection { port: 6379 } }
                .boxed()
                .shared(),
            ip: None,
            az: None,
        };
        let (node, needs_management) = get_or_create_conn_deferring_management(
            &ReadyToDialAddress::new("127.0.0.1:6379".to_owned()),
            Some(ClusterNode::new(user, Some(management))),
            &params,
            RefreshConnectionType::AllConnections,
            GlideConnectionOptions::default(),
            true,
        )
        .await
        .expect("the user connection should be replaced");
        assert!(!needs_management);
        assert_eq!(node.user_connection.conn.await.port, 6379);
        assert!(node.management_connection.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_management_connection_keeps_the_user_connection() {
        let params = ClusterParams::default_for_test(None);
        let addr = ReadyToDialAddress::new(format!("127.0.0.1:{HANGING_CONNECT_PORT}"));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);

        let node = refresh_management_connection_until(
            &addr,
            user_only_node(HANGING_CONNECT_PORT),
            &params,
            GlideConnectionOptions::default(),
            deadline,
        )
        .await;

        assert_eq!(tokio::time::Instant::now(), deadline);
        assert!(node.management_connection.is_none());
        assert_eq!(node.user_connection.conn.await.port, HANGING_CONNECT_PORT);
    }

    #[tokio::test]
    async fn management_connection_is_added_in_time() {
        let params = ClusterParams::default_for_test(None);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        let node = refresh_management_connection_until(
            &ReadyToDialAddress::new("127.0.0.1:6379".to_owned()),
            user_only_node(6379),
            &params,
            GlideConnectionOptions::default(),
            deadline,
        )
        .await;

        assert_eq!(node.management_connection.unwrap().conn.await.port, 6379);
        assert_eq!(node.user_connection.conn.await.port, 6379);
    }

    /// Refreshes `node`, kept under `127.0.0.1:7999`, where a new connection never finishes, the
    /// way `refresh_slots_inner` refreshes each node of the topology
    async fn refresh_node_at_hanging_address(
        node: ClusterNode<ConnectionFuture<RecordingConnection>>,
    ) -> ClusterNode<ConnectionFuture<RecordingConnection>> {
        refresh_node_at_hanging_address_within(node, Duration::from_millis(250)).await
    }

    async fn refresh_node_at_hanging_address_within(
        node: ClusterNode<ConnectionFuture<RecordingConnection>>,
        connection_timeout: Duration,
    ) -> ClusterNode<ConnectionFuture<RecordingConnection>> {
        let addr = format!("127.0.0.1:{HANGING_CONNECT_PORT}");
        let (pending_requests_tx, pending_requests_rx) =
            mpsc::unbounded_channel::<PendingRequest<RecordingConnection>>();
        let mut cluster_params = ClusterParams::default_for_test(None);
        cluster_params.connection_timeout = connection_timeout;
        let connection_map = ConnectionsMap(DashMap::new());
        connection_map.0.insert(addr.clone(), node);
        let core = Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                SlotMap::new(
                    vec![Slot::new(0, 16383, addr.clone(), vec![])],
                    HashMap::new(),
                    ReadFromReplicaStrategy::AlwaysFromPrimary,
                ),
                connection_map,
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(cluster_params.clone()),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: vec![],
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        });

        let start = tokio::time::Instant::now();
        let (refreshed_addr, result) =
            ClusterConnInner::<RecordingConnection>::refresh_node_connections(
                core,
                addr.clone(),
                cluster_params,
                GlideConnectionOptions::default(),
            )
            .await;
        assert_eq!(refreshed_addr, addr);
        assert!(start.elapsed() <= connection_timeout);
        result.expect("the healthy user connection should be kept")
    }

    fn node_with_management_port(
        management_port: u16,
    ) -> ClusterNode<ConnectionFuture<RecordingConnection>> {
        let connection = |port| ConnectionDetails {
            conn: async move { RecordingConnection { port } }.boxed().shared(),
            ip: None,
            az: None,
        };
        ClusterNode::new(connection(6379), Some(connection(management_port)))
    }

    #[tokio::test]
    async fn refresh_without_a_connection_timeout_keeps_a_healthy_node() {
        // An unset `connection_timeout` is `Duration::MAX`
        let node = tokio::time::timeout(
            Duration::from_secs(5),
            refresh_node_at_hanging_address_within(node_with_management_port(6379), Duration::MAX),
        )
        .await
        .expect("a healthy node needs no new connection");
        assert_eq!(node.management_connection.unwrap().conn.await.port, 6379);
        assert_eq!(node.user_connection.conn.await.port, 6379);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_keeps_user_connection_when_management_connection_is_slow() {
        // Missing, and the new one never connects
        let node = refresh_node_at_hanging_address(user_only_node(6379)).await;
        assert!(node.management_connection.is_none());
        assert_eq!(node.user_connection.conn.await.port, 6379);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_drops_an_unhealthy_management_connection_it_cannot_replace() {
        for management_port in [FAILING_COMMANDS_PORT, HANGING_COMMANDS_PORT] {
            let node =
                refresh_node_at_hanging_address(node_with_management_port(management_port)).await;
            assert!(node.management_connection.is_none(), "{management_port}");
            assert_eq!(node.user_connection.conn.await.port, 6379);
        }
    }

    /// Builds a core whose single topology node, `127.0.0.1:<port>`, is in the connection map
    /// with the given node.
    fn core_with_single_node(
        port: u16,
        node: ClusterNode<ConnectionFuture<RecordingConnection>>,
    ) -> Arc<InnerCore<RecordingConnection>> {
        let addr = format!("127.0.0.1:{port}");
        let (pending_requests_tx, pending_requests_rx) =
            mpsc::unbounded_channel::<PendingRequest<RecordingConnection>>();
        let connection_map = ConnectionsMap(DashMap::new());
        connection_map.0.insert(addr.clone(), node);
        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                SlotMap::new(
                    vec![Slot::new(0, 16383, addr, vec![])],
                    HashMap::new(),
                    ReadFromReplicaStrategy::AlwaysFromPrimary,
                ),
                connection_map,
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(ClusterParams::default_for_test(None)),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: vec![],
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Waits until the node at `addr` has a management connection, or fails the test.
    async fn wait_for_management_connection(
        core: &Arc<InnerCore<RecordingConnection>>,
        addr: &str,
    ) -> ClusterNode<ConnectionFuture<RecordingConnection>> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(node) = core.conn_lock.read().node_for_address(addr) {
                    if node.management_connection.is_some() {
                        break node;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the management connection should be added")
    }

    #[tokio::test]
    async fn connections_validation_adds_a_missing_management_connection() {
        let addr = "127.0.0.1:6379";
        // The user connection reports a sentinel port, distinct from the address, so a replacement
        // of the user connection (a dial to the address) would be visible as a port change.
        let core = core_with_single_node(6379, user_only_node(1234));

        // The node starts with only a user connection, so no other periodic check restores its
        // management connection while the topology is unchanged.
        assert!(core
            .conn_lock
            .read()
            .node_for_address(addr)
            .unwrap()
            .management_connection
            .is_none());

        ClusterConnInner::<RecordingConnection>::validate_all_user_connections(core.clone()).await;

        // The validation task dials the management connection and attaches it, leaving the user
        // connection untouched.
        let node = wait_for_management_connection(&core, addr).await;
        assert_eq!(node.management_connection.unwrap().conn.await.port, 6379);
        assert_eq!(
            node.user_connection.conn.await.port,
            1234,
            "the user connection must be kept, not replaced"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connections_validation_keeps_the_node_routable_while_dialing_management() {
        let addr = format!("127.0.0.1:{HANGING_CONNECT_PORT}");
        let core = core_with_single_node(HANGING_CONNECT_PORT, user_only_node(1234));

        ClusterConnInner::<RecordingConnection>::validate_all_user_connections(core.clone()).await;
        // Let the spawned management dial start; a connection to this port never finishes.
        tokio::task::yield_now().await;

        // The node stays in the map, routable on its user connection, throughout the dial.
        let node = core.conn_lock.read().node_for_address(&addr).expect(
            "the node must stay routable in the map while its management connection is dialed",
        );
        assert!(node.management_connection.is_none());
        assert_eq!(node.user_connection.conn.await.port, 1234);
    }

    #[tokio::test(start_paused = true)]
    async fn connections_validation_dials_one_management_connection_per_node_at_a_time() {
        let core = core_with_single_node(HANGING_CONNECT_PORT, user_only_node(1234));
        let task_ids = || -> Vec<tokio::task::Id> {
            core.conn_lock
                .read()
                .management_completion_tasks
                .values()
                .map(|handle| handle.id())
                .collect()
        };

        // The first pass starts a dial that never finishes; the second finds it in flight and
        // starts no other.
        ClusterConnInner::<RecordingConnection>::validate_all_user_connections(core.clone()).await;
        tokio::task::yield_now().await;
        let first = task_ids();
        assert_eq!(first.len(), 1);
        ClusterConnInner::<RecordingConnection>::validate_all_user_connections(core.clone()).await;
        assert_eq!(task_ids(), first);
    }

    /// Runs one connection validation and waits for the management dial it starts for `addr`,
    /// if any. Returns whether it started one.
    async fn validate_and_finish_management_dial(
        core: &Arc<InnerCore<RecordingConnection>>,
        addr: &str,
    ) -> bool {
        ClusterConnInner::<RecordingConnection>::validate_all_user_connections(core.clone()).await;
        let handle = core
            .conn_lock
            .write()
            .management_completion_tasks
            .remove(addr);
        match handle {
            Some(handle) => {
                handle
                    .await
                    .expect("the management dial task should not panic");
                true
            }
            None => false,
        }
    }

    fn management_dial_backoff(
        core: &Arc<InnerCore<RecordingConnection>>,
        addr: &str,
    ) -> Option<ManagementDialBackoff> {
        core.conn_lock
            .read()
            .management_dial_backoff
            .get(addr)
            .copied()
    }

    #[test]
    fn management_dial_backoff_doubles_up_to_the_maximum() {
        let delays: Vec<_> = (1..=8).map(ManagementDialBackoff::delay).collect();
        assert_eq!(
            delays,
            [1, 2, 4, 8, 16, 32, 60, 60]
                .map(Duration::from_secs)
                .to_vec()
        );
        assert_eq!(
            ManagementDialBackoff::delay(u32::MAX),
            MANAGEMENT_DIAL_BACKOFF_MAX
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connections_validation_backs_off_a_node_that_refuses_the_management_connection() {
        // A connection to this port opens but fails every command, so the user connection
        // (sentinel port 1234) stays healthy while every management connection fails setup.
        let addr = format!("127.0.0.1:{FAILING_COMMANDS_PORT}");
        let core = core_with_single_node(FAILING_COMMANDS_PORT, user_only_node(1234));

        assert!(validate_and_finish_management_dial(&core, &addr).await);
        let first = management_dial_backoff(&core, &addr).expect("a failed dial backs off");
        assert_eq!(first.failures, 1);

        // Within the backoff, connection checks don't dial again.
        assert!(!validate_and_finish_management_dial(&core, &addr).await);
        tokio::time::advance(MANAGEMENT_DIAL_BACKOFF_BASE / 2).await;
        assert!(!validate_and_finish_management_dial(&core, &addr).await);

        // Once it ends, the next check dials, and another failure doubles the wait.
        tokio::time::advance(MANAGEMENT_DIAL_BACKOFF_BASE).await;
        assert!(validate_and_finish_management_dial(&core, &addr).await);
        let second = management_dial_backoff(&core, &addr).unwrap();
        assert_eq!(second.failures, 2);
        assert_eq!(
            second.retry_at - tokio::time::Instant::now(),
            2 * MANAGEMENT_DIAL_BACKOFF_BASE
        );

        // The node keeps serving on its user connection throughout.
        let node = core.conn_lock.read().node_for_address(&addr).unwrap();
        assert!(node.management_connection.is_none());
        assert_eq!(node.user_connection.conn.await.port, 1234);
    }

    #[tokio::test(start_paused = true)]
    async fn a_management_dial_that_succeeds_clears_the_backoff() {
        let addr = "127.0.0.1:6379";
        let core = core_with_single_node(6379, user_only_node(1234));
        let now = tokio::time::Instant::now();
        core.conn_lock.write().record_management_dial(
            addr,
            false,
            now - MANAGEMENT_DIAL_BACKOFF_MAX,
        );

        // The backoff has ended, so the dial starts; it succeeds and clears the backoff.
        assert!(validate_and_finish_management_dial(&core, addr).await);
        assert!(core
            .conn_lock
            .read()
            .node_for_address(addr)
            .unwrap()
            .management_connection
            .is_some());
        assert_eq!(management_dial_backoff(&core, addr), None);
    }

    #[tokio::test(start_paused = true)]
    async fn connections_validation_drops_the_backoff_of_a_node_with_a_management_connection() {
        // A node that got its management connection another way, such as a slot refresh.
        let addr = "127.0.0.1:6379";
        let connection = || ConnectionDetails {
            conn: async { RecordingConnection { port: 6379 } }
                .boxed()
                .shared(),
            ip: None,
            az: None,
        };
        let core = core_with_single_node(6379, ClusterNode::new(connection(), Some(connection())));
        core.conn_lock
            .write()
            .record_management_dial(addr, false, tokio::time::Instant::now());

        // No dial is needed, and a stale backoff would delay the next one if the node later lost
        // its management connection.
        assert!(!validate_and_finish_management_dial(&core, addr).await);
        assert_eq!(management_dial_backoff(&core, addr), None);
    }

    impl ConnectionLike for RecordingConnection {
        fn req_packed_command<'a>(&'a mut self, _cmd: &'a Cmd) -> RedisFuture<'a, Value> {
            let port = self.port;
            Box::pin(async move {
                match port {
                    FAILING_COMMANDS_PORT => Err(RedisError::from((
                        ErrorKind::IoError,
                        "test connection is broken",
                    ))),
                    HANGING_COMMANDS_PORT => std::future::pending().await,
                    _ => Ok(Value::Okay),
                }
            })
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            _pipeline: &'a crate::Pipeline,
            _offset: usize,
            count: usize,
            _pipeline_retry_strategy: Option<PipelineRetryStrategy>,
        ) -> RedisFuture<'a, Vec<Value>> {
            Box::pin(async move { Ok(vec![Value::Okay; count]) })
        }

        fn get_db(&self) -> i64 {
            0
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    static KILLED_PORTS: Mutex<Vec<u16>> = Mutex::new(Vec::new());

    impl Connect for RecordingConnection {
        fn kill(&self) {
            KILLED_PORTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.port);
        }

        fn connect<'a, T>(
            info: T,
            _response_timeout: Duration,
            _connection_timeout: Duration,
            _socket_addr: Option<SocketAddr>,
            _glide_connection_options: GlideConnectionOptions,
        ) -> RedisFuture<'a, (Self, Option<IpAddr>)>
        where
            T: IntoConnectionInfo + Send + 'a,
        {
            Box::pin(async move {
                let info = info.into_connection_info()?;
                let port = match info.addr {
                    ConnectionAddr::Tcp(_, port) | ConnectionAddr::TcpTls { port, .. } => port,
                    ConnectionAddr::Unix(_) => unreachable!("cluster test uses TCP addresses"),
                };

                if port == HANGING_CONNECT_PORT {
                    std::future::pending::<()>().await;
                }
                if port == 6381 {
                    POISON_CONNECT_STARTED.notify_one();
                    RELEASE_POISON_CONNECT
                        .acquire()
                        .await
                        .expect("test semaphore remains open")
                        .forget();
                }

                Ok((Self { port }, None))
            })
        }
    }

    #[derive(Debug)]
    struct NonIdempotentResolver;

    impl AddressResolver for NonIdempotentResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            RESOLVER_CALLS.fetch_add(1, Ordering::SeqCst);
            if port == 6380 {
                (host.to_owned(), 6381)
            } else {
                (host.to_owned(), port)
            }
        }
    }

    #[derive(Debug)]
    pub(super) struct CountingNonIdempotentResolver(pub(super) Arc<AtomicUsize>);
    impl AddressResolver for CountingNonIdempotentResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            self.0.fetch_add(1, Ordering::SeqCst);
            if port == 6380 {
                (host.into(), 6381)
            } else {
                (host.into(), port)
            }
        }
    }

    #[derive(Debug)]
    struct SeedAddressResolver;

    impl AddressResolver for SeedAddressResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            if port == 6379 {
                (host.to_owned(), 6382)
            } else {
                (host.to_owned(), port)
            }
        }
    }

    #[derive(Debug)]
    struct CountingHostnameResolver(Arc<AtomicUsize>);

    impl AddressResolver for CountingHostnameResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            self.0.fetch_add(1, Ordering::SeqCst);
            if host == "seed.example" && port == 6379 {
                ("reachable.example".into(), 6382)
            } else {
                (host.into(), port)
            }
        }
    }

    pub(super) fn core_with_resolver(
        resolver: Arc<dyn AddressResolver>,
    ) -> Arc<InnerCore<RecordingConnection>> {
        let slot_map = SlotMap::new(
            vec![],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let (pending_requests_tx, pending_requests_rx) = mpsc::unbounded_channel();
        let mut cluster_params = ClusterParams::default_for_test(None);
        cluster_params.address_resolver = Some(resolver);

        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                ConnectionsMap(DashMap::new()),
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(cluster_params),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: Vec::new(),
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub(super) fn core_with_counting_non_idempotent_resolver(
    ) -> (Arc<InnerCore<RecordingConnection>>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            core_with_resolver(Arc::new(CountingNonIdempotentResolver(calls.clone()))),
            calls,
        )
    }

    pub(crate) fn core_with_non_idempotent_resolver() -> Arc<InnerCore<RecordingConnection>> {
        core_with_resolver(Arc::new(NonIdempotentResolver))
    }

    #[test]
    fn prepared_current_address_stays_prepared_after_map_removal() {
        let (core, calls) = core_with_counting_non_idempotent_resolver();
        assert!(core.is_circular_moved_redirect_prepared(
            Some(("resolved-node:6381", 5000)),
            ReadyToDialAddress::new("resolved-node:6381".to_owned()),
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn core_with_seed_resolver() -> Arc<InnerCore<RecordingConnection>> {
        let address = "seed-node:6379".to_owned();
        let slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, address, vec![])],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let (pending_requests_tx, pending_requests_rx) = mpsc::unbounded_channel();
        let mut cluster_params = ClusterParams::default_for_test(None);
        cluster_params.address_resolver = Some(Arc::new(SeedAddressResolver));

        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                ConnectionsMap(DashMap::new()),
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(cluster_params),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: Vec::new(),
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn core_with_counting_hostname_resolver(
    ) -> (Arc<InnerCore<RecordingConnection>>, Arc<AtomicUsize>) {
        let core = core_with_seed_resolver();
        let calls = Arc::new(AtomicUsize::new(0));
        core.cluster_params.write().address_resolver =
            Some(Arc::new(CountingHostnameResolver(calls.clone())));
        (core, calls)
    }

    #[test]
    fn resolver_recovery_deduplicates_multi_socket_hostname_fallback() {
        let (core, resolver_calls) = core_with_counting_hostname_resolver();
        let first = lookup_management_connection(
            &core,
            "seed.example:6379",
            Some("192.0.2.10:6379".parse().unwrap()),
        );
        let second = lookup_management_connection(
            &core,
            "seed.example:6379",
            Some("192.0.2.11:6379".parse().unwrap()),
        );
        let values = [first, second]
            .into_iter()
            .map(|result| match result {
                ConnectionLookupResult::NeedsConnectionRefresh(address) => address,
                _ => unreachable!(),
            })
            .collect::<HashSet<_>>();
        assert_eq!(
            values,
            HashSet::from([ClusterAddress::Raw("seed.example:6379".into())])
        );
        let resolver = core
            .get_cluster_param(|p| p.address_resolver.clone())
            .unwrap();
        let prepared = values
            .iter()
            .cloned()
            .map(|address| address.prepare(Some(resolver.as_ref())))
            .collect::<HashSet<_>>();
        assert_eq!(prepared.len(), 1);
        assert_eq!(
            prepared.into_iter().next().unwrap().as_str(),
            "reachable.example:6382"
        );
        assert_eq!(resolver_calls.load(Ordering::SeqCst), 1);

        let no_resolver = core_with_seed_resolver();
        no_resolver.cluster_params.write().address_resolver = None;
        let a = lookup_management_connection(
            &no_resolver,
            "seed.example:6379",
            Some("192.0.2.10:6379".parse().unwrap()),
        );
        let b = lookup_management_connection(
            &no_resolver,
            "seed.example:6379",
            Some("192.0.2.11:6379".parse().unwrap()),
        );
        let socket_addresses = [a, b]
            .into_iter()
            .map(|result| match result {
                ConnectionLookupResult::NeedsConnectionRefresh(ClusterAddress::Raw(address)) => {
                    address
                }
                _ => unreachable!(),
            })
            .collect::<HashSet<_>>();
        assert_eq!(
            socket_addresses,
            HashSet::from(["192.0.2.10:6379".to_owned(), "192.0.2.11:6379".to_owned(),])
        );
    }

    fn recording_node(port: u16) -> ClusterNode<ConnectionFuture<RecordingConnection>> {
        let connection = ConnectionDetails {
            conn: async move { RecordingConnection { port } }.boxed().shared(),
            ip: None,
            az: None,
        };
        ClusterNode::new(connection.clone(), Some(connection))
    }

    fn core_with_mixed_initial_recovery() -> Arc<InnerCore<RecordingConnection>> {
        let canonical = "127.0.0.1:6382".to_owned();
        let slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, canonical.clone(), vec![])],
            HashMap::from([(canonical.clone(), "127.0.0.1".parse().unwrap())]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let connections = ConnectionsMap(DashMap::new());
        connections.0.insert(canonical, recording_node(6382));
        for (address, port) in [
            ("dummy-1:7001", 7001),
            ("dummy-2:7002", 7002),
            ("dummy-3:7003", 7003),
        ] {
            connections
                .0
                .insert(address.to_owned(), recording_node(port));
        }
        let mut params = ClusterParams::default_for_test(None);
        params.refresh_topology_from_initial_nodes = true;
        params.address_resolver = Some(Arc::new(SeedAddressResolver));
        let (pending_requests_tx, pending_requests_rx) = mpsc::unbounded_channel();
        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                connections,
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(params),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: vec![
                "redis://127.0.0.1:6379".into_connection_info().unwrap(),
                "redis://127.0.0.2:6379".into_connection_info().unwrap(),
            ],
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    #[tokio::test]
    async fn mixed_initial_node_recovery_resolves_raw_failure_before_installing() {
        let core = core_with_mixed_initial_recovery();
        assert!(!ClusterConnInner::check_for_topology_diff(core.clone()).await);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let (raw_exists, ready_exists) = {
                    let connections = core.conn_lock.read();
                    (
                        connections
                            .connection_for_address("127.0.0.2:6379")
                            .is_some(),
                        connections
                            .connection_for_address("127.0.0.2:6382")
                            .is_some(),
                    )
                };
                assert!(
                    !raw_exists,
                    "raw initial seed was installed without resolution"
                );
                if ready_exists {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("resolved recovery connection should be installed");
    }

    #[tokio::test]
    async fn raw_seed_refresh_tasks_apply_address_resolution() {
        let core = core_with_seed_resolver();
        let address = "seed-node:6379".to_owned();

        let notifiers = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::Raw(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;

        tokio::time::timeout(
            Duration::from_secs(1),
            notifiers.into_iter().next().expect("one refresh waiter"),
        )
        .await
        .expect("raw seed refresh should complete");

        let connection = core
            .conn_lock
            .read()
            .connection_for_address("seed-node:6382")
            .map(|(_, connection)| connection);
        let connected_port = connection
            .expect("raw seed refresh should install a connection")
            .await
            .port;
        assert_eq!(connected_port, 6382);
    }

    #[tokio::test]
    async fn concurrent_refresh_requests_share_one_task_and_both_complete() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381".to_owned();

        let first = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;

        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("canonical refresh should start the connection without re-resolution");

        let second = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;

        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);

        let first_done = first.into_iter().next().expect("first refresh waiter");
        let second_done = second.into_iter().next().expect("second refresh waiter");
        RELEASE_POISON_CONNECT.add_permits(2);

        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(first_done, second_done);
        })
        .await
        .expect("both refresh callers should observe completion");

        let connected_port = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let connection = core
                    .conn_lock
                    .read()
                    .connection_for_address(&address)
                    .map(|(_, connection)| connection);
                if let Some(connection) = connection {
                    break connection.await.port;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("already-resolved refresh should install a connection");

        assert_eq!(connected_port, 6381);
    }

    #[tokio::test]
    async fn dispose_stops_recovery_and_refresh_tasks_and_releases_the_core() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();

        // The connect to port 6381 parks until the test releases it, like a node that
        // stays down.
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial("resolved-node:6381".to_owned())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("the refresh task should start connecting");

        // A recovery task that never finishes on its own.
        let recovery = tokio::spawn({
            let core = core.clone();
            async move {
                std::future::pending::<()>().await;
                drop(core);
            }
        });

        let weak_core = Arc::downgrade(&core);
        let connection = Disposable::new(ClusterConnInner {
            inner: core,
            in_flight_requests: Default::default(),
            refresh_error: None,
            state: ConnectionState::Recover(RecoverFuture::Reconnect(recovery)),
            periodic_checks_handler: None,
            connections_validation_handler: None,
            recovery_queue: std::collections::VecDeque::new(),
        });
        drop(connection);

        tokio::time::timeout(Duration::from_secs(1), async {
            while weak_core.strong_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("disposing the connection must release the core and its connections");
    }

    #[tokio::test]
    async fn dispose_aborts_the_partial_results_refresh() {
        let core = core_with_non_idempotent_resolver();
        let refresh = tokio::spawn({
            let core = core.clone();
            async move {
                std::future::pending::<()>().await;
                drop(core);
                Ok(())
            }
        });
        core.conn_lock.write().background_refresh = Some(refresh);
        let weak_core = Arc::downgrade(&core);
        drop(Disposable::new(ClusterConnInner {
            inner: core,
            in_flight_requests: Default::default(),
            refresh_error: None,
            state: ConnectionState::PollComplete,
            periodic_checks_handler: None,
            connections_validation_handler: None,
            recovery_queue: std::collections::VecDeque::new(),
        }));

        tokio::time::timeout(Duration::from_secs(1), async {
            while weak_core.strong_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("disposing the connection must stop the partial results refresh");
    }

    #[tokio::test(start_paused = true)]
    async fn connections_validation_drops_the_backoff_of_a_node_that_left() {
        // The node stays user-only and backing off, so it remains a candidate without being dialed.
        let addr = "127.0.0.1:6379";
        let gone = "127.0.0.1:6380";
        let core = core_with_single_node(6379, user_only_node(1234));
        let now = tokio::time::Instant::now();
        core.conn_lock
            .write()
            .record_management_dial(addr, false, now);
        core.conn_lock
            .write()
            .record_management_dial(gone, false, now);

        assert!(!validate_and_finish_management_dial(&core, addr).await);
        assert_eq!(management_dial_backoff(&core, gone), None);
        assert_eq!(management_dial_backoff(&core, addr).unwrap().failures, 1);
    }

    #[tokio::test]
    async fn dispose_aborts_the_management_connection_dials() {
        // A management dial to this port never finishes, and its task holds the core.
        let core = core_with_single_node(HANGING_CONNECT_PORT, user_only_node(1234));
        ClusterConnInner::<RecordingConnection>::validate_all_user_connections(core.clone()).await;
        assert_eq!(core.conn_lock.read().management_completion_tasks.len(), 1);

        let weak_core = Arc::downgrade(&core);
        drop(Disposable::new(ClusterConnInner {
            inner: core,
            in_flight_requests: Default::default(),
            refresh_error: None,
            state: ConnectionState::PollComplete,
            periodic_checks_handler: None,
            connections_validation_handler: None,
            recovery_queue: std::collections::VecDeque::new(),
        }));

        tokio::time::timeout(Duration::from_secs(1), async {
            while weak_core.strong_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("disposing the connection must stop the management connection dials");
    }

    #[tokio::test]
    async fn no_reconnect_starts_after_dispose() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        drop(Disposable::new(ClusterConnInner {
            inner: core.clone(),
            in_flight_requests: Default::default(),
            refresh_error: None,
            state: ConnectionState::PollComplete,
            periodic_checks_handler: None,
            connections_validation_handler: None,
            recovery_queue: std::collections::VecDeque::new(),
        }));

        // A task that was mid-poll on another thread when the client went away asks
        // for a reconnect to a node that stays down.
        let notifiers = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial("resolved-node:6381".to_owned())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;

        assert!(notifiers.is_empty());
        assert!(core
            .conn_lock
            .read()
            .refresh_conn_state
            .refresh_address_in_progress
            .is_empty());
        assert_eq!(Arc::strong_count(&core), 1, "no task may hold the core");
    }

    async fn refresh_completion_before_wait(join_existing: bool) {
        use futures::FutureExt;
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381".to_owned();
        let first = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("refresh should enter connection creation");
        let identity = core
            .conn_lock
            .read()
            .refresh_conn_state
            .refresh_address_in_progress
            .get(&address)
            .unwrap()
            .identity
            .clone();
        let completion = if join_existing {
            let joined = ClusterConnInner::trigger_refresh_connection_tasks(
                core.clone(),
                HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
                RefreshConnectionType::AllConnections,
                ExistingConnection::Ignore,
            )
            .await;
            assert!(refresh_is_same_generation(&core, &address, &identity));
            joined
        } else {
            first
        };
        assert_eq!(completion.len(), 1);
        RELEASE_POISON_CONNECT.add_permits(2);
        // Observing removal under the lock guarantees the state's Drop has
        // already sent its notifications. Do not poll completion until then.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !core
                    .conn_lock
                    .read()
                    .refresh_conn_state
                    .refresh_address_in_progress
                    .contains_key(&address)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("refresh task should finish before the caller waits");
        assert!(core
            .conn_lock
            .read()
            .connection_for_address(&address)
            .is_some());
        assert!(
            completion
                .into_iter()
                .next()
                .unwrap()
                .now_or_never()
                .is_some(),
            "completion must remain observable after the refresh task finishes"
        );
    }

    #[tokio::test]
    async fn started_refresh_completion_before_wait_is_observable() {
        refresh_completion_before_wait(false).await;
    }

    #[tokio::test]
    async fn joined_refresh_completion_before_wait_is_observable() {
        refresh_completion_before_wait(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn refresh_generation_is_replaced_through_production_path() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381".to_owned();
        let gate = Arc::new(PostConnectGate {
            core_id: Arc::as_ptr(&core) as usize,
            address: address.clone(),
            entered: Notify::new(),
            generation: AtomicUsize::new(0),
            tail_generation: AtomicUsize::new(0),
            old_tail_finished: Notify::new(),
            release_old: GateRelease::new(),
            release_new: GateRelease::new(),
        });
        let _gate_registration = PostConnectGateRegistration(gate.clone());
        *POST_CONNECT_GATE
            .lock()
            .expect("post-connect gate is healthy") = Some(gate.clone());

        let old = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("old generation should enter connection creation");
        RELEASE_POISON_CONNECT.add_permits(2);
        tokio::time::timeout(Duration::from_secs(1), gate.entered.notified())
            .await
            .expect("old generation should park after connecting");

        core.conn_lock
            .write()
            .refresh_conn_state
            .clear_refresh_state();

        let new = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        assert_eq!(old.len(), 1);
        assert_eq!(new.len(), 1);

        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("new generation should enter connection creation");
        RELEASE_POISON_CONNECT.add_permits(2);
        tokio::time::timeout(Duration::from_secs(1), gate.entered.notified())
            .await
            .expect("new generation should park after connecting");

        gate.release_old.release();
        tokio::time::timeout(Duration::from_secs(1), gate.old_tail_finished.notified())
            .await
            .expect("old generation should finish its guarded tail");
        assert!(
            core.conn_lock
                .read()
                .connection_for_address(&address)
                .is_none(),
            "old generation must not install its connection"
        );
        assert!(
            core.conn_lock
                .read()
                .refresh_conn_state
                .refresh_address_in_progress
                .contains_key(&address),
            "old generation must not remove new state"
        );

        let completed = new.into_iter().next().expect("new refresh waiter");
        gate.release_new.release();

        tokio::time::timeout(Duration::from_secs(1), completed)
            .await
            .expect("new generation should complete");

        let connection_future = {
            core.conn_lock
                .read()
                .connection_for_address(&address)
                .expect("new generation should install its connection")
                .1
        };
        let connection = connection_future.await;
        assert_eq!(connection.port, 6381);
        assert!(
            !core
                .conn_lock
                .read()
                .refresh_conn_state
                .refresh_address_in_progress
                .contains_key(&address),
            "completed generation should remove only itself"
        );
        *POST_CONNECT_GATE
            .lock()
            .expect("post-connect gate is healthy") = None;
    }

    #[tokio::test]
    async fn reconnecting_too_long_refresh_is_skipped() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381".to_owned();
        insert_in_progress_refresh(&core, &address, false);
        core.conn_lock
            .write()
            .refresh_conn_state
            .refresh_address_in_progress
            .get_mut(&address)
            .expect("refresh state inserted")
            .status
            .flip_status_to_too_long();

        let notifiers = ClusterConnInner::trigger_refresh_connection_tasks(
            core,
            HashSet::from([ClusterAddress::ReadyToDial(address)]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        assert!(notifiers.is_empty());
    }

    /// Inserts an in-progress refresh task for `address` and returns its identity.
    pub(crate) fn insert_in_progress_refresh(
        core: &Arc<InnerCore<RecordingConnection>>,
        address: &str,
        may_keep_existing_conn: bool,
    ) -> Arc<()> {
        let identity = Arc::new(());
        let state = RefreshTaskState::new(
            tokio::spawn(futures::future::pending()),
            RefreshTaskNotifier::new(),
            identity.clone(),
            may_keep_existing_conn,
        );
        core.conn_lock
            .write()
            .refresh_conn_state
            .refresh_address_in_progress
            .insert(address.to_owned(), state);
        identity
    }

    fn refresh_is_same_generation(
        core: &Arc<InnerCore<RecordingConnection>>,
        address: &str,
        identity: &Arc<()>,
    ) -> bool {
        core.conn_lock
            .read()
            .refresh_conn_state
            .refresh_address_in_progress
            .get(address)
            .expect("refresh state exists")
            .is_same_generation(identity)
    }

    #[tokio::test]
    async fn only_replace_supersedes_refresh_that_may_keep_existing_connection() {
        let _guard = gated_test_guard().await;
        let address = "resolved-node:6381";
        for may_keep_existing_conn in [true, false] {
            for existing_conn in [
                ExistingConnection::HealthCheck,
                ExistingConnection::Ignore,
                ExistingConnection::Replace,
            ] {
                let core = core_with_non_idempotent_resolver();
                let identity = insert_in_progress_refresh(&core, address, may_keep_existing_conn);

                let notifiers = ClusterConnInner::trigger_refresh_connection_tasks(
                    core.clone(),
                    HashSet::from([ClusterAddress::ReadyToDial(address.to_owned())]),
                    RefreshConnectionType::AllConnections,
                    existing_conn,
                )
                .await;

                let superseded =
                    existing_conn == ExistingConnection::Replace && may_keep_existing_conn;
                assert_eq!(notifiers.len(), 1);
                assert_eq!(
                    !refresh_is_same_generation(&core, address, &identity),
                    superseded,
                    "{existing_conn:?} with may_keep_existing_conn={may_keep_existing_conn}"
                );
            }
        }
    }

    /// Completes an in-progress refresh: installs the connection, then drops the task state,
    /// which wakes the waiters.
    pub(crate) fn complete_refresh(
        core: &Arc<InnerCore<RecordingConnection>>,
        address: &str,
        port: u16,
    ) {
        core.conn_lock
            .read()
            .replace_or_add_connection_for_address(address, recording_node(port));
        core.conn_lock
            .write()
            .refresh_conn_state
            .refresh_address_in_progress
            .remove(address);
    }

    /// A core whose slot map is `slots`, read with `strategy`, with no connection installed.
    fn core_with_slots(
        slots: Vec<Slot>,
        strategy: ReadFromReplicaStrategy,
    ) -> Arc<InnerCore<RecordingConnection>> {
        let core = core_with_non_idempotent_resolver();
        core.cluster_params.write().read_from_replicas = strategy.clone();
        core.conn_lock.write().container = ConnectionsContainer::new(
            SlotMap::new(slots, HashMap::new(), strategy.clone()),
            ConnectionsMap(DashMap::new()),
            strategy,
            0,
        );
        core
    }

    /// A core whose slots 0 to 8191 are served by 6381 and the rest by 6382, both connected.
    fn core_with_two_connected_primaries() -> Arc<InnerCore<RecordingConnection>> {
        let (first, second) = ("resolved-node:6381", "resolved-node:6382");
        let core = core_with_slots(
            vec![
                Slot::new(0, 8191, first.to_owned(), vec![]),
                Slot::new(8192, 16383, second.to_owned(), vec![]),
            ],
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        complete_refresh(&core, first, 6381);
        complete_refresh(&core, second, 6382);
        core
    }

    fn multi_node_routing(cmd: &Cmd) -> (MultipleNodeRoutingInfo, Option<ResponsePolicy>) {
        match cluster_routing::RoutingInfo::for_routable(cmd) {
            Some(cluster_routing::RoutingInfo::MultiNode(routing)) => routing,
            routing => panic!("expected a multi-node command, got {routing:?}"),
        }
    }

    /// Starts the multi-node command `cmd` on `core` and polls it once, so that it sends its parts
    /// to the event loop and waits for them.
    fn start_fan_out(
        core: &Arc<InnerCore<RecordingConnection>>,
        cmd: Arc<Cmd>,
    ) -> Pin<Box<impl Future<Output = OperationResult>>> {
        use futures::FutureExt;

        let core = core.clone();
        let mut command = Box::pin(async move {
            let (routing, response_policy) = multi_node_routing(&cmd);
            ClusterConnInner::execute_on_multiple_nodes(&cmd, &routing, core, response_policy, None)
                .await
        });
        assert!((&mut command).now_or_never().is_none());
        command
    }

    /// The parts a multi-node command sent to the event loop.
    fn sent_parts(
        core: &Arc<InnerCore<RecordingConnection>>,
    ) -> Vec<PendingRequest<RecordingConnection>> {
        std::iter::from_fn(|| core.pending_requests_rx.lock().unwrap().try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn multi_slot_parts_are_routed_by_slot_even_to_a_connected_owner() {
        use InternalSingleNodeRouting::SpecificNode;

        // A part routed to its owner's connection would be retried by that address after the
        // connection breaks, and fail once the node is gone. Routed by its slot, every retry
        // looks the slot up again.
        let core = core_with_two_connected_primaries();
        // Slots 5061 and 12182.
        let cmd = Arc::new(crate::cmd("MGET").arg("bar").arg("foo").clone());
        let _command = start_fan_out(&core, cmd);

        let mut slots: Vec<_> = sent_parts(&core)
            .into_iter()
            .map(|part| match part.info.cmd {
                CmdArg::Cmd {
                    routing: InternalRoutingInfo::SingleNode(SpecificNode(route)),
                    ..
                } => route.slot(),
                _ => panic!("expected every part to be routed by its slot"),
            })
            .collect();
        slots.sort_unstable();
        assert_eq!(slots, [5061, 12182]);
    }

    #[tokio::test]
    async fn all_primaries_cmd_is_retried_after_its_parts() {
        // Every part fails with no connection for its node. Unlike a multi-slot command's, the
        // parts of an all-primaries command stay on their node on a retry, so the command is
        // retried as a whole.
        let core = core_with_two_connected_primaries();
        let cmd = Arc::new(crate::cmd("DBSIZE"));
        let command = start_fan_out(&core, cmd);
        for part in sent_parts(&core) {
            let _ = part.sender.send(Err(RedisError::from((
                ErrorKind::ConnectionNotFoundForRoute,
                "Requested connection not found",
            ))));
        }

        let Err((target, _)) = command.await else {
            panic!("every part failed");
        };
        assert!(matches!(target, OperationTarget::FanOut), "{target:?}");
    }

    #[tokio::test]
    async fn multi_slot_parts_hold_the_command_inflight_slot() {
        // A multi-slot command's parts hold its inflight slot, so the slot is not released while a
        // part is still in flight after the caller gave up and the command itself was dropped.
        let core = core_with_two_connected_primaries();
        let slots = Arc::new(std::sync::atomic::AtomicIsize::new(1));
        // Slots 5061 and 12182.
        let mut cmd = crate::cmd("MGET");
        cmd.arg("bar").arg("foo");
        cmd.set_inflight_tracker(InflightRequestTracker::try_new(slots.clone()).unwrap());
        let cmd = Arc::new(cmd);
        drop(start_fan_out(&core, cmd));
        assert_eq!(slots.load(Ordering::SeqCst), 0, "the parts hold the slot");

        let parts = sent_parts(&core);
        assert_eq!(parts.len(), 2);
        drop(parts);
        assert_eq!(slots.load(Ordering::SeqCst), 1);
    }

    fn get_connection_by_address(
        core: &Arc<InnerCore<RecordingConnection>>,
        address: &str,
    ) -> Pin<Box<impl Future<Output = RedisResult<(String, RecordingConnection)>>>> {
        Box::pin(ClusterConnInner::get_connection(
            InternalSingleNodeRouting::ByAddress(address.to_owned()),
            core.clone(),
            None,
        ))
    }

    #[tokio::test]
    async fn by_address_routing_waits_for_in_progress_refresh() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381";

        // Without a refresh in progress, a missing node fails right away.
        let Some(Err(err)) = get_connection_by_address(&core, address).now_or_never() else {
            panic!("expected no connection for the address");
        };
        assert_eq!(err.kind(), ErrorKind::ConnectionNotFoundForRoute);

        // With a refresh in progress, e.g. replacing the connection after a circular MOVED,
        // the lookup waits for it instead of failing.
        insert_in_progress_refresh(&core, address, false);
        let mut lookup = get_connection_by_address(&core, address);
        assert!(
            (&mut lookup).now_or_never().is_none(),
            "lookup should wait for the refresh"
        );

        complete_refresh(&core, address, 6381);
        let (found_address, connection) = lookup.await.expect("connection found after the refresh");
        assert_eq!(found_address, address);
        assert_eq!(connection.port, 6381);
    }

    #[tokio::test]
    async fn by_address_routing_waits_across_superseded_refresh() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381";
        insert_in_progress_refresh(&core, address, true);
        let mut lookup = get_connection_by_address(&core, address);
        assert!((&mut lookup).now_or_never().is_none());

        // A newer refresh supersedes the first one, which wakes the waiters before the new
        // connection exists. The lookup keeps waiting for the newer refresh.
        insert_in_progress_refresh(&core, address, false);
        assert!(
            (&mut lookup).now_or_never().is_none(),
            "lookup should wait for the superseding refresh"
        );

        complete_refresh(&core, address, 6381);
        let (_, connection) = lookup.await.expect("connection found after the refresh");
        assert_eq!(connection.port, 6381);
    }

    #[tokio::test]
    async fn replace_request_supersedes_reconnecting_too_long_refresh_that_holds_node() {
        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381";
        let identity = insert_in_progress_refresh(&core, address, true);
        core.conn_lock
            .write()
            .refresh_conn_state
            .refresh_address_in_progress
            .get_mut(address)
            .expect("refresh state inserted")
            .status
            .flip_status_to_too_long();

        let notifiers = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.to_owned())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Replace,
        )
        .await;
        assert_eq!(notifiers.len(), 1);
        assert!(
            !refresh_is_same_generation(&core, address, &identity),
            "a replace request must not keep a task that may reuse the stale node"
        );
    }

    #[tokio::test]
    async fn mixed_raw_and_ready_refresh_prepares_once_and_deduplicates() {
        let _guard = gated_test_guard().await;
        RESOLVER_CALLS.store(0, Ordering::SeqCst);
        let core = core_with_non_idempotent_resolver();
        let addresses = HashSet::from([
            ClusterAddress::Raw("resolved-node:6380".into()),
            ClusterAddress::ReadyToDial("resolved-node:6381".into()),
        ]);

        let notifiers = ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            addresses,
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        assert_eq!(
            notifiers.len(),
            1,
            "equivalent raw/ready addresses share a task"
        );
        assert_eq!(RESOLVER_CALLS.load(Ordering::SeqCst), 1);
        let done = notifiers.into_iter().next().expect("one refresh waiter");
        RELEASE_POISON_CONNECT.add_permits(2);
        tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .expect("refresh should complete");
        let connection_future = {
            core.conn_lock
                .read()
                .connection_for_address("resolved-node:6381")
                .expect("final ready address should be installed")
                .1
        };
        let connection = connection_future.await;
        assert_eq!(connection.port, 6381);
    }

    #[derive(Debug)]
    struct InitialRecoveryResolver;

    impl AddressResolver for InitialRecoveryResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            RESOLVER_CALLS.fetch_add(1, Ordering::SeqCst);
            (host.to_owned(), if port == 6379 { 6390 } else { port })
        }
    }

    #[tokio::test]
    async fn initial_recovery_resolves_ambiguous_socket_fallback_once() {
        let _guard = gated_test_guard().await;
        RESOLVER_CALLS.store(0, Ordering::SeqCst);
        let slot_map = SlotMap::new(
            vec![
                Slot::new(0, 8191, "127.0.0.1:6380".into(), vec![]),
                Slot::new(8192, 16383, "127.0.0.1:6381".into(), vec![]),
            ],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        assert!(slot_map
            .node_address_for_ip("127.0.0.1".parse().unwrap())
            .is_none());
        let (pending_requests_tx, pending_requests_rx) =
            mpsc::unbounded_channel::<PendingRequest<RecordingConnection>>();
        let mut cluster_params = ClusterParams::default_for_test(None);
        cluster_params.address_resolver = Some(Arc::new(InitialRecoveryResolver));
        let core = Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                ConnectionsMap(DashMap::new()),
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(cluster_params),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes: vec!["redis://127.0.0.1:6379".parse().unwrap()],
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        });

        let result = get_random_connections_from_initial_nodes(&core, 1)
            .await
            .expect("initial recovery should succeed");
        assert_eq!(RESOLVER_CALLS.load(Ordering::SeqCst), 1);
        assert!(!result.connections.is_empty());
        let node = core
            .conn_lock
            .read()
            .node_for_address("127.0.0.1:6390")
            .expect("resolved final address should be the connection-map key");
        assert!(core
            .conn_lock
            .read()
            .node_for_address("127.0.0.1:6379")
            .is_none());
        assert_eq!(node.user_connection.conn.await.port, 6390);
        assert_eq!(
            node.management_connection
                .as_ref()
                .expect("management connection should be installed")
                .conn
                .clone()
                .await
                .port,
            6390
        );
    }

    fn get_connection_by_specific_route(
        core: &Arc<InnerCore<RecordingConnection>>,
        route: Route,
    ) -> Pin<Box<impl Future<Output = RedisResult<(String, RecordingConnection)>>>> {
        Box::pin(ClusterConnInner::get_connection(
            InternalSingleNodeRouting::SpecificNode(route),
            core.clone(),
            None,
        ))
    }

    #[tokio::test]
    async fn specific_node_routing_waits_for_in_progress_refresh() {
        use crate::cluster_routing::{Route, SlotAddr};
        use futures::FutureExt;

        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381";
        core.conn_lock.write().slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, address.to_owned(), vec![])],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let route = Route::new(0, SlotAddr::Master);

        // Without a refresh in progress, a missing node fails right away.
        let Some(Err(err)) = get_connection_by_specific_route(&core, route).now_or_never() else {
            panic!("expected no connection for the route");
        };
        assert_eq!(err.kind(), ErrorKind::AllConnectionsUnavailable);

        // With a refresh in progress for the route's address, the lookup waits for it.
        insert_in_progress_refresh(&core, address, false);
        let mut lookup = get_connection_by_specific_route(&core, route);
        assert!(
            (&mut lookup).now_or_never().is_none(),
            "lookup should wait for the in-progress refresh"
        );

        complete_refresh(&core, address, 6381);
        let (found_address, connection) = lookup.await.expect("connection found after refresh");
        assert_eq!(found_address, address);
        assert_eq!(connection.port, 6381);
    }

    #[tokio::test]
    async fn specific_node_routing_cursor_command_waits_for_in_progress_refresh() {
        use crate::cluster_routing::{Route, SlotAddr};
        use futures::FutureExt;

        let _guard = gated_test_guard().await;
        let address = "resolved-node:6381";
        let route = Route::new(0, SlotAddr::Master);
        // `SCAN` has no key, so it is not a key-routing command, but it waits all the same.
        for name in ["HSCAN", "SCAN"] {
            let core = core_with_single_node_slot_map(address);
            let mut scan = crate::cmd::cmd(name);
            scan.arg("key").arg("0");
            let scan = Arc::new(scan);
            let lookup = |core: &Arc<InnerCore<RecordingConnection>>| {
                Box::pin(ClusterConnInner::get_connection(
                    InternalSingleNodeRouting::SpecificNode(route),
                    core.clone(),
                    Some(scan.clone()),
                ))
            };

            // Without a refresh in progress, the scan fails instead of going to a random node.
            let Some(Err(err)) = lookup(&core).now_or_never() else {
                panic!("{name}: expected no connection for the route");
            };
            assert_eq!(err.kind(), ErrorKind::ConnectionNotFoundForRoute, "{name}");

            // With a refresh in progress, the scan waits for it.
            insert_in_progress_refresh(&core, address, false);
            let mut pending = lookup(&core);
            assert!((&mut pending).now_or_never().is_none(), "{name}");
            complete_refresh(&core, address, 6381);
            let (found_address, connection) =
                pending.await.expect("connection found after refresh");
            assert_eq!(found_address, address, "{name}");
            assert_eq!(connection.port, 6381, "{name}");
        }
    }

    #[test]
    fn cursor_cmd_in_finds_a_cursor_command() {
        let mut pipeline = crate::Pipeline::new();
        pipeline.get("key");
        assert!(ClusterConnInner::<RecordingConnection>::cursor_cmd_in(&pipeline).is_none());
        pipeline.cmd("hscan").arg("key").arg("0");
        assert!(ClusterConnInner::<RecordingConnection>::cursor_cmd_in(&pipeline).is_some());
    }

    #[tokio::test]
    async fn specific_node_routing_waits_across_superseded_refresh() {
        use crate::cluster_routing::{Route, SlotAddr};
        use futures::FutureExt;

        let _guard = gated_test_guard().await;
        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381";
        core.conn_lock.write().slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, address.to_owned(), vec![])],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let route = Route::new(0, SlotAddr::Master);

        // Insert first in-progress refresh
        insert_in_progress_refresh(&core, address, true);
        let mut lookup = get_connection_by_specific_route(&core, route);
        assert!((&mut lookup).now_or_never().is_none());

        // A newer refresh supersedes the old one, which wakes the waiters before the new
        // connection exists. The lookup keeps waiting for the newer refresh.
        insert_in_progress_refresh(&core, address, false);
        assert!(
            (&mut lookup).now_or_never().is_none(),
            "lookup should continue waiting for the superseding refresh"
        );

        // Complete the new refresh
        complete_refresh(&core, address, 6381);
        let (found_address, connection) = lookup
            .await
            .expect("connection found after superseding refresh");
        assert_eq!(found_address, address);
        assert_eq!(connection.port, 6381);
    }

    #[tokio::test]
    async fn route_command_and_pipeline_reject_out_of_range_slot() {
        use crate::cluster_routing::{Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr};

        let core = core_with_non_idempotent_resolver();
        let (tx, mut rx) = mpsc::channel::<Message<_>>(1);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                match msg.cmd {
                    CmdArg::Cmd { .. } => {
                        let _ = msg
                            .sender
                            .send(Ok(Response::Single(Value::SimpleString("PONG".into()))));
                    }
                    CmdArg::Pipeline { .. } => {
                        let _ = msg.sender.send(Ok(Response::Multiple(vec![])));
                    }
                    _ => {}
                }
            }
        });
        let mut conn = ClusterConnection {
            sender: tx,
            inner_core: core.clone(),
        };
        let cmd = crate::cmd("PING");
        let pipeline = crate::Pipeline::new();
        let route = |slot| SingleNodeRoutingInfo::SpecificNode(Route::new(slot, SlotAddr::Master));
        let routed_pipeline = |slot| {
            let mut pipeline = crate::Pipeline::new();
            pipeline.add_command(cmd.clone());
            pipeline.add_command_with_route(cmd.clone(), route(slot));
            pipeline
        };

        // The last valid slot is accepted and routed.
        assert!(
            conn.route_command(&cmd, RoutingInfo::SingleNode(route(16383)))
                .await
                .is_ok(),
            "route_command should accept slot 16383"
        );
        assert!(
            conn.route_command_with_fan_out_deadline(
                Arc::new(cmd.clone()),
                RoutingInfo::SingleNode(route(16383)),
                None
            )
            .await
            .is_ok(),
            "route_command_with_fan_out_deadline should accept slot 16383"
        );
        assert!(
            conn.route_pipeline(&pipeline, 0, 0, Some(route(16383)), None)
                .await
                .is_ok(),
            "route_pipeline should accept slot 16383"
        );
        assert!(
            conn.route_pipeline(&routed_pipeline(16383), 0, 2, None, None)
                .await
                .is_ok(),
            "route_pipeline should accept a per-command route to slot 16383"
        );

        // Nothing is sent: on a closed channel, a request that is sent fails with BrokenPipe.
        let (closed, _) = mpsc::channel(1);
        let mut conn = ClusterConnection {
            sender: closed,
            inner_core: core,
        };

        #[track_caller]
        fn assert_rejected<T: std::fmt::Debug>(res: RedisResult<T>, entry: &str) {
            let err = res.expect_err(&format!("slot 16384 should be rejected by {entry}"));
            assert_eq!(
                err.to_string(),
                "Invalid route - ClientError: Invalid slot ID: 16384. Slot ID must be between 0 and 16383"
            );
        }
        assert_rejected(
            conn.route_command(&cmd, RoutingInfo::SingleNode(route(16384)))
                .await,
            "route_command",
        );
        assert_rejected(
            conn.route_command_with_fan_out_deadline(
                Arc::new(cmd.clone()),
                RoutingInfo::SingleNode(route(16384)),
                None,
            )
            .await,
            "route_command_with_fan_out_deadline",
        );
        assert_rejected(
            conn.route_pipeline(&pipeline, 0, 0, Some(route(16384)), None)
                .await,
            "route_pipeline",
        );
        assert_rejected(
            conn.route_pipeline(&routed_pipeline(16384), 0, 2, None, None)
                .await,
            "route_pipeline with a per-command route",
        );
    }

    /// A core whose single slot range is served by `address`, with no connection installed.
    fn core_with_single_node_slot_map(address: &str) -> Arc<InnerCore<RecordingConnection>> {
        core_with_slots(
            vec![Slot::new(0, 16383, address.to_owned(), vec![])],
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        )
    }

    fn specific_node_routing(slot: u16) -> cluster_routing::RoutingInfo {
        use crate::cluster_routing::{Route, SlotAddr};
        cluster_routing::RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
            slot,
            SlotAddr::Master,
        )))
    }

    #[tokio::test]
    async fn fast_path_connection_takes_ready_specific_node_route() {
        let address = "resolved-node:6381";
        let core = core_with_single_node_slot_map(address);
        complete_refresh(&core, address, 6381);

        let (found_address, connection) = core
            .fast_path_connection(&specific_node_routing(100))
            .expect("a ready single-node route takes the fast path");
        assert_eq!(found_address, address);
        assert_eq!(connection.await.port, 6381);
    }

    #[tokio::test]
    async fn fast_path_connection_stands_down_during_recovery() {
        let address = "resolved-node:6381";
        let core = core_with_single_node_slot_map(address);
        complete_refresh(&core, address, 6381);
        let routing = specific_node_routing(100);

        // While the event loop is in recovery, requests must reach it (and its recovery
        // queue) even though the route's connection is in the map.
        core.in_recovery.store(true, Ordering::SeqCst);
        assert!(core.fast_path_connection(&routing).is_none());

        core.in_recovery.store(false, Ordering::SeqCst);
        assert!(core.fast_path_connection(&routing).is_some());
    }

    /// While a writer holds the slot map's write lock, the fast path declines at once
    /// instead of blocking the caller's thread; the request goes to the event loop.
    #[tokio::test]
    async fn fast_path_connection_declines_while_the_slot_map_is_write_locked() {
        let address = "resolved-node:6381";
        let core = core_with_single_node_slot_map(address);
        complete_refresh(&core, address, 6381);
        let routing = specific_node_routing(100);

        let write_guard = core.conn_lock.write();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let lookup_core = core.clone();
        let lookup_routing = routing.clone();
        let lookup_thread = std::thread::spawn(move || {
            let found = lookup_core
                .fast_path_connection(&lookup_routing)
                .map(|(address, _)| address);
            result_tx.send(found).unwrap();
        });
        let locked_result = result_rx.recv_timeout(Duration::from_secs(2));
        drop(write_guard);
        lookup_thread.join().unwrap();
        assert_eq!(
            locked_result,
            Ok(None),
            "the lookup must not wait for the write lock"
        );

        let (found_address, _) = core
            .fast_path_connection(&routing)
            .expect("an uncontended lookup takes the fast path");
        assert_eq!(found_address, address);
    }

    #[tokio::test]
    async fn fast_path_connection_leaves_other_routes_to_the_event_loop() {
        use crate::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo};

        let address = "resolved-node:6381";
        let core = core_with_single_node_slot_map(address);

        // No connection for the route yet: the event loop's `get_connection` waits for the
        // node's refresh or picks a random node, so the fast path must not take it.
        assert!(core
            .fast_path_connection(&specific_node_routing(100))
            .is_none());

        complete_refresh(&core, address, 6381);
        for routing in [
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random),
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::RandomPrimary),
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                host: "resolved-node".to_owned(),
                port: 6381,
            }),
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
        ] {
            assert!(
                core.fast_path_connection(&routing).is_none(),
                "{routing:?} must take the event loop"
            );
        }
    }

    #[tokio::test]
    async fn fast_path_connection_leaves_replica_rotation_to_the_event_loop() {
        use crate::cluster_routing::{Route, SlotAddr};

        let primary = "resolved-node:6381";
        let replica = "resolved-node:6382";
        let core = core_with_non_idempotent_resolver();
        core.conn_lock.write().container = ConnectionsContainer::new(
            SlotMap::new(
                vec![Slot::new(
                    0,
                    16383,
                    primary.to_owned(),
                    vec![replica.to_owned()],
                )],
                HashMap::new(),
                ReadFromReplicaStrategy::RoundRobin,
            ),
            ConnectionsMap(DashMap::new()),
            ReadFromReplicaStrategy::RoundRobin,
            0,
        );
        complete_refresh(&core, primary, 6381);
        complete_refresh(&core, replica, 6382);
        let routing = |slot_addr| {
            cluster_routing::RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                Route::new(100, slot_addr),
            ))
        };

        // Writes go to the primary: no rotation, fast path.
        let (address, _) = core
            .fast_path_connection(&routing(SlotAddr::Master))
            .expect("a primary route takes the fast path");
        assert_eq!(address, primary);
        // Reads rotate over the replicas: the event loop keeps the rotation exact.
        assert!(core
            .fast_path_connection(&routing(SlotAddr::ReplicaOptional))
            .is_none());
        assert!(core
            .fast_path_connection(&routing(SlotAddr::ReplicaRequired))
            .is_none());
    }

    // ── a client `ClusterConnection::kill` closed ──────────────────────────────

    static TOPOLOGY_QUERIES: AtomicUsize = AtomicUsize::new(0);

    /// Answers `CLUSTER SLOTS` with every slot on 127.0.0.1:7001, everything else `OK`.
    #[derive(Clone, Debug)]
    struct TopologyConnection;

    impl ConnectionLike for TopologyConnection {
        fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
            let is_slots = cmd
                .get_packed_command()
                .windows(5)
                .any(|window| window == b"SLOTS");
            Box::pin(async move {
                if !is_slots {
                    return Ok(Value::Okay);
                }
                TOPOLOGY_QUERIES.fetch_add(1, Ordering::SeqCst);
                Ok(Value::Array(vec![Value::Array(vec![
                    Value::Int(0),
                    Value::Int(16383),
                    Value::Array(vec![
                        Value::BulkString(b"127.0.0.1".to_vec().into()),
                        Value::Int(7001),
                    ]),
                ])]))
            })
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            _pipeline: &'a crate::Pipeline,
            _offset: usize,
            count: usize,
            _pipeline_retry_strategy: Option<PipelineRetryStrategy>,
        ) -> RedisFuture<'a, Vec<Value>> {
            Box::pin(async move { Ok(vec![Value::Okay; count]) })
        }

        fn get_db(&self) -> i64 {
            0
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    impl Connect for TopologyConnection {
        fn kill(&self) {}

        fn connect<'a, T>(
            _info: T,
            _response_timeout: Duration,
            _connection_timeout: Duration,
            _socket_addr: Option<SocketAddr>,
            _glide_connection_options: GlideConnectionOptions,
        ) -> RedisFuture<'a, (Self, Option<IpAddr>)>
        where
            T: IntoConnectionInfo + Send + 'a,
        {
            Box::pin(async { Ok((Self, None)) })
        }
    }

    /// A core holding one node, `address`, which owns every slot.
    fn core_with_node<C: Clone + Send + 'static>(
        address: &str,
        connection: C,
        initial_nodes: Vec<ConnectionInfo>,
    ) -> Arc<InnerCore<C>> {
        let slot_map = SlotMap::new(
            vec![Slot::new(0, 16383, address.to_owned(), vec![])],
            HashMap::new(),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        let details = ConnectionDetails {
            conn: async move { connection }.boxed().shared(),
            ip: None,
            az: None,
        };
        let connections = ConnectionsMap(DashMap::new());
        connections
            .0
            .insert(address.to_owned(), ClusterNode::new(details, None));
        let (pending_requests_tx, pending_requests_rx) = mpsc::unbounded_channel();
        Arc::new(InnerCore {
            in_recovery: AtomicBool::new(false),
            server_assisted_cache: false,
            conn_lock: ParkingLotRwLock::new(Connections::new(ConnectionsContainer::new(
                slot_map,
                connections,
                ReadFromReplicaStrategy::AlwaysFromPrimary,
                0,
            ))),
            cluster_params: ParkingLotRwLock::new(ClusterParams::default_for_test(None)),
            pending_requests_tx,
            pending_requests_rx: std::sync::Mutex::new(pending_requests_rx),
            slot_refresh_state: SlotRefreshState::new(
                crate::cluster_client::SlotsRefreshRateLimit::default(),
            ),
            initial_nodes,
            glide_connection_options: GlideConnectionOptions::default(),
            topology_refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn connection_inner<C>(core: Arc<InnerCore<C>>, state: ConnectionState) -> ClusterConnInner<C> {
        ClusterConnInner {
            inner: core,
            in_flight_requests: Default::default(),
            refresh_error: None,
            state,
            periodic_checks_handler: None,
            connections_validation_handler: None,
            recovery_queue: std::collections::VecDeque::new(),
        }
    }

    fn pending_request<C>(
        cmd: CmdArg<C>,
    ) -> (PendingRequest<C>, oneshot::Receiver<RedisResult<Response>>) {
        let (sender, receiver) = oneshot::channel();
        let request = PendingRequest {
            retry: 0,
            sender,
            info: RequestInfo { cmd },
        };
        (request, receiver)
    }

    fn get_cmd<C>() -> CmdArg<C> {
        CmdArg::Cmd {
            cmd: Arc::new(crate::cmd("GET").arg("key").to_owned()),
            routing: InternalRoutingInfo::SingleNode(InternalSingleNodeRouting::Random),
            fan_out_deadline: None,
        }
    }

    /// A request in flight whose attempt on `address` returns `result`.
    fn in_flight<C>(
        core: &Arc<InnerCore<C>>,
        request: Option<PendingRequest<C>>,
        address: &str,
        result: RedisResult<Response>,
    ) -> Request<C> {
        let target = OperationTarget::Node {
            address: address.to_owned(),
        };
        Request {
            retry_params: RetryParams::default(),
            request,
            core: core.clone(),
            future: RequestState::Future {
                future: futures::future::ready(result.map_err(|err| (target, err))).boxed(),
            },
        }
    }

    fn assert_client_closed(receiver: &mut oneshot::Receiver<RedisResult<Response>>, case: &str) {
        match receiver.try_recv() {
            Ok(Err(err)) => assert_eq!(err.kind(), ErrorKind::ClientClosed, "{case}: {err}"),
            Ok(Ok(_)) => panic!("{case}: the request succeeded"),
            Err(err) => panic!("{case}: no answer ({err:?})"),
        }
    }

    /// Once closed, every retrying `Next` fails its request with `ClientClosed` and
    /// none starts a recovery or is re-sent. A-B: without `poll_complete`'s check
    /// each is retried and a recovery is requested.
    #[tokio::test]
    async fn closed_cluster_request_fails_without_retry() {
        let address = "127.0.0.1:7000";
        let core = core_with_node(address, RecordingConnection { port: 7000 }, Vec::new());
        core.conn_lock.write().kill();
        let mut connection = connection_inner(core.clone(), ConnectionState::PollComplete);

        let error = |kind, detail: &str| RedisError::from((kind, "test error", detail.to_owned()));
        let batch = CmdArg::Pipeline {
            pipeline: Arc::new(crate::pipe().cmd("GET").arg("key").to_owned()),
            offset: 0,
            count: 1,
            route: None,
            sub_pipeline: true,
            pipeline_retry_strategy: PipelineRetryStrategy::default(),
        };
        let cases = [
            (
                "ASK -> Retry",
                get_cmd(),
                error(ErrorKind::Ask, "1 127.0.0.1:7001"),
            ),
            (
                "LOADING -> RetryBusyLoadingError",
                get_cmd(),
                error(ErrorKind::BusyLoadingError, ""),
            ),
            (
                "MOVED -> RefreshSlots",
                get_cmd(),
                error(ErrorKind::Moved, "1 127.0.0.1:7001"),
            ),
            (
                "FatalSendError -> Reconnect",
                get_cmd(),
                error(ErrorKind::FatalSendError, ""),
            ),
            (
                "AllConnectionsUnavailable -> ReconnectToInitialNodes",
                get_cmd(),
                error(ErrorKind::AllConnectionsUnavailable, ""),
            ),
            (
                "batch sub-request -> Reconnect",
                batch,
                error(ErrorKind::FatalSendError, ""),
            ),
        ];
        let mut receivers = Vec::new();
        for (case, cmd, err) in cases {
            let (request, receiver) = pending_request(cmd);
            connection
                .in_flight_requests
                .push(in_flight(&core, Some(request), address, Err(err)));
            receivers.push((case, receiver));
        }
        // FatalReceiveError (the killed BLPOP's own failure): answered with that
        // error, then a `Reconnect` with no request.
        let (request, mut no_retry) = pending_request(get_cmd());
        connection.in_flight_requests.push(in_flight(
            &core,
            Some(request),
            address,
            Err(error(ErrorKind::FatalReceiveError, "")),
        ));

        let waker = futures::task::noop_waker();
        let mut cx = task::Context::from_waker(&waker);
        assert!(matches!(
            connection.poll_complete(&mut cx),
            Poll::Ready(PollFlushAction::None)
        ));
        for (case, mut receiver) in receivers {
            assert_client_closed(&mut receiver, case);
        }
        assert_eq!(
            no_retry.try_recv().expect("answered").unwrap_err().kind(),
            ErrorKind::FatalReceiveError
        );
        assert!(
            connection.in_flight_requests.is_empty(),
            "nothing is retried"
        );
        assert!(
            core.pending_requests_rx.lock().unwrap().try_recv().is_err(),
            "nothing is re-sent"
        );
        assert!(matches!(connection.state, ConnectionState::PollComplete));
    }

    /// Closing waits for no request in flight, so a reply the server never sends can't keep the
    /// client's connections open.
    #[tokio::test]
    async fn close_does_not_wait_for_a_request_in_flight() {
        let address = "127.0.0.1:7000";
        let core = core_with_node(address, RecordingConnection { port: 7000 }, Vec::new());
        let mut connection = Box::pin(Disposable::new(connection_inner(
            core.clone(),
            ConnectionState::PollComplete,
        )));
        // Its receiver is kept, as a batch's own request keeps those of its sub-requests.
        let (request, _receiver) = pending_request(get_cmd());
        connection.in_flight_requests.push(Request {
            retry_params: RetryParams::default(),
            request: Some(request),
            core: core.clone(),
            future: RequestState::Future {
                future: futures::future::pending().boxed(),
            },
        });
        let waker = futures::task::noop_waker();
        let mut cx = task::Context::from_waker(&waker);
        assert!(matches!(
            connection.as_mut().poll_close(&mut cx),
            Poll::Ready(Ok(()))
        ));
    }

    /// A request kept for a reconnect or a busy-loading retry reads queued for the
    /// timeout watchdog until its next attempt is sent, as one kept for a retry
    /// sleep or a slot refresh does.
    #[tokio::test]
    async fn kept_request_reads_queued_until_resent() {
        let address = "127.0.0.1:7000";
        let core = core_with_node(address, RecordingConnection { port: 7000 }, Vec::new());
        let mut connection = connection_inner(core.clone(), ConnectionState::PollComplete);

        let mut kept = Vec::new();
        for (case, kind) in [
            (
                "LOADING -> RetryBusyLoadingError",
                ErrorKind::BusyLoadingError,
            ),
            ("FatalSendError -> Reconnect", ErrorKind::FatalSendError),
            (
                "AllConnectionsUnavailable -> ReconnectToInitialNodes",
                ErrorKind::AllConnectionsUnavailable,
            ),
        ] {
            let cmd = get_cmd();
            let CmdArg::Cmd { cmd: sent, .. } = &cmd else {
                unreachable!()
            };
            // The attempt that failed was sent.
            sent.watchdog_phase
                .store(crate::cmd::PHASE_SENT, Ordering::Release);
            let sent = sent.clone();
            // The receiver is kept, so the caller is still waiting.
            let (request, receiver) = pending_request(cmd);
            connection.in_flight_requests.push(in_flight(
                &core,
                Some(request),
                address,
                Err(RedisError::from((kind, "test error"))),
            ));
            kept.push((case, sent, receiver));
        }

        let waker = futures::task::noop_waker();
        let mut cx = task::Context::from_waker(&waker);
        let _ = connection.poll_complete(&mut cx);
        for (case, cmd, _receiver) in &kept {
            assert_eq!(
                cmd.watchdog_phase.load(Ordering::Acquire),
                crate::cmd::PHASE_QUEUED,
                "{case}"
            );
        }
    }

    /// A recovery a `Next` asked for just before the client was closed is not
    /// started. A-B: without `poll_flush`'s check a slot refresh is spawned.
    #[tokio::test]
    async fn closed_cluster_flush_action_starts_no_recovery() {
        let address = "127.0.0.1:7000";
        let core = core_with_node(address, RecordingConnection { port: 7000 }, Vec::new());
        let mut connection = Box::pin(Disposable::new(connection_inner(
            core.clone(),
            ConnectionState::PollComplete,
        )));

        // Polled first: MOVED asks for a slot refresh while the client is open.
        let (moved, _moved_receiver) = pending_request(get_cmd());
        connection.in_flight_requests.push(in_flight(
            &core,
            Some(moved),
            address,
            Err(RedisError::from((
                ErrorKind::Moved,
                "test error",
                "1 127.0.0.1:7001".to_owned(),
            ))),
        ));
        // Polled second: the client is killed in the same poll.
        let (closing, _closing_receiver) = pending_request(get_cmd());
        let killing_core = core.clone();
        connection.in_flight_requests.push(Request {
            retry_params: RetryParams::default(),
            request: Some(closing),
            core: core.clone(),
            future: RequestState::Future {
                future: async move {
                    killing_core.conn_lock.write().kill();
                    Ok(Response::Single(Value::Okay))
                }
                .boxed(),
            },
        });

        let waker = futures::task::noop_waker();
        let mut cx = task::Context::from_waker(&waker);
        let _ = connection.as_mut().poll_flush(&mut cx);
        assert!(
            matches!(connection.state, ConnectionState::PollComplete),
            "no recovery starts on a closed client"
        );
    }

    /// A closed client's recovery ends at the next poll: its task is stopped, its
    /// queue fails with `ClientClosed` and no refresh is retried. A-B: without
    /// `poll_recover`'s check each stays in `Recover` with its queue held.
    #[tokio::test]
    async fn closed_cluster_recovery_ends() {
        let address = "127.0.0.1:7000";
        type Recovery = fn() -> RecoverFuture;
        let recoveries: [(&str, Recovery); 4] = [
            ("RefreshingSlots, running", || {
                RecoverFuture::RefreshingSlots(tokio::spawn(std::future::pending()))
            }),
            ("RefreshingSlots, failed", || {
                RecoverFuture::RefreshingSlots(tokio::spawn(async {
                    Err(RedisError::from((ErrorKind::ResponseError, "transient")))
                }))
            }),
            ("ReconnectToInitialNodes", || {
                RecoverFuture::ReconnectToInitialNodes(tokio::spawn(std::future::pending()))
            }),
            ("Reconnect", || {
                RecoverFuture::Reconnect(tokio::spawn(std::future::pending()))
            }),
        ];
        for (case, recovery) in recoveries {
            let core = core_with_node(address, RecordingConnection { port: 7000 }, Vec::new());
            let mut connection =
                connection_inner(core.clone(), ConnectionState::Recover(recovery()));
            let mut receivers = Vec::new();
            for _ in 0..3 {
                let (request, receiver) = pending_request(get_cmd());
                connection.recovery_queue.push_back(request);
                receivers.push(receiver);
            }
            // Let the failed refresh finish, so its retry branch would run.
            tokio::task::yield_now().await;
            core.conn_lock.write().kill();

            let waker = futures::task::noop_waker();
            let mut cx = task::Context::from_waker(&waker);
            assert!(
                matches!(connection.poll_recover(&mut cx), Poll::Ready(Ok(()))),
                "{case}"
            );
            assert!(
                matches!(connection.state, ConnectionState::PollComplete),
                "{case}: recovery ends"
            );
            assert!(connection.recovery_queue.is_empty(), "{case}");
            for mut receiver in receivers {
                assert_client_closed(&mut receiver, case);
            }
            assert!(
                core.slot_refresh_state.last_run.read().await.is_none(),
                "{case}: no refresh ran"
            );
        }
    }

    /// A closed client's slot refresh stops at once, and one that made its
    /// connections before the kill installs none of them. A-B: the first part
    /// retries 3 times without `ClientClosed` in the permanent kinds, and queries
    /// the topology without `refresh_slots`' entry check; the second installs the
    /// new topology without the check under the write guard.
    #[tokio::test]
    async fn closed_cluster_refresh_installs_nothing() {
        let address = "127.0.0.1:7000";
        let core = core_with_node(address, TopologyConnection, Vec::new());
        core.conn_lock.write().kill();

        let queries = TOPOLOGY_QUERIES.load(Ordering::SeqCst);
        let started = std::time::Instant::now();
        let result = ClusterConnInner::refresh_slots_and_subscriptions_with_retries(
            core.clone(),
            &RefreshPolicy::NotThrottable,
            SlotRefreshTrigger::RuntimeRefresh,
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::ClientClosed);
        // The first retry waits at least 400 ms (500 ms base, -20% jitter).
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "a closed refresh is not retried"
        );
        assert_eq!(
            TOPOLOGY_QUERIES.load(Ordering::SeqCst),
            queries,
            "no topology query"
        );
        assert!(core.slot_refresh_state.last_run.read().await.is_none());

        // Past the entry check: the topology names a new node, which is connected
        // and then dropped.
        let result = ClusterConnInner::refresh_slots_inner(
            core.clone(),
            0,
            SlotRefreshTrigger::RuntimeRefresh,
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::ClientClosed);
        assert!(
            TOPOLOGY_QUERIES.load(Ordering::SeqCst) > queries,
            "the topology was queried"
        );
        let connections = core.conn_lock.read();
        assert!(connections.connection_for_address(address).is_some());
        assert!(
            connections
                .connection_for_address("127.0.0.1:7001")
                .is_none(),
            "the container is unchanged"
        );
    }

    /// The kill reaches a node a health-check refresh took out of the map. A-B:
    /// without the kill of each task's held connection, the node isn't killed.
    #[tokio::test]
    async fn kill_reaches_node_held_by_health_check_refresh() {
        let address = "127.0.0.1:7100";
        let core = core_with_node(address, RecordingConnection { port: 7100 }, Vec::new());
        // The single-threaded runtime doesn't run the task before the kill.
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.to_owned())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::HealthCheck,
        )
        .await;
        assert!(
            core.conn_lock
                .read()
                .connection_for_address(address)
                .is_none(),
            "the refresh task holds the node"
        );

        core.conn_lock.write().kill();
        assert!(KILLED_PORTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&7100));
    }

    /// Recovery work started before the kill installs nothing: a reconnect to the
    /// initial nodes whose dial ends after it, and a per-address refresh task; one
    /// started after it doesn't dial. A-B: without the check under the write guard
    /// the initial node is added; without the entry check the reconnect dials;
    /// without the kill clearing in-progress refreshes the refresh task installs its node.
    #[tokio::test]
    async fn closed_cluster_recovery_installs_nothing() {
        let _guard = gated_test_guard().await;
        // The dial to port 6381 parks until released.
        let core = core_with_node(
            "127.0.0.1:7000",
            RecordingConnection { port: 7000 },
            vec!["redis://127.0.0.1:6381".into_connection_info().unwrap()],
        );
        let reconnect = tokio::spawn(ClusterConnInner::reconnect_to_initial_nodes(core.clone()));
        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("the reconnect dials the initial node");
        core.conn_lock.write().kill();
        // User and management connections.
        RELEASE_POISON_CONNECT.add_permits(2);
        tokio::time::timeout(Duration::from_secs(1), reconnect)
            .await
            .expect("the reconnect ends")
            .expect("join");
        assert!(
            core.conn_lock
                .read()
                .connection_for_address("127.0.0.1:6381")
                .is_none(),
            "a closed reconnect added the initial node"
        );
        // Started after the kill, it doesn't dial at all. First drop the permit the
        // second dial above left.
        let _ = tokio::time::timeout(Duration::from_millis(10), POISON_CONNECT_STARTED.notified())
            .await;
        let reconnect = tokio::spawn(ClusterConnInner::reconnect_to_initial_nodes(core.clone()));
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                POISON_CONNECT_STARTED.notified()
            )
            .await
            .is_err(),
            "a reconnect started on a closed client dials"
        );
        reconnect.abort();

        let core = core_with_non_idempotent_resolver();
        let address = "resolved-node:6381".to_owned();
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(address.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), POISON_CONNECT_STARTED.notified())
            .await
            .expect("the refresh task dials the node");
        core.conn_lock.write().kill();
        RELEASE_POISON_CONNECT.add_permits(2);
        // Give a task that survived the kill time to install.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            core.conn_lock
                .read()
                .connection_for_address(&address)
                .is_none(),
            "a refresh task spawned before the kill installed its node"
        );
    }

    // ── a slot refresh and a node the client has lost (#8269) ─────────────────

    /// The management dial to this port waits for `SPLIT_HEALTHY_GATE`.
    const SPLIT_GATED_HEALTHY_PORT: u16 = 7010;
    /// A dial to this port waits for `SPLIT_LOST_GATE`.
    const SPLIT_GATED_LOST_PORT: u16 = 7011;
    static SPLIT_HEALTHY_DIAL_STARTED: Notify = Notify::const_new();
    static SPLIT_HEALTHY_GATE: Semaphore = Semaphore::const_new(0);
    static SPLIT_LOST_GATE: Semaphore = Semaphore::const_new(0);
    /// A connection to `SPLIT_GATED_LOST_PORT` reports this IP.
    const SPLIT_LOST_NODE_IP: [u8; 4] = [10, 0, 0, 11];
    /// A dial to this port fails.
    const SPLIT_FAILING_DIAL_PORT: u16 = 7012;
    /// The first dial to 127.0.0.1:7023, :7024, :7025 or :7026 never finishes; the ports are
    /// recorded here.
    static FIRST_DIAL_HANGS: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    /// A dial to this port fails until `SPLIT_FLAKY_ACCEPTS` is set; dials are counted.
    const SPLIT_FLAKY_PORT: u16 = 7013;
    static SPLIT_FLAKY_ACCEPTS: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static SPLIT_FLAKY_DIALS: AtomicUsize = AtomicUsize::new(0);
    /// A connection whose `first` is this port answers `CLUSTER SLOTS` and fails every other
    /// command, so it fails its health check.
    const SPLIT_BROKEN_PORT: u16 = 7014;
    /// A dial to this port waits for `SPLIT_LATE_GATE`, and the connection reports
    /// `SPLIT_LATE_NODE_IP`.
    const SPLIT_LATE_PORT: u16 = 7016;
    static SPLIT_LATE_GATE: Semaphore = Semaphore::const_new(0);
    const SPLIT_LATE_NODE_IP: [u8; 4] = [10, 0, 0, 16];
    /// A connection to this port fails its health check, as one to `SPLIT_BROKEN_PORT`, and a
    /// dial to it notifies `SPLIT_GATED_BROKEN_DIAL_STARTED` and waits for
    /// `SPLIT_GATED_BROKEN_GATE`.
    const SPLIT_GATED_BROKEN_PORT: u16 = 7015;
    static SPLIT_GATED_BROKEN_DIAL_STARTED: Notify = Notify::const_new();
    static SPLIT_GATED_BROKEN_GATE: Semaphore = Semaphore::const_new(0);
    /// A dial to this port waits for `SPLIT_REMOVED_GATE`; dials are counted.
    const SPLIT_REMOVED_PORT: u16 = 7019;
    static SPLIT_REMOVED_GATE: Semaphore = Semaphore::const_new(0);
    static SPLIT_REMOVED_DIALS: AtomicUsize = AtomicUsize::new(0);

    /// A node of one test below. A dial to `port` is counted, notifies `dial_started`, waits for
    /// `gate` and connects at `ip`. A connection to it fails every command but `CLUSTER SLOTS`
    /// when `broken` is set, so it fails its health check. While `closed` is set, the
    /// connections made to it report their transport closed and fail every command; the next
    /// dial clears it.
    struct GatedNode {
        port: u16,
        ip: [u8; 4],
        broken: bool,
        closed: std::sync::atomic::AtomicBool,
        dials: AtomicUsize,
        dial_started: Notify,
        gate: Semaphore,
    }
    impl GatedNode {
        const fn new(port: u16, ip: [u8; 4], broken: bool) -> Self {
            Self {
                port,
                ip,
                broken,
                closed: std::sync::atomic::AtomicBool::new(false),
                dials: AtomicUsize::new(0),
                dial_started: Notify::const_new(),
                gate: Semaphore::const_new(0),
            }
        }
    }
    static CLOSED_BEFORE_FALLBACK_CHECKED: GatedNode = GatedNode::new(7040, [10, 0, 0, 40], true);
    static CLOSED_BEFORE_FALLBACK_LOST: GatedNode = GatedNode::new(7041, [10, 0, 0, 41], false);
    static CLOSED_BEFORE_INSTALL_CHECKED: GatedNode = GatedNode::new(7042, [10, 0, 0, 42], true);
    static CLOSED_BEFORE_INSTALL_LOST: GatedNode = GatedNode::new(7043, [10, 0, 0, 43], false);
    static REMOVED_LOST_HEALTHY: GatedNode = GatedNode::new(7044, [10, 0, 0, 44], false);
    static REMOVED_LOST_LOST: GatedNode = GatedNode::new(7045, [10, 0, 0, 45], false);
    static UNCHANGED_IP_LOST: GatedNode = GatedNode::new(7046, [10, 0, 0, 46], false);

    fn gated_node(port: u16) -> Option<&'static GatedNode> {
        [
            &CLOSED_BEFORE_FALLBACK_CHECKED,
            &CLOSED_BEFORE_FALLBACK_LOST,
            &CLOSED_BEFORE_INSTALL_CHECKED,
            &CLOSED_BEFORE_INSTALL_LOST,
            &REMOVED_LOST_HEALTHY,
            &REMOVED_LOST_LOST,
            &UNCHANGED_IP_LOST,
        ]
        .into_iter()
        .find(|node| node.port == port)
    }
    /// Each is run once by the next refresh of the core whose id it holds, after that refresh
    /// made its connections and before it installs its topology. One per core, so that tests
    /// running at the same time keep their own.
    #[allow(clippy::type_complexity)]
    static BEFORE_INSTALL_HOOK: Mutex<Vec<(usize, Box<dyn FnOnce() + Send>)>> =
        Mutex::new(Vec::new());

    pub(super) fn before_install_for_test(core_id: usize) {
        let hook = {
            let mut hooks = BEFORE_INSTALL_HOOK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            hooks
                .iter()
                .position(|(id, _)| *id == core_id)
                .map(|index| hooks.swap_remove(index).1)
        };
        if let Some(run) = hook {
            run();
        }
    }

    fn set_before_install_hook<C>(core: &Arc<InnerCore<C>>, run: Box<dyn FnOnce() + Send>) {
        BEFORE_INSTALL_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((Arc::as_ptr(core) as usize, run));
    }

    fn before_install_hook_ran<C>(core: &Arc<InnerCore<C>>) -> bool {
        !BEFORE_INSTALL_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(id, _)| *id == Arc::as_ptr(core) as usize)
    }

    /// A node whose reconnect task and a refresh's fallback dial both dial it. Dials that start
    /// before `fallback` is set are the task's: they wait for `task_gate` and connect at
    /// `task_ip`. Later dials are the refresh's: they notify `fallback_dial_started`, wait for
    /// `fallback_gate`, and fail, or connect at `fallback_ip` when it is set.
    struct RaceNode {
        port: u16,
        task_ip: [u8; 4],
        fallback_ip: Option<[u8; 4]>,
        fallback: std::sync::atomic::AtomicBool,
        task_dials: AtomicUsize,
        task_gate: Semaphore,
        fallback_dial_started: Notify,
        fallback_gate: Semaphore,
    }
    impl RaceNode {
        const fn new(port: u16, task_ip: [u8; 4], fallback_ip: Option<[u8; 4]>) -> Self {
            Self {
                port,
                task_ip,
                fallback_ip,
                fallback: std::sync::atomic::AtomicBool::new(false),
                task_dials: AtomicUsize::new(0),
                task_gate: Semaphore::const_new(0),
                fallback_dial_started: Notify::const_new(),
                fallback_gate: Semaphore::const_new(0),
            }
        }
    }
    /// The refresh's fallback dial to this node fails.
    static SPLIT_RACE_FAILS: RaceNode = RaceNode::new(7017, [10, 0, 0, 17], None);
    /// The refresh's fallback dial to this node succeeds, at another IP than the task's.
    static SPLIT_RACE_SUCCEEDS: RaceNode =
        RaceNode::new(7018, [10, 0, 0, 18], Some([10, 0, 0, 118]));

    fn race_node(port: u16) -> Option<&'static RaceNode> {
        [&SPLIT_RACE_FAILS, &SPLIT_RACE_SUCCEEDS]
            .into_iter()
            .find(|node| node.port == port)
    }
    fn first_dial_started(ports: &[u16]) -> bool {
        let seen = FIRST_DIAL_HANGS.lock().unwrap();
        ports.iter().all(|port| seen.contains(port))
    }

    /// Answers `CLUSTER SLOTS` with slots 0-8191 on 127.0.0.1:`first` and 8192-16383 on
    /// 127.0.0.1:`second`, everything else `OK`. A connection to `HANGING_CONNECT_PORT` never
    /// finishes; one to a gated port waits for its gate.
    #[derive(Clone, Debug)]
    struct SplitTopologyConnection {
        first: u16,
        second: u16,
    }

    impl ConnectionLike for SplitTopologyConnection {
        fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
            if self.is_closed() {
                return Box::pin(async move {
                    Err(RedisError::from(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "test: closed",
                    )))
                });
            }
            let is_slots = cmd
                .get_packed_command()
                .windows(5)
                .any(|window| window == b"SLOTS");
            let shard = |start, end, port: u16| {
                Value::Array(vec![
                    Value::Int(start),
                    Value::Int(end),
                    Value::Array(vec![
                        Value::BulkString(b"127.0.0.1".to_vec().into()),
                        Value::Int(port.into()),
                    ]),
                ])
            };
            let reply = if is_slots {
                Value::Array(vec![
                    shard(0, 8191, self.first),
                    shard(8192, 16383, self.second),
                ])
            } else if self.first == SPLIT_BROKEN_PORT
                || self.first == SPLIT_GATED_BROKEN_PORT
                || gated_node(self.first).is_some_and(|node| node.broken)
            {
                return Box::pin(async move {
                    Err(RedisError::from((ErrorKind::ResponseError, "test: broken")))
                });
            } else {
                Value::Okay
            };
            Box::pin(async move { Ok(reply) })
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            _pipeline: &'a crate::Pipeline,
            _offset: usize,
            count: usize,
            _pipeline_retry_strategy: Option<PipelineRetryStrategy>,
        ) -> RedisFuture<'a, Vec<Value>> {
            Box::pin(async move { Ok(vec![Value::Okay; count]) })
        }

        fn get_db(&self) -> i64 {
            0
        }

        fn is_closed(&self) -> bool {
            gated_node(self.first).is_some_and(|node| node.closed.load(Ordering::SeqCst))
        }
    }

    impl Connect for SplitTopologyConnection {
        fn kill(&self) {}

        fn connect<'a, T>(
            info: T,
            _response_timeout: Duration,
            _connection_timeout: Duration,
            _socket_addr: Option<SocketAddr>,
            _glide_connection_options: GlideConnectionOptions,
        ) -> RedisFuture<'a, (Self, Option<IpAddr>)>
        where
            T: IntoConnectionInfo + Send + 'a,
        {
            Box::pin(async move {
                let info = info.into_connection_info()?;
                let port = match info.addr {
                    ConnectionAddr::Tcp(_, port) | ConnectionAddr::TcpTls { port, .. } => port,
                    ConnectionAddr::Unix(_) => unreachable!("cluster test uses TCP addresses"),
                };
                let first_dial_hangs = (7023..=7026).contains(&port) && {
                    let mut seen = FIRST_DIAL_HANGS.lock().unwrap();
                    let first = !seen.contains(&port);
                    if first {
                        seen.push(port);
                    }
                    first
                };
                if first_dial_hangs {
                    std::future::pending::<()>().await;
                }
                let mut ip = None;
                if let Some(node) = gated_node(port) {
                    node.dials.fetch_add(1, Ordering::SeqCst);
                    node.dial_started.notify_one();
                    node.gate
                        .acquire()
                        .await
                        .expect("test semaphore remains open")
                        .forget();
                    node.closed.store(false, Ordering::SeqCst);
                    ip = Some(IpAddr::from(node.ip));
                }
                if let Some(node) = race_node(port) {
                    if !node.fallback.load(Ordering::SeqCst) {
                        node.task_dials.fetch_add(1, Ordering::SeqCst);
                        node.task_gate
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                        ip = Some(IpAddr::from(node.task_ip));
                    } else {
                        node.fallback_dial_started.notify_one();
                        node.fallback_gate
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                        match node.fallback_ip {
                            Some(fallback_ip) => ip = Some(IpAddr::from(fallback_ip)),
                            None => {
                                return Err(RedisError::from(std::io::Error::new(
                                    std::io::ErrorKind::ConnectionRefused,
                                    "test: connection refused",
                                )))
                            }
                        }
                    }
                }
                match port {
                    HANGING_CONNECT_PORT => std::future::pending::<()>().await,
                    SPLIT_FAILING_DIAL_PORT => {
                        return Err(RedisError::from(std::io::Error::new(
                            std::io::ErrorKind::ConnectionRefused,
                            "test: connection refused",
                        )))
                    }
                    SPLIT_FLAKY_PORT => {
                        SPLIT_FLAKY_DIALS.fetch_add(1, Ordering::SeqCst);
                        if !SPLIT_FLAKY_ACCEPTS.load(Ordering::SeqCst) {
                            return Err(RedisError::from(std::io::Error::new(
                                std::io::ErrorKind::ConnectionRefused,
                                "test: connection refused",
                            )));
                        }
                    }
                    SPLIT_LATE_PORT => {
                        SPLIT_LATE_GATE
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                        ip = Some(IpAddr::from(SPLIT_LATE_NODE_IP));
                    }
                    SPLIT_GATED_HEALTHY_PORT => {
                        SPLIT_HEALTHY_DIAL_STARTED.notify_one();
                        SPLIT_HEALTHY_GATE
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                    }
                    SPLIT_GATED_BROKEN_PORT => {
                        SPLIT_GATED_BROKEN_DIAL_STARTED.notify_one();
                        SPLIT_GATED_BROKEN_GATE
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                    }
                    SPLIT_REMOVED_PORT => {
                        SPLIT_REMOVED_DIALS.fetch_add(1, Ordering::SeqCst);
                        SPLIT_REMOVED_GATE
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                    }
                    SPLIT_GATED_LOST_PORT => {
                        SPLIT_LOST_GATE
                            .acquire()
                            .await
                            .expect("test semaphore remains open")
                            .forget();
                        ip = Some(IpAddr::from(SPLIT_LOST_NODE_IP));
                    }
                    _ => {}
                }
                Ok((
                    Self {
                        first: port,
                        second: port,
                    },
                    ip,
                ))
            })
        }
    }

    /// A core holding the node 127.0.0.1:`first`, which reports the split topology, with a
    /// connection timeout of 2 s, and, unless `lost` is `None`, a reconnect task in progress for
    /// 127.0.0.1:`lost`, which has no connection.
    async fn core_with_split_topology(
        first: u16,
        second: u16,
        lost: Option<u16>,
    ) -> Arc<InnerCore<SplitTopologyConnection>> {
        let core = core_with_node(
            &format!("127.0.0.1:{first}"),
            SplitTopologyConnection { first, second },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        if let Some(lost) = lost {
            ClusterConnInner::trigger_refresh_connection_tasks(
                core.clone(),
                HashSet::from([ClusterAddress::ReadyToDial(format!("127.0.0.1:{lost}"))]),
                RefreshConnectionType::AllConnections,
                ExistingConnection::Ignore,
            )
            .await;
        }
        core
    }

    use crate::cluster_routing::SlotAddr;

    fn primary_for_slot<C>(core: &Arc<InnerCore<C>>, slot: u16) -> Option<String> {
        core.conn_lock
            .read()
            .address_for_route(&Route::new(slot, SlotAddr::Master))
    }

    /// A refresh installs the topology it read without waiting for a node the client has lost:
    /// one with no connection and a reconnect task in progress, whose connects never finish.
    /// The other node keeps its connection, and the lost node's reconnect task is kept. A-B:
    /// without leaving the lost node to its task, the refresh dials it and waits out the 2 s
    /// connection timeout.
    #[tokio::test(start_paused = true)]
    async fn refresh_does_not_wait_for_a_lost_node() {
        let lost = format!("127.0.0.1:{HANGING_CONNECT_PORT}");
        let core =
            core_with_split_topology(7020, HANGING_CONNECT_PORT, Some(HANGING_CONNECT_PORT)).await;

        let start = tokio::time::Instant::now();
        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "the refresh waited {elapsed:?} for the lost node"
        );

        assert_eq!(
            primary_for_slot(&core, 0).as_deref(),
            Some("127.0.0.1:7020")
        );
        assert_eq!(primary_for_slot(&core, 16383), Some(lost.clone()));
        let connections = core.conn_lock.read();
        assert!(connections
            .connection_for_route(&Route::new(0, SlotAddr::Master))
            .is_some());
        assert!(connections.node_for_address(&lost).is_none());
        assert!(
            connections
                .refresh_conn_state
                .refresh_address_in_progress
                .contains_key(&lost),
            "the lost node keeps its reconnect task"
        );
    }

    /// A node new to the topology, with no reconnect task, is connected by the refresh as
    /// before.
    #[tokio::test(start_paused = true)]
    async fn refresh_connects_a_new_node() {
        let core = core_with_split_topology(7021, 7022, None).await;

        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");

        assert_eq!(
            primary_for_slot(&core, 16383).as_deref(),
            Some("127.0.0.1:7022")
        );
        assert!(core
            .conn_lock
            .read()
            .connection_for_address("127.0.0.1:7022")
            .is_some());
    }

    /// When no node of the topology is connected, the refresh dials the lost nodes too, as before, rather than install a topology
    /// with no connection. A-B: without that, neither node is connected after the refresh.
    #[tokio::test(start_paused = true)]
    async fn refresh_dials_lost_nodes_when_none_is_connected() {
        // Connected only to a node the topology no longer names.
        let core = core_with_node(
            "127.0.0.1:7026",
            SplitTopologyConnection {
                first: 7023,
                second: 7024,
            },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        // Both nodes are lost: no connection, and a reconnect task whose first dial never ends.
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([
                ClusterAddress::ReadyToDial("127.0.0.1:7023".to_owned()),
                ClusterAddress::ReadyToDial("127.0.0.1:7024".to_owned()),
            ]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        wait_until("the reconnect tasks dial both nodes", || {
            first_dial_started(&[7023, 7024])
        })
        .await;

        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");

        let connections = core.conn_lock.read();
        for addr in ["127.0.0.1:7023", "127.0.0.1:7024"] {
            assert!(
                connections.connection_for_address(addr).is_some(),
                "{addr} is not connected"
            );
        }
    }

    /// The same when the topology also names a node new to the client, which is neither
    /// connected nor lost, and whose dial fails: the lost node is dialed, so the refresh does
    /// not rely on the new node alone. A-B: with the lost nodes dialed only when every node of
    /// the topology is lost, the lost node is not connected after the refresh.
    #[tokio::test(start_paused = true)]
    async fn refresh_dials_a_lost_node_when_only_a_new_node_shares_the_topology() {
        // Connected only to a node the topology no longer names.
        let core = core_with_node(
            "127.0.0.1:7027",
            SplitTopologyConnection {
                first: 7025,
                second: SPLIT_FAILING_DIAL_PORT,
            },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        // 7025 is lost: no connection, and a reconnect task whose first dial never ends.
        // SPLIT_FAILING_DIAL_PORT is new to the client: no connection and no task.
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial("127.0.0.1:7025".to_owned())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        wait_until("the reconnect task dials the lost node", || {
            first_dial_started(&[7025])
        })
        .await;

        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");

        let connections = core.conn_lock.read();
        assert!(
            connections
                .connection_for_address("127.0.0.1:7025")
                .is_some(),
            "the lost node is not connected"
        );
        assert!(connections
            .connection_for_address(&format!("127.0.0.1:{SPLIT_FAILING_DIAL_PORT}"))
            .is_none());
    }

    /// A lost node whose reconnect task succeeds while the refresh is connecting the other
    /// nodes is in the installed topology with that connection, and the installed slot map
    /// has that connection's IP, not the one the old map had for the node. A-B: without
    /// carrying the task's connection over from the old map, the node has no connection and
    /// no task; without registering its IP, the old map's IP is carried over instead.
    #[tokio::test]
    async fn refresh_keeps_a_lost_node_that_reconnects_during_the_refresh() {
        let lost = format!("127.0.0.1:{SPLIT_GATED_LOST_PORT}");
        let core = core_with_split_topology(
            SPLIT_GATED_HEALTHY_PORT,
            SPLIT_GATED_LOST_PORT,
            Some(SPLIT_GATED_LOST_PORT),
        )
        .await;
        // The current map has the lost node at another IP than its reconnected connection.
        let old_ip = IpAddr::from([10, 0, 0, 1]);
        core.conn_lock.write().slot_map = SlotMap::new(
            vec![
                Slot::new(
                    0,
                    8191,
                    format!("127.0.0.1:{SPLIT_GATED_HEALTHY_PORT}"),
                    vec![],
                ),
                Slot::new(8192, 16383, lost.clone(), vec![]),
            ],
            HashMap::from([(lost.clone(), old_ip)]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );

        let refresh = tokio::spawn(ClusterConnInner::refresh_slots_inner(
            core.clone(),
            0,
            SlotRefreshTrigger::RuntimeRefresh,
        ));
        // The refresh adds the healthy node's management connection, which waits for its gate.
        tokio::time::timeout(
            Duration::from_secs(1),
            SPLIT_HEALTHY_DIAL_STARTED.notified(),
        )
        .await
        .expect("the refresh dials the healthy node");
        // The reconnect task connects the lost node, and puts it in the current map.
        SPLIT_LOST_GATE.add_permits(10);
        tokio::time::timeout(Duration::from_secs(1), async {
            while core.conn_lock.read().node_for_address(&lost).is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the reconnect task connects the lost node");
        SPLIT_HEALTHY_GATE.add_permits(10);
        tokio::time::timeout(Duration::from_secs(1), refresh)
            .await
            .expect("the refresh ends")
            .expect("join")
            .expect("the refresh succeeds");

        assert_eq!(primary_for_slot(&core, 16383), Some(lost.clone()));
        assert!(
            core.conn_lock
                .read()
                .connection_for_address(&lost)
                .is_some(),
            "the lost node's new connection was dropped"
        );
        let connections = core.conn_lock.read();
        assert_eq!(
            connections.slot_map.node_address_for_ip_and_port(
                IpAddr::from(SPLIT_LOST_NODE_IP),
                SPLIT_GATED_LOST_PORT
            ),
            Some(Arc::new(lost.clone())),
            "the slot map does not have the reconnected connection's IP"
        );
        assert_eq!(
            connections
                .slot_map
                .node_address_for_ip_and_port(old_ip, SPLIT_GATED_LOST_PORT),
            None,
            "the slot map kept the old IP"
        );
    }

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} within 1 s"));
    }

    /// A lost node that answers again while its reconnect task sleeps on a long backoff is
    /// connected shortly after a refresh that leaves it to the task: the refresh wakes the task,
    /// which dials at once, as the refresh used to. A-B: without the wake, the task sleeps for
    /// the rest of its 60 s backoff.
    #[tokio::test]
    async fn refresh_wakes_the_reconnect_task_of_a_lost_node() {
        let lost = format!("127.0.0.1:{SPLIT_FLAKY_PORT}");
        let mut core = core_with_node(
            "127.0.0.1:7028",
            SplitTopologyConnection {
                first: 7028,
                second: SPLIT_FLAKY_PORT,
            },
            Vec::new(),
        );
        // Every backoff sleep is 60 s (no jitter).
        Arc::get_mut(&mut core)
            .expect("no other reference yet")
            .glide_connection_options
            .connection_retry_strategy = Some(crate::RetryStrategy::new(2, 30_000, 1, Some(0)));
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(lost.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        // The task's first dial fails, and it goes to sleep.
        wait_until("the reconnect task dials the lost node", || {
            SPLIT_FLAKY_DIALS.load(Ordering::SeqCst) >= 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(core.conn_lock.read().node_for_address(&lost).is_none());

        // The node answers again; a refresh runs with the other node connected.
        SPLIT_FLAKY_ACCEPTS.store(true, Ordering::SeqCst);
        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");
        wait_until("the lost node is connected", || {
            core.conn_lock
                .read()
                .connection_for_address(&lost)
                .is_some()
        })
        .await;
    }

    /// When the topology's only connected node fails its check during the refresh, and the lost
    /// node's task has not connected, the refresh dials the lost node too, as when no node is
    /// lost, rather than install a topology with no connection. A-B: without that fallback, the
    /// lost node is not connected after the refresh.
    #[tokio::test(start_paused = true)]
    async fn refresh_dials_lost_nodes_when_the_connected_node_fails_its_check() {
        // The connected node answers CLUSTER SLOTS and fails its health check, and so does a new
        // connection to it.
        let core = core_with_node(
            &format!("127.0.0.1:{SPLIT_BROKEN_PORT}"),
            SplitTopologyConnection {
                first: SPLIT_BROKEN_PORT,
                second: 7026,
            },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        // 7026 is lost: no connection, and a reconnect task whose first dial never ends.
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial("127.0.0.1:7026".to_owned())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        wait_until("the reconnect task dials the lost node", || {
            first_dial_started(&[7026])
        })
        .await;

        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");

        let connections = core.conn_lock.read();
        assert!(
            connections
                .connection_for_address("127.0.0.1:7026")
                .is_some(),
            "the lost node is not connected"
        );
    }

    /// A lost node whose reconnect task connects after the refresh installed the topology gets
    /// that connection's IP in the installed slot map, not the one the old map had. A-B: without
    /// registering it, the reverse lookup keeps the old IP.
    #[tokio::test]
    async fn reconnect_task_registers_its_connection_ip_after_a_refresh() {
        let lost = format!("127.0.0.1:{SPLIT_LATE_PORT}");
        let core = core_with_split_topology(7030, SPLIT_LATE_PORT, Some(SPLIT_LATE_PORT)).await;
        let old_ip = IpAddr::from([10, 0, 0, 1]);
        core.conn_lock.write().slot_map = SlotMap::new(
            vec![
                Slot::new(0, 8191, "127.0.0.1:7030".to_owned(), vec![]),
                Slot::new(8192, 16383, lost.clone(), vec![]),
            ],
            HashMap::from([(lost.clone(), old_ip)]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );

        ClusterConnInner::refresh_slots_inner(core.clone(), 0, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the refresh succeeds");
        assert!(
            core.conn_lock.read().node_for_address(&lost).is_none(),
            "the task connected before the topology was installed"
        );

        // The task's dial now finishes, at a new IP.
        SPLIT_LATE_GATE.add_permits(10);
        wait_until("the lost node is connected", || {
            core.conn_lock
                .read()
                .connection_for_address(&lost)
                .is_some()
        })
        .await;
        let connections = core.conn_lock.read();
        assert_eq!(
            connections
                .slot_map
                .node_address_for_ip_and_port(IpAddr::from(SPLIT_LATE_NODE_IP), SPLIT_LATE_PORT),
            Some(Arc::new(lost.clone())),
            "the slot map does not have the reconnected connection's IP"
        );
        assert_eq!(
            connections
                .slot_map
                .node_address_for_ip_and_port(old_ip, SPLIT_LATE_PORT),
            None,
            "the slot map kept the old IP"
        );
    }

    /// Runs a refresh in which the topology's only connected node fails its check, so that the
    /// refresh dials the lost node `node` itself, and the lost node's reconnect task connects
    /// after the refresh looked the node up and before that dial ends. Returns the core after
    /// the refresh installed its topology.
    async fn refresh_while_the_task_connects_during_the_fallback(
        node: &'static RaceNode,
    ) -> Arc<InnerCore<SplitTopologyConnection>> {
        let lost = format!("127.0.0.1:{}", node.port);
        let core = core_with_node(
            &format!("127.0.0.1:{SPLIT_BROKEN_PORT}"),
            SplitTopologyConnection {
                first: SPLIT_BROKEN_PORT,
                second: node.port,
            },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(lost.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        // The task dials the user and the management connection; both wait for the task gate.
        wait_until("the reconnect task dials the lost node", || {
            node.task_dials.load(Ordering::SeqCst) >= 2
        })
        .await;
        node.fallback.store(true, Ordering::SeqCst);

        let refresh = tokio::spawn(ClusterConnInner::refresh_slots_inner(
            core.clone(),
            0,
            SlotRefreshTrigger::RuntimeRefresh,
        ));
        tokio::time::timeout(
            Duration::from_secs(1),
            node.fallback_dial_started.notified(),
        )
        .await
        .expect("the refresh dials the lost node itself");
        // The task connects, puts the node in the current map, and ends.
        node.task_gate.add_permits(10);
        wait_until("the reconnect task connects the lost node and ends", || {
            let connections = core.conn_lock.read();
            connections.node_for_address(&lost).is_some()
                && !connections
                    .refresh_conn_state
                    .refresh_address_in_progress
                    .contains_key(&lost)
        })
        .await;
        node.fallback_gate.add_permits(10);
        tokio::time::timeout(Duration::from_secs(1), refresh)
            .await
            .expect("the refresh ends")
            .expect("join")
            .expect("the refresh succeeds");
        core
    }

    /// When the refresh dials a lost node itself because no checked node is usable, and that
    /// dial fails after the node's reconnect task connected, the installed topology has the
    /// task's connection and its IP. A-B: when the refresh forgets the node it dialed, the
    /// installed map has no connection for it, and no task.
    #[tokio::test]
    async fn refresh_keeps_a_task_connection_when_its_own_dial_to_a_lost_node_fails() {
        let node = &SPLIT_RACE_FAILS;
        let lost = format!("127.0.0.1:{}", node.port);
        let core = refresh_while_the_task_connects_during_the_fallback(node).await;

        let connections = core.conn_lock.read();
        let installed = connections
            .node_for_address(&lost)
            .expect("the installed map has the lost node's task connection");
        assert_eq!(
            installed.user_connection.ip,
            Some(IpAddr::from(node.task_ip))
        );
        assert_eq!(
            connections
                .slot_map
                .node_address_for_ip_and_port(IpAddr::from(node.task_ip), node.port),
            Some(Arc::new(lost.clone())),
            "the slot map does not have the task connection's IP"
        );
    }

    /// The same race when the refresh's own dial succeeds: the refresh installs its own
    /// connection, not the task's from the old map. A-B: when the task's connection is carried
    /// over for every lost node, it replaces the refresh's.
    #[tokio::test]
    async fn refresh_keeps_its_own_connection_to_a_lost_node_when_the_task_also_connected() {
        let node = &SPLIT_RACE_SUCCEEDS;
        let lost = format!("127.0.0.1:{}", node.port);
        let fallback_ip = IpAddr::from(node.fallback_ip.expect("the fallback dial succeeds"));
        let core = refresh_while_the_task_connects_during_the_fallback(node).await;

        let connections = core.conn_lock.read();
        let installed = connections
            .node_for_address(&lost)
            .expect("the installed map has the lost node");
        assert_eq!(
            installed.user_connection.ip,
            Some(fallback_ip),
            "the refresh's connection was replaced"
        );
        assert_eq!(
            connections
                .slot_map
                .node_address_for_ip_and_port(fallback_ip, node.port),
            Some(Arc::new(lost.clone()))
        );
    }

    /// The topology's only connected node fails its check, and the lost node's reconnect task
    /// connects while that check runs, so the refresh does not dial the lost node itself. A
    /// LOADING error from the lost node, handled before the refresh installs its topology,
    /// removes the task's connection. The refresh then fails rather than install a topology with
    /// no connection, and its retry, which finds the node with neither a connection nor a task,
    /// connects it. A-B: without the recheck at install, the refresh reports success with no
    /// connection in the installed map.
    #[tokio::test]
    async fn refresh_retries_when_a_skipped_lost_nodes_connection_is_removed_before_install() {
        let lost = format!("127.0.0.1:{SPLIT_REMOVED_PORT}");
        let core = core_with_node(
            &format!("127.0.0.1:{SPLIT_GATED_BROKEN_PORT}"),
            SplitTopologyConnection {
                first: SPLIT_GATED_BROKEN_PORT,
                second: SPLIT_REMOVED_PORT,
            },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(lost.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        // The task dials the user and the management connection; both wait for the gate.
        wait_until("the reconnect task dials the lost node", || {
            SPLIT_REMOVED_DIALS.load(Ordering::SeqCst) >= 2
        })
        .await;

        let refresh = tokio::spawn(ClusterConnInner::refresh_slots_inner(
            core.clone(),
            0,
            SlotRefreshTrigger::RuntimeRefresh,
        ));
        // The refresh left the lost node to its task and dials the connected node, whose
        // connection failed its check; the dial waits for its gate.
        tokio::time::timeout(
            Duration::from_secs(1),
            SPLIT_GATED_BROKEN_DIAL_STARTED.notified(),
        )
        .await
        .expect("the refresh dials the connected node");
        // The task connects, puts the node in the current map, and ends.
        SPLIT_REMOVED_GATE.add_permits(100);
        wait_until("the reconnect task connects the lost node and ends", || {
            let connections = core.conn_lock.read();
            connections.node_for_address(&lost).is_some()
                && !connections
                    .refresh_conn_state
                    .refresh_address_in_progress
                    .contains_key(&lost)
        })
        .await;
        // Before the install, a LOADING error from the lost node, which the current map does not
        // know as a primary, removes its connection.
        let weak_core = Arc::downgrade(&core);
        let removed = lost.clone();
        set_before_install_hook(
            &core,
            Box::new(move || {
                let core = weak_core.upgrade().expect("the core is alive");
                let retry_params = core.cluster_params.read().retry_params.clone();
                ClusterConnInner::handle_loading_error(core, removed, 0, retry_params)
                    .now_or_never()
                    .expect("a replica's LOADING error is handled at once");
            }),
        );
        SPLIT_GATED_BROKEN_GATE.add_permits(100);
        let result = tokio::time::timeout(Duration::from_secs(1), refresh)
            .await
            .expect("the refresh ends")
            .expect("join");
        assert!(
            before_install_hook_ran(&core),
            "the LOADING error was handled before the install"
        );
        assert_eq!(
            SPLIT_REMOVED_DIALS.load(Ordering::SeqCst),
            2,
            "the refresh dialed the lost node itself"
        );
        // The error is one the production retry loop retries: it stops on the kinds it treats as
        // permanent (AllConnectionsUnavailable, PermissionDenied, AuthenticationFailed,
        // ClientClosed), and the retry below would then not happen.
        match result {
            Err(err) => assert_eq!(
                err.kind(),
                ErrorKind::IoError,
                "the refresh failed with an error the retry loop does not retry: {err:?}"
            ),
            Ok(()) => panic!(
                "the refresh reported success, with {} connection(s) in the installed map",
                core.conn_lock.read().len()
            ),
        }
        assert!(
            core.conn_lock.read().node_for_address(&lost).is_none(),
            "the removed connection was put back"
        );

        // The retry dials the node, which has neither a connection nor a task now.
        ClusterConnInner::refresh_slots_inner(core.clone(), 1, SlotRefreshTrigger::RuntimeRefresh)
            .await
            .expect("the retry succeeds");
        assert_eq!(primary_for_slot(&core, 16383), Some(lost.clone()));
        assert!(
            core.conn_lock
                .read()
                .connection_for_address(&lost)
                .is_some(),
            "the lost node is not connected after the retry"
        );
    }

    /// Starts a refresh of a core holding `checked`, whose topology is `checked` and `lost`, with
    /// a reconnect task in progress for `lost`, after the task dialed it; waits until the refresh
    /// dials `checked` and the task then connects `lost` and ends. Returns the core and the
    /// refresh, which waits for `checked`'s gate.
    async fn refresh_after_a_lost_node_reconnects(
        checked: &'static GatedNode,
        lost: &'static GatedNode,
    ) -> (
        Arc<InnerCore<SplitTopologyConnection>>,
        tokio::task::JoinHandle<RedisResult<()>>,
    ) {
        let lost_addr = format!("127.0.0.1:{}", lost.port);
        let core = core_with_node(
            &format!("127.0.0.1:{}", checked.port),
            SplitTopologyConnection {
                first: checked.port,
                second: lost.port,
            },
            Vec::new(),
        );
        core.cluster_params.write().connection_timeout = Duration::from_secs(2);
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(lost_addr.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        // The task dials the user and the management connection; both wait for the gate.
        wait_until("the reconnect task dials the lost node", || {
            lost.dials.load(Ordering::SeqCst) >= 2
        })
        .await;
        let refresh = tokio::spawn(ClusterConnInner::refresh_slots_inner(
            core.clone(),
            0,
            SlotRefreshTrigger::RuntimeRefresh,
        ));
        // The refresh left the lost node to its task and dials the checked node (a broken node's
        // new connection, or a healthy node's management connection); the dial waits.
        tokio::time::timeout(Duration::from_secs(1), checked.dial_started.notified())
            .await
            .expect("the refresh dials the checked node");
        lost.gate.add_permits(100);
        wait_until("the reconnect task connects the lost node and ends", || {
            let connections = core.conn_lock.read();
            connections.node_for_address(&lost_addr).is_some()
                && !connections
                    .refresh_conn_state
                    .refresh_address_in_progress
                    .contains_key(&lost_addr)
        })
        .await;
        (core, refresh)
    }

    /// The topology's only connected node fails its check, and the lost node's task connects
    /// while that check runs, and its connection's transport then closes, before the refresh
    /// decides whether to dial the lost node itself. The refresh dials it, as when the task has
    /// not connected, rather than rely on the closed connection. A-B: when the decision looks
    /// only at whether the map has the task's connection, the refresh does not dial the node and
    /// installs the closed connection.
    #[tokio::test]
    async fn refresh_dials_a_lost_node_whose_task_connection_closed() {
        let (checked, lost) = (
            &CLOSED_BEFORE_FALLBACK_CHECKED,
            &CLOSED_BEFORE_FALLBACK_LOST,
        );
        let lost_addr = format!("127.0.0.1:{}", lost.port);
        let (core, refresh) = refresh_after_a_lost_node_reconnects(checked, lost).await;
        lost.closed.store(true, Ordering::SeqCst);
        checked.gate.add_permits(100);
        tokio::time::timeout(Duration::from_secs(1), refresh)
            .await
            .expect("the refresh ends")
            .expect("join")
            .expect("the refresh succeeds");

        assert!(
            lost.dials.load(Ordering::SeqCst) > 2,
            "the refresh did not dial the lost node whose task connection closed ({} dials, the task's)",
            lost.dials.load(Ordering::SeqCst)
        );
        assert_eq!(primary_for_slot(&core, 16383), Some(lost_addr.clone()));
        assert!(core
            .conn_lock
            .read()
            .connection_for_address(&lost_addr)
            .is_some());
    }

    /// The same, but the task's connection closes after the refresh decided not to dial the lost
    /// node and before it installs its topology. The refresh fails with an error its retry loop
    /// retries, rather than install the closed connection as the only one. A-B: when the install
    /// checks only that the map has the task's connection, the refresh reports success.
    #[tokio::test]
    async fn refresh_retries_when_a_skipped_lost_nodes_connection_closes_before_install() {
        let (checked, lost) = (&CLOSED_BEFORE_INSTALL_CHECKED, &CLOSED_BEFORE_INSTALL_LOST);
        let (core, refresh) = refresh_after_a_lost_node_reconnects(checked, lost).await;
        set_before_install_hook(
            &core,
            Box::new(|| {
                CLOSED_BEFORE_INSTALL_LOST
                    .closed
                    .store(true, Ordering::SeqCst)
            }),
        );
        checked.gate.add_permits(100);
        let result = tokio::time::timeout(Duration::from_secs(1), refresh)
            .await
            .expect("the refresh ends")
            .expect("join");
        assert!(
            lost.closed.load(Ordering::SeqCst),
            "the connection closed before the install"
        );
        assert_eq!(
            lost.dials.load(Ordering::SeqCst),
            2,
            "the refresh dialed the lost node itself"
        );
        match result {
            Err(err) => assert_eq!(
                err.kind(),
                ErrorKind::IoError,
                "the refresh failed with an error the retry loop does not retry: {err:?}"
            ),
            Ok(()) => panic!(
                "the refresh reported success, installing {} connection(s), all closed",
                core.conn_lock.read().len()
            ),
        }
    }

    /// The new topology names a lost node that the current one does not know as a primary. Its
    /// reconnect task connects during the refresh and ends, and a LOADING error then removes its
    /// connection before the install, while another node passed its check. The refresh starts a
    /// new reconnect task for the node, which connects it, rather than install the node with
    /// neither a connection nor a task. A-B: without that, the node stays unconnected.
    #[tokio::test]
    async fn refresh_reconnects_a_lost_node_whose_connection_was_removed_before_install() {
        let (checked, lost) = (&REMOVED_LOST_HEALTHY, &REMOVED_LOST_LOST);
        let lost_addr = format!("127.0.0.1:{}", lost.port);
        let (core, refresh) = refresh_after_a_lost_node_reconnects(checked, lost).await;
        let weak_core = Arc::downgrade(&core);
        let removed = lost_addr.clone();
        set_before_install_hook(
            &core,
            Box::new(move || {
                let core = weak_core.upgrade().expect("the core is alive");
                let retry_params = core.cluster_params.read().retry_params.clone();
                ClusterConnInner::handle_loading_error(core, removed, 0, retry_params)
                    .now_or_never()
                    .expect("a replica's LOADING error is handled at once");
            }),
        );
        checked.gate.add_permits(100);
        tokio::time::timeout(Duration::from_secs(1), refresh)
            .await
            .expect("the refresh ends")
            .expect("join")
            .expect("the refresh succeeds");
        assert!(
            before_install_hook_ran(&core),
            "the LOADING error was handled before the install"
        );
        assert_eq!(primary_for_slot(&core, 16383), Some(lost_addr.clone()));
        wait_until("the lost node is connected again", || {
            core.conn_lock
                .read()
                .connection_for_address(&lost_addr)
                .is_some()
        })
        .await;
        assert!(lost.dials.load(Ordering::SeqCst) > 2);
    }

    /// A reconnect task whose connection reports the IP the slot map already has for its node
    /// leaves the slot map's IP and port index as it was. Here that IP and port are shared with
    /// another address, so the index still resolves them to no node, and the node keeps its IP.
    #[tokio::test]
    async fn reconnect_task_at_an_unchanged_ip_keeps_the_ip_index() {
        let node = &UNCHANGED_IP_LOST;
        let lost = format!("127.0.0.1:{}", node.port);
        let alias = format!("node.example:{}", node.port);
        let ip = IpAddr::from(node.ip);
        let core = core_with_node(
            "127.0.0.1:7047",
            SplitTopologyConnection {
                first: 7047,
                second: node.port,
            },
            Vec::new(),
        );
        core.conn_lock.write().slot_map = SlotMap::new(
            vec![
                Slot::new(0, 8191, lost.clone(), vec![alias.clone()]),
                Slot::new(8192, 16383, "127.0.0.1:7047".to_owned(), vec![]),
            ],
            HashMap::from([(lost.clone(), ip), (alias.clone(), ip)]),
            ReadFromReplicaStrategy::AlwaysFromPrimary,
        );
        assert_eq!(
            core.conn_lock
                .read()
                .slot_map
                .node_address_for_ip_and_port(ip, node.port),
            None
        );
        ClusterConnInner::trigger_refresh_connection_tasks(
            core.clone(),
            HashSet::from([ClusterAddress::ReadyToDial(lost.clone())]),
            RefreshConnectionType::AllConnections,
            ExistingConnection::Ignore,
        )
        .await;
        node.gate.add_permits(100);
        wait_until("the reconnect task connects the node", || {
            core.conn_lock
                .read()
                .connection_for_address(&lost)
                .is_some()
        })
        .await;
        let connections = core.conn_lock.read();
        assert_eq!(
            connections
                .slot_map
                .node_address_for_ip_and_port(ip, node.port),
            None,
            "the shared IP and port resolve to one node"
        );
        assert_eq!(
            connections
                .slot_map
                .nodes_map()
                .get(&lost)
                .and_then(|entry| entry.0),
            Some(ip)
        );
    }
}
