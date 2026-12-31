// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use super::rdma_connection::GlideConnection;
use super::{NodeAddress, TlsMode};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use futures_intrusive::sync::ManualResetEvent;
use glide_logger::{log_debug, log_error, log_trace, log_warn};
use glide_telemetry::Telemetry;
use redis::aio::{DisconnectNotifier, MultiplexedConnection};
use redis::{
    AddressResolver, ErrorKind, GlideConnectionOptions, PushInfo, RedisConnectionInfo, RedisError,
    RedisResult, RetryStrategy,
};
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::sync::{RwLock, RwLockReadGuard};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::task;
use tokio::time::timeout;
use tokio_retry2::{Retry, RetryError};

use super::{run_with_timeout, types::DEFAULT_CONNECTION_TIMEOUT};

const WRITE_LOCK_ERR: &str = "Failed to acquire the write lock";
const READ_LOCK_ERR: &str = "Failed to acquire the read lock";

/// The reason behind the call to `reconnect()`
#[derive(PartialEq, Eq, Debug, Clone)]
pub enum ReconnectReason {
    /// A connection was dropped (for any reason)
    ConnectionDropped,
    /// Connection creation error
    CreateError,
}

/// Token handle to the IAM token cache for use during reconnection.
///
/// Holds shared references to the cached token, its creation timestamp, and the
/// IAM configuration needed to generate a fresh token on demand. On every
/// reconnection attempt the handle returns the best available token — refreshing
/// it via SigV4 signing when the current one has expired — so the AUTH command
/// always uses valid credentials without requiring a reference back to the full
/// `IAMTokenManager`.
#[derive(Clone)]
pub struct IAMTokenHandle {
    /// Shared cached IAM token (same `Arc` owned by `IAMTokenManager`).
    pub(crate) cached_token: Arc<tokio::sync::RwLock<String>>,
    /// When the cached token was last generated or refreshed.
    pub(crate) token_created_at: Arc<tokio::sync::RwLock<tokio::time::Instant>>,
    /// IAM configuration (cluster name, region, etc.) for on-demand token generation.
    pub(crate) iam_token_state: crate::iam::IamTokenState,
}

impl IAMTokenHandle {
    /// Returns the best available token, refreshing it first if expired.
    ///
    /// If the token has expired, attempts to generate a fresh one via SigV4.
    /// On refresh failure, falls back to the existing cached token so that
    /// the password is always updated on every reconnection attempt.
    /// Returns `None` only if the cache is completely empty.
    pub(crate) async fn get_valid_token_inner(&self) -> Option<String> {
        use crate::iam::TOKEN_TTL_SECONDS;

        let is_expired = {
            let ts = self.token_created_at.read().await;
            ts.elapsed() >= std::time::Duration::from_secs(TOKEN_TTL_SECONDS)
        };

        if is_expired {
            glide_logger::log_info(
                "IAM reconnect",
                "Token expired, generating a fresh token before reconnection",
            );
            match crate::iam::IAMTokenManager::generate_token_with_backoff(&self.iam_token_state)
                .await
            {
                Ok(new_token) => {
                    {
                        let mut guard = self.cached_token.write().await;
                        *guard = new_token.clone();
                    }
                    {
                        let mut ts = self.token_created_at.write().await;
                        *ts = tokio::time::Instant::now();
                    }
                    return Some(new_token);
                }
                Err(_err) => {
                    // Do not include err in the log message — it may contain credential
                    // material from the user's GlideCredentialProvider implementation.
                    glide_logger::log_error(
                        "IAM reconnect",
                        "Failed to generate fresh IAM token. \
                         Using cached token. Check your GlideCredentialProvider implementation.",
                    );
                    // Fall through to return the cached (possibly expired) token
                }
            }
        }

        let guard = self.cached_token.read().await;
        let token = guard.clone();
        if token.is_empty() { None } else { Some(token) }
    }
}

#[async_trait::async_trait]
impl redis::IAMTokenProvider for IAMTokenHandle {
    async fn get_valid_token(&self) -> Option<String> {
        self.get_valid_token_inner().await
    }
}

/// The object that is used in order to recreate a connection after a disconnect.
struct ConnectionBackend {
    /// This signal is reset when a connection disconnects, and set when a new `ConnectionState` has been set with a `Connected` state.
    connection_available_signal: ManualResetEvent,
    /// Information needed in order to create a new connection.
    connection_info: RwLock<redis::Client>,
    /// Once this flag is set, the internal connection needs no longer try to reconnect to the server, because all the outer clients were dropped.
    client_dropped_flagged: AtomicBool,
    /// Notified by [`ReconnectingConnection::kill`], so a reconnect probing its new
    /// connection closes it instead of waiting for the probe's reply.
    kill_notify: Notify,
    /// Optional handle to the IAM token cache for refreshing the password before reconnection.
    iam_token_handle: Option<IAMTokenHandle>,
    /// Optional handle to the reloaded mTLS certificate cache for refreshing the
    /// client TLS params before reconnection.
    cert_material_handle: Option<crate::tls_reload::CertReloadHandle>,
    /// The server's reason for rejecting the last reconnect attempt's credentials (WRONGPASS,
    /// NOAUTH), while the reconnect keeps trying. Waiting and new requests fail with it at once
    /// instead of waiting for a connection that the same credentials cannot open. `None` while
    /// connected, after an attempt that failed for another reason, and after a password update.
    reconnect_rejection: Mutex<Option<String>>,
    /// Set with `reconnect_rejection` and cleared when it is dropped, so a password update
    /// skips the lock when nothing was recorded. It may stay set after a reconnect succeeds.
    may_hold_rejection: AtomicBool,
}

impl ConnectionBackend {
    /// Records why a reconnect attempt with `attempted` failed. A credentials rejection wakes the
    /// requests waiting for the reconnect, so they fail with it; any other failure makes them wait
    /// again. A rejection of credentials replaced during the attempt is not recorded.
    fn note_failed_reconnect(&self, error: &RedisError, attempted: &redis::Client) {
        let mut rejection = self.reconnect_rejection.lock().unwrap();
        if !is_credentials_rejection(error) {
            self.forget_reconnect_rejection(&mut rejection);
            return;
        }
        let attempted = &attempted.get_connection_info().redis;
        let current = self.get_backend_client();
        let current = &current.get_connection_info().redis;
        if attempted.password == current.password && attempted.username == current.username {
            // Stored under the `connection_info` read guard, so a password update, which takes
            // the write lock first, sees it.
            self.may_hold_rejection.store(true, Ordering::Relaxed);
            *rejection = Some(error.to_string());
            self.connection_available_signal.set();
        }
    }

    /// Drops a recorded rejection, so requests wait for the reconnect again.
    fn forget_reconnect_rejection(&self, rejection: &mut Option<String>) {
        self.may_hold_rejection.store(false, Ordering::Relaxed);
        if rejection.take().is_some() && !self.client_dropped_flagged.load(Ordering::Relaxed) {
            self.connection_available_signal.reset();
        }
    }

    /// The error a request gets while the server rejects the reconnect's credentials.
    fn reconnect_rejection_error(&self) -> Option<RedisError> {
        let rejection = self.reconnect_rejection.lock().unwrap();
        rejection.as_ref().map(|reason| {
            RedisError::from((
                ErrorKind::AuthenticationFailed,
                "The server rejected the reconnect",
                reason.clone(),
            ))
        })
    }
}

/// Whether the server rejected the connection's credentials, which retrying with the same
/// credentials cannot fix.
fn is_credentials_rejection(error: &RedisError) -> bool {
    if error.kind() == ErrorKind::AuthenticationFailed {
        return true;
    }
    let text = error.to_string();
    text.contains("NOAUTH") || text.contains("WRONGPASS")
}

/// State of the current connection. Allows the user to use a connection only when a reconnect isn't in progress or has failed.
enum ConnectionState {
    /// A connection has been established.
    Connected(GlideConnection),
    /// There's a reconnection effort on the way, no need to try reconnecting again.
    Reconnecting,
    /// Initial state of connection when no connection was created during initialization.
    InitializedDisconnected,
}

struct InnerReconnectingConnection {
    state: Mutex<ConnectionState>,
    /// Lock-free mirror of `state` for the command path: `Some(conn)` only while
    /// `state` is `Connected(conn)`; `kill` empties it and leaves `state` `Connected`.
    /// Written in the same critical section as `state` (`InnerReconnectingConnection::new`,
    /// the two transitions in `reconnect`, and `kill`), so a load after a transition
    /// sees it. A reader that loaded the connection just before `reconnect` keeps
    /// using that `Arc` for its one send, the same window as the per-command clone
    /// this replaces (the send fails on the dead connection and is reported as
    /// before). It lets
    /// [`ReconnectingConnection::get_shared_connection`] skip the
    /// `ManualResetEvent` wait, the `state` mutex and the `GlideConnection` clone
    /// on every command.
    live: ArcSwapOption<GlideConnection>,
    /// Connections a reconnect took out of `live`. A send waiting on one holds its
    /// `Arc`, so it stays open until the reply; `kill` closes any still alive.
    /// Locked only while holding `state`.
    replaced: Mutex<Vec<Weak<GlideConnection>>>,
    backend: ConnectionBackend,
    /// Whether this connection is in `total_connections`, so it is counted out once
    /// and only after it was counted in.
    counted: AtomicBool,
}

impl InnerReconnectingConnection {
    fn new(state: ConnectionState, backend: ConnectionBackend) -> Self {
        let live = match &state {
            ConnectionState::Connected(connection) => {
                ArcSwapOption::from_pointee(connection.clone())
            }
            ConnectionState::Reconnecting | ConnectionState::InitializedDisconnected => {
                ArcSwapOption::empty()
            }
        };
        let connected = matches!(state, ConnectionState::Connected(_));
        let inner = Self {
            state: Mutex::new(state),
            live,
            replaced: Mutex::new(Vec::new()),
            backend,
            counted: AtomicBool::new(false),
        };
        if connected {
            inner.count_in();
        }
        inner
    }

    fn count_in(&self) {
        if !self.counted.swap(true, Ordering::Relaxed) {
            Telemetry::incr_total_connections(1);
        }
    }

    fn count_out(&self) {
        if self.counted.swap(false, Ordering::Relaxed) {
            Telemetry::decr_total_connections(1);
        }
    }
}

impl Drop for InnerReconnectingConnection {
    /// Covers a connection dropped without `mark_as_dropped`, such as one from a
    /// client creation that was cancelled.
    fn drop(&mut self) {
        self.count_out();
    }
}

#[derive(Clone)]
pub(super) struct ReconnectingConnection {
    inner: Arc<InnerReconnectingConnection>,
    connection_options: GlideConnectionOptions,
}

impl fmt::Debug for ReconnectingConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.node_address())
    }
}

async fn get_multiplexed_connection(
    client: &redis::Client,
    connection_options: &GlideConnectionOptions,
) -> RedisResult<GlideConnection> {
    run_with_timeout(
        Some(
            connection_options
                .connection_timeout
                .unwrap_or(DEFAULT_CONNECTION_TIMEOUT),
        ),
        async {
            let connection = client
                .get_multiplexed_async_connection(connection_options.clone())
                .await?;
            Ok(open_glide_connection(
                client,
                connection_options,
                connection,
            ))
        },
    )
    .await
}

/// Pair a fresh connection with the fabric its RDMA session will be opened on.
///
/// The RDMA session is opened with a `BLOB.RDMA_HELLO` by the first transfer requested.
/// When a connection is replaced, the RDMA session goes too, it does not inherit
/// the old one. There should be only one `BLOB.RDMA_HELLO` per RESP connection.
#[cfg(feature = "rdma")]
fn open_glide_connection(
    client: &redis::Client,
    connection_options: &GlideConnectionOptions,
    connection: MultiplexedConnection,
) -> GlideConnection {
    let node = client.get_connection_info().addr.to_string();
    GlideConnection::open(connection, connection_options.rdma_fabric.clone(), &node)
}

#[cfg(not(feature = "rdma"))]
fn open_glide_connection(
    _client: &redis::Client,
    _connection_options: &GlideConnectionOptions,
    connection: MultiplexedConnection,
) -> GlideConnection {
    connection
}

#[derive(Clone)]
struct TokioDisconnectNotifier {
    disconnect_notifier: Arc<Notify>,
}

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

impl TokioDisconnectNotifier {
    fn new() -> TokioDisconnectNotifier {
        TokioDisconnectNotifier {
            disconnect_notifier: Arc::new(Notify::new()),
        }
    }
}

// The Err variant is large because it hands the connection back for the caller to retry
// on. Boxing it would change the error type at every call site.
// TODO: Box the Err payload and drop this allow - https://github.com/valkey-io/valkey-glide/issues/6819
#[allow(clippy::result_large_err)]
#[allow(clippy::too_many_arguments)]
async fn create_connection(
    connection_backend: ConnectionBackend,
    retry_strategy: RetryStrategy,
    push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    discover_az: bool,
    connection_timeout: Duration,
    tcp_nodelay: bool,
    pubsub_synchronizer: Option<Arc<dyn crate::pubsub::PubSubSynchronizer>>,
    _rdma_fabric: Option<crate::rdma::Fabric>,
) -> Result<ReconnectingConnection, Box<(ReconnectingConnection, RedisError)>> {
    let client = {
        let guard = connection_backend
            .connection_info
            .read()
            .expect(READ_LOCK_ERR);
        guard.clone()
    };

    let connection_options = GlideConnectionOptions {
        #[cfg(feature = "rdma")]
        rdma_fabric: _rdma_fabric.map(crate::rdma::Fabric::opened),
        push_sender,
        disconnect_notifier: Some::<Box<dyn DisconnectNotifier>>(Box::new(
            TokioDisconnectNotifier::new(),
        )),
        discover_az,
        connection_timeout: Some(connection_timeout),
        connection_retry_strategy: Some(retry_strategy),
        tcp_nodelay,
        pubsub_synchronizer,
        iam_token_provider: None,
        cert_params_provider: None,
    };

    // Wrap retry loop in timeout so total time respects connection_timeout
    let action = || async {
        client
            .get_multiplexed_async_connection(connection_options.clone())
            .await
            .map(|connection| open_glide_connection(&client, &connection_options, connection))
            .map_err(|e| {
                // Don't retry errors that won't resolve with retries
                let is_permanent = matches!(
                    e.kind(),
                    redis::ErrorKind::InvalidClientConfig | redis::ErrorKind::RESP3NotSupported
                ) || is_credentials_rejection(&e)
                    || e.is_tls_certificate_error();
                if is_permanent {
                    RetryError::permanent(e)
                } else {
                    RetryError::transient(e)
                }
            })
    };
    let retry_future = Retry::spawn(retry_strategy.get_bounded_backoff_dur_iterator(), action);
    let result = timeout(connection_timeout, retry_future).await;

    match result {
        Ok(Ok(connection)) => {
            log_debug(
                "connection creation",
                format!(
                    "Connection to {} created",
                    connection_backend
                        .get_backend_client()
                        .get_connection_info()
                        .addr
                ),
            );
            Ok(ReconnectingConnection {
                inner: Arc::new(InnerReconnectingConnection::new(
                    ConnectionState::Connected(connection),
                    connection_backend,
                )),
                connection_options,
            })
        }
        err => {
            let err: RedisError = match err {
                Ok(Err(e)) => e,
                _ => std::io::Error::from(std::io::ErrorKind::TimedOut).into(),
            };
            log_warn(
                "connection creation",
                format!(
                    "Failed connecting to {}, due to {err}",
                    connection_backend
                        .get_backend_client()
                        .get_connection_info()
                        .addr
                ),
            );
            let connection = ReconnectingConnection {
                inner: Arc::new(InnerReconnectingConnection::new(
                    ConnectionState::InitializedDisconnected,
                    connection_backend,
                )),
                connection_options,
            };
            connection.reconnect(ReconnectReason::CreateError);
            Err(Box::new((connection, err)))
        }
    }
}

// tls_params should be only set if tls_mode is SecureTls
// this should be validated before calling this function
fn get_client(
    address: &NodeAddress,
    tls_mode: TlsMode,
    redis_connection_info: redis::RedisConnectionInfo,
    tls_params: Option<redis::TlsConnParams>,
    address_resolver: Option<&std::sync::Arc<dyn super::AddressResolver>>,
) -> redis::Client {
    let connection_info = super::get_connection_info(
        address,
        tls_mode,
        redis_connection_info,
        tls_params,
        address_resolver,
    );
    redis::Client::open(connection_info).unwrap() // can unwrap, because [open] fails only on trying to convert input to ConnectionInfo, and we pass ConnectionInfo.
}

impl ConnectionBackend {
    /// Returns a read-only reference to the client's connection information
    fn get_backend_client(&self) -> RwLockReadGuard<'_, redis::Client> {
        self.connection_info.read().expect(READ_LOCK_ERR)
    }
}

impl ReconnectingConnection {
    // Large Err for the same reason as create_connection, and boxing it would change the
    // error type at every call site.
    // TODO: Box the Err payload and drop this allow - https://github.com/valkey-io/valkey-glide/issues/6819
    #[allow(clippy::result_large_err)]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn new(
        address: &NodeAddress,
        connection_retry_strategy: RetryStrategy,
        redis_connection_info: RedisConnectionInfo,
        tls_mode: TlsMode,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
        discover_az: bool,
        connection_timeout: Duration,
        tls_params: Option<redis::TlsConnParams>,
        tcp_nodelay: bool,
        pubsub_synchronizer: Option<Arc<dyn crate::pubsub::PubSubSynchronizer>>,
        address_resolver: Option<&std::sync::Arc<dyn AddressResolver>>,
        iam_token_handle: Option<IAMTokenHandle>,
        cert_material_handle: Option<crate::tls_reload::CertReloadHandle>,
        rdma_fabric: Option<crate::rdma::Fabric>,
    ) -> Result<ReconnectingConnection, Box<(ReconnectingConnection, RedisError)>> {
        log_debug(
            "connection creation",
            format!("Attempting connection to {address}"),
        );

        let connection_info = get_client(
            address,
            tls_mode,
            redis_connection_info,
            tls_params,
            address_resolver,
        );
        let backend = ConnectionBackend {
            connection_info: RwLock::new(connection_info),
            connection_available_signal: ManualResetEvent::new(true),
            client_dropped_flagged: AtomicBool::new(false),
            kill_notify: Notify::new(),
            iam_token_handle,
            cert_material_handle,
            reconnect_rejection: Mutex::new(None),
            may_hold_rejection: AtomicBool::new(false),
        };
        create_connection(
            backend,
            connection_retry_strategy,
            push_sender,
            discover_az,
            connection_timeout,
            tcp_nodelay,
            pubsub_synchronizer,
            rdma_fabric,
        )
        .await
    }

    pub(crate) fn node_address(&self) -> String {
        self.inner
            .backend
            .get_backend_client()
            .get_connection_info()
            .addr
            .to_string()
    }

    pub(super) fn is_dropped(&self) -> bool {
        self.inner
            .backend
            .client_dropped_flagged
            .load(Ordering::Relaxed)
    }

    pub(super) fn mark_as_dropped(&self) {
        // Under the state lock, so a reconnect that completes meanwhile is either counted
        // in before this counts it out, or sees the flag and is never counted in.
        let _state = self.inner.state.lock().unwrap();
        let was_dropped = self
            .inner
            .backend
            .client_dropped_flagged
            .swap(true, Ordering::Relaxed);
        if !was_dropped {
            // Update the telemetry for each connection that is dropped. A dropped connection
            // will not be re-connected, so update the telemetry here
            self.inner.count_out();
        }
    }

    /// Marks the connection dropped and closes its socket now, without waiting for
    /// replies in flight, so the server drops a command blocked on it.
    pub(super) fn kill(&self) {
        self.mark_as_dropped();
        {
            let guard = self.inner.state.lock().unwrap();
            // Sends read `live` without the lock; clear it so a cache hit can't bypass the kill.
            self.inner.live.store(None);
            if let ConnectionState::Connected(connection) = &*guard {
                connection.kill();
            }
            for old in self.inner.replaced.lock().unwrap().drain(..) {
                if let Some(old) = old.upgrade() {
                    old.kill();
                }
            }
        }
        self.inner.backend.kill_notify.notify_waiters();
        // Wake sends waiting for a reconnect that will not happen, so they fail.
        self.inner.backend.connection_available_signal.set();
    }

    pub(super) async fn try_get_connection(&self) -> Option<GlideConnection> {
        let guard = self.inner.state.lock().unwrap();
        if let ConnectionState::Connected(connection) = &*guard {
            Some(connection.clone())
        } else {
            None
        }
    }

    /// The live connection, or `None` while (re)connecting or after `kill`.
    pub(super) fn try_get_live(&self) -> Option<Arc<GlideConnection>> {
        self.inner.live.load_full()
    }

    /// Command-path accessor: the live connection behind an `Arc`, without
    /// cloning the `GlideConnection` or taking the `state` mutex. While
    /// (re)connecting it waits for the connection-available signal, the same
    /// wait as [`Self::get_connection`].
    pub(super) async fn get_shared_connection(&self) -> Result<Arc<GlideConnection>, RedisError> {
        loop {
            if let Some(live) = self.try_get_live() {
                return Ok(live);
            }
            self.inner.backend.connection_available_signal.wait().await;
            if self.is_dropped() {
                return Err(RedisError::from((
                    redis::ErrorKind::ClientClosed,
                    "Client was closed while waiting for a connection",
                )));
            }
            if self.try_get_live().is_none()
                && let Some(rejection) = self.inner.backend.reconnect_rejection_error()
            {
                return Err(rejection);
            }
        }
    }

    pub(super) async fn get_connection(&self) -> Result<GlideConnection, RedisError> {
        loop {
            self.inner.backend.connection_available_signal.wait().await;
            if self.is_dropped() {
                return Err(RedisError::from((
                    redis::ErrorKind::ClientClosed,
                    "Client was closed while waiting for a connection",
                )));
            }
            if let Some(connection) = self.try_get_connection().await {
                return Ok(connection);
            }
            if let Some(rejection) = self.inner.backend.reconnect_rejection_error() {
                return Err(rejection);
            }
        }
    }

    /// Attempt to re-connect the connection.
    ///
    /// This function spawns a task to perform the reconnection in the background
    pub(super) fn reconnect(&self, reason: ReconnectReason) {
        self.start_reconnect(reason, None);
    }

    /// [`Self::reconnect`], unless `failed` (the `Arc` the caller sent on) was already replaced.
    pub(super) fn reconnect_if_current(
        &self,
        reason: ReconnectReason,
        failed: &Arc<GlideConnection>,
    ) {
        self.start_reconnect(reason, Some(failed));
    }

    fn start_reconnect(&self, reason: ReconnectReason, failed: Option<&Arc<GlideConnection>>) {
        // A dropped connection is not redialled.
        if self.is_dropped() {
            return;
        }
        {
            let mut guard = self.inner.state.lock().unwrap();
            if matches!(*guard, ConnectionState::Reconnecting) {
                log_trace("reconnect", "already started");
                // exit early - if reconnection already started or failed, there's nothing else to do.
                return;
            }
            // A failure on a replaced connection says nothing about its replacement.
            // The caller holds `failed`, so its address can't be reused meanwhile.
            if let Some(failed) = failed
                && !self
                    .inner
                    .live
                    .load()
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(live, failed))
            {
                log_trace("reconnect", "connection already replaced");
                return;
            }
            self.inner.backend.connection_available_signal.reset();
            // Clear the lock-free mirror in the same critical section as the state.
            // Not killed: the old connection may still be alive, so its sends finish.
            if let Some(old) = self.inner.live.swap(None) {
                let mut replaced = self.inner.replaced.lock().unwrap();
                replaced.retain(|old| old.strong_count() > 0);
                replaced.push(Arc::downgrade(&old));
            }
            *guard = ConnectionState::Reconnecting;
        };
        log_debug("reconnect", "starting");

        let connection_options = self.connection_options.clone();
        let connection_weak = Arc::downgrade(&self.inner);

        if reason.eq(&ReconnectReason::ConnectionDropped) {
            // Attempting to reconnect a connection that was dropped (for any reason) - update the telemetry by reducing
            // the number of opened connections by 1, it will be incremented by 1 after a successful re-connect
            self.inner.count_out();
        }

        // The reconnect task is spawned instead of awaited here, so that the reconnect attempt will continue in the
        // background, regardless of whether the calling task is dropped or not.
        // Weak: exit once every owner drops the connection, so a task alone never
        // keeps an unowned connection redialling (#7809).
        task::spawn(async move {
            let infinite_backoff_dur_iterator = connection_options
                .connection_retry_strategy
                .unwrap()
                .get_infinite_backoff_dur_iterator();
            for sleep_duration in infinite_backoff_dur_iterator {
                let Some(conn) = connection_weak.upgrade() else {
                    log_debug("reconnect", "reconnect stopped: connection no longer owned");
                    return;
                };

                if conn.backend.client_dropped_flagged.load(Ordering::Relaxed) {
                    log_debug("reconnect", "reconnect stopped after client was dropped");
                    // Client was dropped, reconnection attempts can stop. Wake the
                    // sends waiting for this reconnect, so they fail.
                    conn.backend.connection_available_signal.set();
                    return;
                }

                // If IAM authentication is configured, ensure the connection uses a
                // valid token before attempting to reconnect.  If the cached token has
                // expired, a fresh one is generated on demand via SigV4 signing.
                if let Some(handle) = &conn.backend.iam_token_handle
                    && let Some(valid_token) = handle.get_valid_token_inner().await
                {
                    let mut client = conn.backend.connection_info.write().expect(WRITE_LOCK_ERR);
                    client.update_password(Some(valid_token));
                    log_debug(
                        "reconnect",
                        "Updated connection password with valid IAM token before reconnection attempt",
                    );
                }

                // If mTLS certificate reload is configured, apply the freshest
                // (last-known-good) client certificate/key before reconnecting so
                // a rotated certificate is adopted on the next connection attempt.
                if let Some(handle) = &conn.backend.cert_material_handle {
                    let params = handle.current_params().await;
                    let mut client = conn.backend.connection_info.write().expect(WRITE_LOCK_ERR);
                    client.update_tls_params(Some(params));
                    log_debug(
                        "reconnect",
                        "Updated connection TLS params with reloaded client certificate before reconnection attempt",
                    );
                }

                // Re-read the stored client every attempt. The IAM token and certificate updates above
                // write into it, and so can `update_connection_password` while the loop runs.
                let client = conn.backend.get_backend_client().clone();

                match get_multiplexed_connection(&client, &connection_options).await {
                    Err(error) => conn.backend.note_failed_reconnect(&error, &client),
                    Ok(connection) => {
                        // `notify_waiters` stores no permit: register before the
                        // dropped check, so a kill during the dial or probe is seen.
                        let killed = conn.backend.kill_notify.notified();
                        tokio::pin!(killed);
                        killed.as_mut().enable();
                        if conn.backend.client_dropped_flagged.load(Ordering::Relaxed) {
                            connection.kill();
                            conn.backend.connection_available_signal.set();
                            return;
                        }
                        let ping = redis::cmd("PING");
                        let probe = tokio::select! {
                            biased;
                            _ = &mut killed => None,
                            result = connection.send_packed_command(&ping) => Some(result),
                        };
                        match probe {
                            Some(Err(error)) => {
                                // A server that requires credentials the client lacks accepts
                                // the connection but answers NOAUTH.
                                conn.backend.note_failed_reconnect(&error, &client);
                                connection.kill();
                            }
                            // `None` is killed mid-probe: the dropped check below closes it.
                            None | Some(Ok(_)) => {
                                {
                                    let mut guard = conn.state.lock().unwrap();
                                    // Under the lock `kill` takes after setting the flag, so a
                                    // kill that found `Reconnecting` is seen here.
                                    if conn.backend.client_dropped_flagged.load(Ordering::Relaxed) {
                                        drop(guard);
                                        connection.kill();
                                        conn.backend.connection_available_signal.set();
                                        return;
                                    }
                                    log_debug("reconnect", "completed successfully");
                                    *conn.backend.reconnect_rejection.lock().unwrap() = None;
                                    conn.backend.connection_available_signal.set();
                                    // Publish to the lock-free mirror in the same critical
                                    // section as the state.
                                    conn.live.store(Some(Arc::new(connection.clone())));
                                    *guard = ConnectionState::Connected(connection);
                                    // Under the lock, so a reconnect that starts right after
                                    // counts this connection out.
                                    conn.count_in();
                                }
                                return;
                            }
                        }
                    }
                }

                // The attempt failed. Stop if nobody owns the connection anymore,
                // otherwise wait out the backoff without holding a strong ref — the
                // next upgrade is the ownership check.
                drop(conn);
                if connection_weak.strong_count() == 0 {
                    log_debug("reconnect", "reconnect stopped: connection no longer owned");
                    return;
                }
                tokio::time::sleep(sleep_duration).await;
            }
        });
    }

    pub fn is_connected(&self) -> bool {
        !matches!(
            *self.inner.state.lock().unwrap(),
            ConnectionState::Reconnecting
        )
    }

    pub async fn wait_for_disconnect_with_timeout(&self, max_wait: &Duration) {
        // disconnect_notifier should always exists
        if let Some(disconnect_notifier) = &self.connection_options.disconnect_notifier {
            disconnect_notifier
                .wait_for_disconnect_with_timeout(max_wait)
                .await;
        } else {
            log_error("disconnect notifier", "BUG! Disconnect notifier is not set");
        }
    }

    /// Updates the password that's saved inside connection_info, that will be used in case of disconnection from the server.
    /// A rejection of the old password no longer applies, so requests wait for the reconnect again.
    pub(crate) fn update_connection_password(&self, new_password: Option<String>) {
        let backend = &self.inner.backend;
        backend
            .connection_info
            .write()
            .expect(WRITE_LOCK_ERR)
            .update_password(new_password);
        if backend.may_hold_rejection.load(Ordering::Relaxed) {
            backend.forget_reconnect_rejection(&mut backend.reconnect_rejection.lock().unwrap());
        }
    }

    /// Updates the database ID that's saved inside connection_info, that will be used in case of disconnection from the server.
    ///
    /// This method is called when a SELECT command is successfully executed to track the current database.
    /// During reconnection, the stored database ID will be automatically used to re-select the correct
    /// database via a SELECT command during connection establishment.
    ///
    /// # Arguments
    /// * `new_database_id` - The database ID to store for future reconnections
    ///
    pub(crate) fn update_connection_database(&self, new_database_id: i64) {
        let mut client = self
            .inner
            .backend
            .connection_info
            .write()
            .expect(WRITE_LOCK_ERR);
        client.update_database(new_database_id);
    }

    /// Updates the client name that's saved inside connection_info, that will be used in case of disconnection from the server.
    pub(crate) fn update_connection_client_name(&self, new_client_name: Option<String>) {
        let mut client = self
            .inner
            .backend
            .connection_info
            .write()
            .expect(WRITE_LOCK_ERR);
        client.update_client_name(new_client_name);
    }

    /// Updates the username that's saved inside connection_info, that will be used in case of disconnection from the server.
    ///
    /// This method is called when an AUTH command is successfully executed with a username to track the current user.
    /// During reconnection, the stored username will be automatically used for authentication.
    ///
    /// # Arguments
    /// * `new_username` - The username to store for future reconnections (None to clear)
    ///
    pub(crate) fn update_connection_username(&self, new_username: Option<String>) {
        let mut client = self
            .inner
            .backend
            .connection_info
            .write()
            .expect(WRITE_LOCK_ERR);
        client.update_username(new_username);
    }

    /// Updates the protocol version that's saved inside connection_info, that will be used in case of disconnection from the server.
    ///
    /// This method is called when a HELLO command is successfully executed to track the current protocol version.
    /// During reconnection, the stored protocol version will be automatically used for connection establishment.
    ///
    /// # Arguments
    /// * `new_protocol` - The protocol version to store for future reconnections
    ///
    pub(crate) fn update_connection_protocol(&self, new_protocol: redis::ProtocolVersion) {
        let mut client = self
            .inner
            .backend
            .connection_info
            .write()
            .expect(WRITE_LOCK_ERR);
        client.update_protocol(new_protocol);
    }

    /// Returns the username if one was configured during client creation. Otherwise, returns None.
    pub(crate) fn get_username(&self) -> Option<String> {
        let client = self.inner.backend.get_backend_client();
        client.get_connection_info().redis.username.clone()
    }
}

#[cfg(test)]
mod reconnect_ownership_tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(100);

    /// A listener that accepts TCP but never speaks RESP. A connect succeeds,
    /// then the test closes the accepted socket, so the attempt fails fast on
    /// EOF rather than waiting out the connection timeout. `#[tokio::test]` is
    /// current-thread, so the reconnect task advances while the test awaits,
    /// which leaves a window to drop the last owner mid-attempt.
    fn unresponsive_listener() -> (TcpListener, NodeAddress) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
        listener
            .set_nonblocking(true)
            .expect("listener should go non-blocking");
        let port = listener.local_addr().unwrap().port();
        let address = NodeAddress {
            host: "127.0.0.1".to_string(),
            port,
            unix_socket_path: None,
        };
        (listener, address)
    }

    fn drain(listener: &TcpListener) -> usize {
        let mut accepted = 0;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted += 1;
                    drop(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return accepted,
                Err(err) => panic!("accept failed: {err}"),
            }
        }
    }

    async fn accept_within(listener: &TcpListener, deadline: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < deadline {
            if drain(listener) > 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    async fn count_accepts_for(listener: &TcpListener, polls: usize) -> usize {
        let mut accepted = 0;
        for _ in 0..polls {
            accepted += drain(listener);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        accepted
    }

    /// Exercises the loop body of the reconnect task: creation fails but the
    /// connection is still owned, so the task upgrades and makes an attempt.
    /// The owner then drops while that attempt is in flight; the attempt may
    /// finish, but the loop must not redial (#7809). This pins the
    /// per-iteration upgrade: the same exit is also reachable from the
    /// post-attempt `strong_count` check, which is the fast path when the
    /// attempt fails before the backoff sleep.
    #[tokio::test]
    async fn reconnect_loop_exits_when_last_owner_drops_during_an_attempt() {
        let (listener, address) = unresponsive_listener();

        let result = ReconnectingConnection::new(
            &address,
            RetryStrategy::new(1, 1, 1, Some(0)),
            RedisConnectionInfo::default(),
            TlsMode::NoTls,
            None,
            false,
            ATTEMPT_TIMEOUT,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .await;

        let Err(boxed) = result else {
            panic!("creation against a listener that never speaks RESP should fail");
        };
        let (connection, _error) = *boxed;

        // Sockets from the creation attempts may still be queued.
        let _ = drain(&listener);
        // Two attempts: an owned connection must keep redialling after a failed attempt.
        for _ in 0..2 {
            assert!(
                accept_within(&listener, Duration::from_secs(2)).await,
                "the reconnect task should keep attempting while the connection is owned"
            );
        }

        drop(connection);

        // 100 polls at 5 ms each, about 5 x ATTEMPT_TIMEOUT.
        let redials = count_accepts_for(&listener, 100).await;
        assert_eq!(
            redials, 0,
            "the reconnect loop kept redialling after its last owner dropped"
        );
    }
}

#[cfg(test)]
mod reconnect_rejection_tests {
    use super::*;

    /// An attempt that the server rejected with a password that was replaced meanwhile says
    /// nothing about the new password, so it records no rejection.
    #[test]
    fn test_rejection_of_a_replaced_password_is_not_recorded() {
        let client = |password: &str| {
            redis::Client::open(redis::ConnectionInfo {
                addr: redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), 6379),
                redis: RedisConnectionInfo {
                    password: Some(password.to_string()),
                    ..Default::default()
                },
            })
            .unwrap()
        };
        let backend = ConnectionBackend {
            connection_available_signal: ManualResetEvent::new(false),
            connection_info: RwLock::new(client("new-password")),
            client_dropped_flagged: AtomicBool::new(false),
            kill_notify: Notify::new(),
            iam_token_handle: None,
            cert_material_handle: None,
            reconnect_rejection: Mutex::new(None),
            may_hold_rejection: AtomicBool::new(false),
        };
        let rejected = RedisError::from((
            ErrorKind::AuthenticationFailed,
            "Password authentication failed",
        ));

        backend.note_failed_reconnect(&rejected, &client("old-password"));
        assert!(backend.reconnect_rejection_error().is_none());
    }
}
