// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

pub mod circuit_breaker;
mod credentials;
mod types;

use crate::client::rdma_connection::GlideConnection;
pub use credentials::AuthGeneration;

use crate::cluster_scan_container::insert_cluster_scan_cursor;
use crate::compression::CompressionBackendType;
use crate::compression::lz4_backend::Lz4Backend;
use crate::compression::zstd_backend::ZstdBackend;
use crate::compression::{CompressionConfig, CompressionManager};
use crate::scripts_container::get_script;
use futures::FutureExt;
use glide_logger::{log_debug, log_error, log_info, log_warn, log_warn_rate_limited};
use once_cell::sync::OnceCell;
use redis::aio::ConnectionLike;
use redis::cache::{
    get_or_create_cache,
    glide_cache::{CachedKeyType, GlideCache},
};
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{
    MultipleNodeRoutingInfo, ResponsePolicy, Routable, Route, RoutingInfo, SingleNodeRoutingInfo,
};
use redis::cluster_slotmap::ReadFromReplicaStrategy;
use redis::{
    AddressResolver, ClusterScanArgs, Cmd, ErrorKind, FromRedisValue, PipelineRetryStrategy,
    PushInfo, RedisError, RedisResult, RetryStrategy, ScanStateRC, Value,
};
use regex::Regex;
pub use standalone_client::StandaloneClient;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Handle};
pub use types::*;

use self::value_conversion::{
    convert_to_expected_type, expected_type_for_cmd, expected_type_for_cmd_name, get_value_type,
};
mod cmd_name;
use self::cmd_name::{CmdName, name_bytes};
mod dispatch_permit;
use dispatch_permit::{Admission, DispatchPermit};
#[cfg(feature = "rdma")]
mod rdma;
#[cfg(feature = "rdma")]
pub use rdma::RdmaOutcome;
pub mod rdma_connection;
mod reconnecting_connection;
pub use reconnecting_connection::IAMTokenHandle;
pub mod monitor_client;
pub use monitor_client::{MonitorClient, MonitorLine, MonitorLineCallback};
mod standalone_client;
mod value_conversion;
use crate::pubsub::{PubSubSynchronizer, create_pubsub_synchronizer};
use crate::request_type::RequestType;
use glide_telemetry::GlideOpenTelemetry;
use redis::InfoDict;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::{Notify, RwLock, mpsc, oneshot};
use versions::Versioning;

pub const HEARTBEAT_SLEEP_DURATION: Duration = Duration::from_secs(1);
pub const DEFAULT_RETRIES: u32 = 3;
/// Note: If you change the default value, make sure to change the documentation in *all* wrappers.
pub const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_millis(250);
pub const DEFAULT_PERIODIC_TOPOLOGY_CHECKS_INTERVAL: Duration = Duration::from_secs(60);
pub const FINISHED_SCAN_CURSOR: &str = "finished";

/// The value of 1000 for the maximum number of inflight requests is determined based on Little's Law in queuing theory:
///
/// Expected maximum request rate: 50,000 requests/second
/// Expected response time: 1 millisecond
///
/// According to Little's Law, the maximum number of inflight requests required to fully utilize the maximum request rate is:
///   (50,000 requests/second) × (1 millisecond / 1000 milliseconds) = 50 requests
///
/// The value of 1000 provides a buffer for bursts while still allowing full utilization of the maximum request rate.
pub const DEFAULT_MAX_INFLIGHT_REQUESTS: u32 = 1000;

/// Default recovery queue size: maximum requests buffered during cluster reconnect.
/// Buffered requests are retried transparently after reconnection. Requests beyond
/// this limit are failed immediately to provide bounded memory usage.
/// See `recovery_requests_queue_size` in `ConnectionRequest`.
pub const DEFAULT_RECOVERY_REQUESTS_QUEUE_SIZE: u32 = 1000;

/// The connection check interval is currently not exposed to the user via ConnectionRequest,
/// as improper configuration could negatively impact performance or pub/sub resiliency.
/// A 3-second interval provides a reasonable balance between connection validation
/// and performance overhead.
pub const CONNECTION_CHECKS_INTERVAL: Duration = Duration::from_secs(3);

/// Extract RequestType from a Redis command for decompression processing
fn extract_request_type_from_cmd(cmd: &Cmd) -> Option<RequestType> {
    // Get the command name (first argument)
    let command_name = cmd.command()?;
    let command_str = String::from_utf8_lossy(&command_name).to_uppercase();

    // Map command names to RequestType for decompression
    // Only read commands that return values needing decompression are included
    match command_str.as_str() {
        "GET" => Some(RequestType::Get),
        "MGET" => Some(RequestType::MGet),
        "GETEX" => Some(RequestType::GetEx),
        "GETDEL" => Some(RequestType::GetDel),
        "GETSET" => Some(RequestType::GetSet),
        "SET" => {
            // SET with GET option returns the old value, which needs decompression
            // Check if the command has the GET option by looking for "GET" in the arguments
            // SET key value [NX | XX] [GET] [EX seconds | PX milliseconds | EXAT unix-time | PXAT unix-time | KEEPTTL]
            let has_get_option = cmd.args_iter().skip(3).any(|arg| {
                if let redis::Arg::Simple(bytes) = arg {
                    bytes.eq_ignore_ascii_case(b"GET")
                } else {
                    false
                }
            });
            if has_get_option {
                // Treat SET with GET option like GETSET for decompression purposes
                Some(RequestType::GetSet)
            } else {
                None
            }
        }
        _ => None, // Unknown command or write command, no decompression needed
    }
}

/// A static Glide runtime instance
static RUNTIME: OnceCell<GlideRt> = OnceCell::new();

pub struct GlideRt {
    pub runtime: Handle,
    pub(crate) thread: Option<JoinHandle<()>>,
    shutdown_notifier: Arc<Notify>,
}

/// Initializes a single-threaded Tokio runtime in a dedicated thread (if not already initialized)
/// and returns a static reference to the `GlideRt` wrapper, which holds the runtime handle and a shutdown notifier.
/// The runtime remains active indefinitely until a shutdown is triggered via the notifier, allowing tasks to be spawned
/// throughout the lifetime of the application.
pub fn get_or_init_runtime() -> Result<&'static GlideRt, String> {
    RUNTIME.get_or_try_init(|| {
        let notify = Arc::new(Notify::new());
        let notify_thread = notify.clone();

        let (tx, rx) = oneshot::channel();

        let thread_handle = thread::Builder::new()
            .name("glide-runtime-thread".into())
            .spawn(move || {
                match Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => {
                        let _ = tx.send(Ok(runtime.handle().clone()));
                        // Keep runtime alive until shutdown is signaled
                        runtime.block_on(notify_thread.notified());
                    }
                    Err(err) => {
                        let _ = tx.send(Err(format!("Failed to create runtime: {err}")));
                    }
                }
            })
            .map_err(|_| "Failed to spawn runtime thread".to_string())?;

        let runtime_handle = rx
            .blocking_recv()
            .map_err(|err| format!("Failed to receive runtime handle: {err:?}"))??;

        Ok(GlideRt {
            runtime: runtime_handle,
            thread: Some(thread_handle),
            shutdown_notifier: notify,
        })
    })
}

impl Drop for GlideRt {
    fn drop(&mut self) {
        if let Some(rt) = RUNTIME.get() {
            rt.shutdown_notifier.notify_one();
        }

        // Move the JoinHandle out of the Option and join it
        if let Some(handle) = self.thread.take() {
            handle.join().expect("GlideRt thread panicked");
        }
    }
}

pub(super) fn get_port(address: &NodeAddress) -> u16 {
    const DEFAULT_PORT: u16 = 6379;
    if address.port == 0 {
        DEFAULT_PORT
    } else {
        address.port
    }
}

/// Matches the optional-tag structure of a library name.
static LIB_NAME_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[^()]+(?:\([^()]+\))?\z").expect("library name tag regex must be valid")
});

/// Validate whether a library name:
///   - is non-empty;
///   - contains only printable ASCII characters;
///   - matches the library name pattern with optional tag – 'name' or 'name(tag)'.
pub(crate) fn validate_effective_lib_name(lib_name: &str) -> Result<(), String> {
    if lib_name.is_empty() {
        return Err("library name must not be empty".to_string());
    }
    if !lib_name.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("library name must contain only printable ASCII characters".to_string());
    }
    if !LIB_NAME_PATTERN.is_match(lib_name) {
        return Err("library name parentheses must form a non-empty trailing '(tag)'".to_string());
    }
    Ok(())
}

/// Validate whether a library version:
///   - is non-empty; and
///   - contains only printable ASCII characters.
pub(crate) fn validate_effective_lib_ver(lib_ver: &str) -> Result<(), String> {
    if lib_ver.is_empty() {
        return Err("library version must not be empty".to_string());
    }
    if !lib_ver.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("library version must contain only printable ASCII characters".to_string());
    }
    Ok(())
}

/// Validate a Unix domain socket address: an absolute path that fits in a socket address,
/// no host or port, and no TLS, which the server does not offer on its socket.
pub(crate) fn validate_unix_socket_address(address: &NodeAddress, tls: bool) -> Result<(), String> {
    let Some(path) = &address.unix_socket_path else {
        return Ok(());
    };
    if !cfg!(unix) {
        return Err("Unix domain sockets are not supported on this platform".to_string());
    }
    // A relative path would resolve against the working directory at each reconnect.
    if !path.is_absolute() {
        return Err(format!("Unix domain socket path {path:?} must be absolute"));
    }
    // Rejects NUL bytes and paths longer than the platform's `sun_path`.
    #[cfg(unix)]
    std::os::unix::net::SocketAddr::from_pathname(path)
        .map_err(|err| format!("Invalid Unix domain socket path {path:?}: {err}"))?;
    if !address.host.is_empty() || address.port != 0 {
        return Err(format!(
            "Unix domain socket address {path:?} must not also set a host or port"
        ));
    }
    if tls {
        return Err("TLS is not supported over Unix domain sockets".to_string());
    }
    Ok(())
}

/// Validate a request's Unix domain socket addresses. They are standalone only, since
/// cluster topology and replica discovery only advertise IP/port endpoints.
pub(crate) fn validate_unix_socket_addresses(request: &ConnectionRequest) -> Result<(), String> {
    let socket_addresses = request
        .addresses
        .iter()
        .filter(|address| address.unix_socket_path.is_some())
        .count();
    if socket_addresses == 0 {
        return Ok(());
    }
    if request.cluster_mode_enabled {
        return Err("Unix domain socket addresses are not supported in cluster mode".to_string());
    }
    if socket_addresses != request.addresses.len() {
        return Err(
            "Unix domain socket addresses cannot be combined with TCP addresses".to_string(),
        );
    }
    if request.node_discovery_mode == NodeDiscoveryMode::DiscoverAll {
        return Err(
            "DiscoverAll node discovery is not supported with Unix domain socket addresses"
                .to_string(),
        );
    }
    let tls = request.tls_mode.unwrap_or_default() != TlsMode::NoTls;
    request
        .addresses
        .iter()
        .try_for_each(|address| validate_unix_socket_address(address, tls))
}

/// Get Valkey connection info with IAM token integration
///
/// If IAM config + token manager exist, use the IAM token as the password; otherwise use the provided password.
///
/// `iam_token_manager: Option<&Arc<IAMTokenManager>>`
/// — `Option` because IAM is optional; `&Arc` gives shared, non-owning, cheap access to a shared manager (we only read a token).
pub async fn get_valkey_connection_info(
    connection_request: &ConnectionRequest,
    iam_token_manager: Option<&Arc<crate::iam::IAMTokenManager>>,
) -> redis::RedisConnectionInfo {
    let protocol = connection_request.protocol.unwrap_or_default();
    let db = connection_request.database_id;
    let client_name = connection_request.client_name.clone();
    let lib_name = connection_request.lib_name.clone();
    let lib_ver = connection_request.lib_ver.clone();
    let cache = connection_request
        .client_side_cache
        .clone()
        .map(|client_side_cache| {
            get_or_create_cache(
                &client_side_cache.cache_id,
                client_side_cache.max_cache_kb,
                client_side_cache.entry_ttl_ms,
                client_side_cache.eviction_policy,
                client_side_cache.enable_metrics,
            )
        });

    let server_assisted_cache = connection_request
        .client_side_cache
        .as_ref()
        .map(|c| c.server_assisted)
        .unwrap_or(false);

    match &connection_request.authentication_info {
        Some(info) => {
            // If we have IAM configuration and a token manager, use the IAM token as password
            if info.iam_config.is_some() && iam_token_manager.is_some() {
                let token = if let Some(manager) = iam_token_manager {
                    manager.get_token().await
                } else {
                    // Fallback to regular password if no token manager
                    info.password.clone().unwrap_or_default()
                };

                redis::RedisConnectionInfo {
                    db,
                    username: info.username.clone(),
                    password: Some(token),
                    protocol,
                    client_name,
                    lib_name,
                    lib_ver,
                    cache,
                    server_assisted_cache,
                }
            } else {
                // Regular password-based authentication
                redis::RedisConnectionInfo {
                    db,
                    username: info.username.clone(),
                    password: info.password.clone(),
                    protocol,
                    client_name,
                    lib_name,
                    lib_ver,
                    cache,
                    server_assisted_cache,
                }
            }
        }
        None => redis::RedisConnectionInfo {
            db,
            protocol,
            client_name,
            lib_name,
            lib_ver,
            cache,
            server_assisted_cache,
            ..Default::default()
        },
    }
}

use redis::{TlsCertificates, retrieve_tls_certificates};

// tls_params should be only set if tls_mode is SecureTls
// this should be validated before calling this function
pub(super) fn get_connection_info(
    address: &NodeAddress,
    tls_mode: TlsMode,
    redis_connection_info: redis::RedisConnectionInfo,
    tls_params: Option<redis::TlsConnParams>,
    address_resolver: Option<&Arc<dyn AddressResolver>>,
) -> redis::ConnectionInfo {
    // Client creation has already rejected TLS for socket addresses, and the resolver
    // only maps host/port pairs.
    if let Some(path) = &address.unix_socket_path {
        return redis::ConnectionInfo {
            addr: redis::ConnectionAddr::Unix(path.clone()),
            redis: redis_connection_info,
        };
    }
    // Trim an IPv6 host's `[ ]` before use (and before the resolver sees it), so a
    // configured `[::1]` reaches redis-rs's tuple `lookup_host` as a bare `::1`.
    let host = crate::scope::strip_host_brackets(&address.host);
    let (resolved_host, resolved_port) = if let Some(resolver) = address_resolver {
        resolver.resolve(host, get_port(address))
    } else {
        (host.to_string(), get_port(address))
    };

    let addr = if tls_mode != TlsMode::NoTls {
        redis::ConnectionAddr::TcpTls {
            host: resolved_host,
            port: resolved_port,
            insecure: tls_mode == TlsMode::InsecureTls,
            tls_params,
        }
    } else {
        redis::ConnectionAddr::Tcp(resolved_host, resolved_port)
    };
    redis::ConnectionInfo {
        addr,
        redis: redis_connection_info,
    }
}

/// The TLS certificate material a live connection was built with, kept so a
/// scoped connection ([`crate::scope`]) can present the parent's mTLS identity
/// and trust the parent's roots instead of falling back to system defaults.
///
/// Both halves are required, because the two supported certificate shapes
/// produce different things: inline (byte-based) certificates yield static
/// `tls_params` and no reload manager at all, while path-based certificates
/// yield a reload handle holding the freshest adopted material, which is what a
/// scope must read — the static `tls_params` are frozen at parent-connect.
#[derive(Clone)]
pub(crate) struct InheritedCertMaterial {
    pub(crate) tls_params: Option<redis::TlsConnParams>,
    pub(crate) reload_handle: Option<crate::tls_reload::CertReloadHandle>,
}

impl std::fmt::Debug for InheritedCertMaterial {
    /// Presence only: `tls_params` holds private key material, which must never
    /// reach a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InheritedCertMaterial")
            .field("tls_params", &self.tls_params.is_some())
            .field("reload_handle", &self.reload_handle.is_some())
            .finish()
    }
}

/// Whether the request configures custom TLS certificate material, in bytes or
/// by path.
fn request_configures_cert_material(request: &ConnectionRequest) -> bool {
    !request.root_certs.is_empty()
        || !request.client_cert.is_empty()
        || !request.client_key.is_empty()
        || request
            .client_cert_path
            .as_deref()
            .is_some_and(|path| !path.is_empty())
        || request
            .client_key_path
            .as_deref()
            .is_some_and(|path| !path.is_empty())
}

#[derive(Clone)]
pub enum ClientWrapper {
    Standalone(StandaloneClient),
    Cluster {
        client: ClusterConnection<GlideConnection>,
        /// Owns the background mTLS certificate reload task for cluster clients, if
        /// path-based reload is configured. Held so the task lives for the client's
        /// lifetime; the [`crate::tls_reload::CertReloadHandle`] shared with the reconnect loop keeps
        /// working as long as this manager is alive.
        _cert_material_manager: Option<Arc<crate::tls_reload::CertReloadManager>>,
    },
    Lazy(Box<LazyClient>),
}

impl ClientWrapper {
    /// Closes the sockets now; see [`StandaloneClient::kill`] and [`ClusterConnection::kill`].
    fn kill(&self) {
        match self {
            ClientWrapper::Standalone(client) => client.kill(),
            ClientWrapper::Cluster { client, .. } => client.kill(),
            ClientWrapper::Lazy(_) => {}
        }
    }
}

/// A client with no connection yet: lazy, connecting in the background, or pool-discarded.
#[derive(Clone)]
pub struct LazyClient {
    config: ConnectionRequest,
    push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    /// The error of the last lazy connect attempt, for the commands that waited through it.
    last_failure: Option<Arc<RedisError>>,
    /// The last failed background attempt's error.
    last_error: Option<String>,
}

/// Immutable shared state of a [`Client`], held behind a single `Arc` so that
/// cloning a `Client` (which happens on **every command** via `self.clone()`) is
/// one atomic refcount bump instead of ~8 individual `Arc` bumps plus an
/// `OTelMetadata` `String` clone. All of these fields are immutable after
/// construction — the only mutable per-client state lives inside
/// `internal_client`'s `RwLock` — so sharing them via `Arc` + `Deref` keeps every
/// existing `self.<field>` access working unchanged.
pub struct ClientShared {
    internal_client: Arc<RwLock<ClientWrapper>>,
    request_timeout: Duration,
    inflight_requests_allowed: Arc<AtomicIsize>,
    inflight_requests_limit: isize,
    inflight_log_interval: isize,
    // Optional compression manager for automatic compression/decompression
    compression_manager: Option<Arc<CompressionManager>>,
    pubsub_synchronizer: Arc<dyn PubSubSynchronizer>,
    // Optional client-side cache
    client_side_cache: Option<Arc<dyn GlideCache>>,
    // Whether the cache is server-assisted (CLIENT TRACKING). Its invalidation pushes race a
    // read from `peek_cached_string`, so that peek declines.
    server_assisted_cache: bool,
    // Per-client latency tracker for timeout diagnostics
    latency_tracker: Arc<crate::timeout_watchdog::LatencyTracker>,
    // Optional Client-wide circuit breaker
    circuit_breaker: Option<Arc<circuit_breaker::ClientCircuitBreaker>>,
    // Tracks the current database selected at runtime (updated on SELECT and RESET).
    // Used by scope connections to inherit the parent's current database.
    current_database: Arc<AtomicU32>,
    // Set before dispatching any SELECT (single or batch) or batch RESET; cleared
    // only by a successful release reset. `current_database` can under-report the
    // live db — a SELECT can apply on the connection even when the call errors or
    // times out, or when it was queued inside a raw MULTI/EXEC. The flag makes
    // `reset_connection_state` fail safe: restore whenever a SELECT may have been
    // issued, not only on observed drift.
    db_maybe_dirty: Arc<AtomicBool>,
    // Set on dispatch of a command that leaves state no reset command undoes: any
    // (S|P)SUBSCRIBE, MONITOR, RESET, or `CLIENT REPLY OFF|SKIP`, a WATCH that may
    // be on a replica, or a blocking command (or batch holding one) that failed with
    // a timeout or IO error. Never cleared. Fails `reset_connection_state`, which
    // then discards the client.
    unresettable: Arc<AtomicBool>,
    // Set on dispatch of MULTI / WATCH; taken by the release reset to decide on
    // DISCARD / UNWATCH. Unlike `multi_active`, EXEC/DISCARD never clear them, so a
    // rejected DISCARD or a concurrent task can't hide an open transaction.
    multi_seen: Arc<AtomicBool>,
    watch_seen: Arc<AtomicBool>,
    // Pooled cluster clients only: each watched slot and its primary's address at
    // WATCH time, so the release UNWATCH skips nodes the borrow never used. `Any`
    // when a WATCH could be on any primary (a batch, `RandomPrimary`, an owner
    // lookup that failed), which falls back to all of them.
    watch_routes: Arc<std::sync::Mutex<WatchedPrimaries>>,
    // IAM token generation the live connection last authenticated at. Compared by
    // `prepare_for_borrow` on the first command after a borrow to detect a rotation
    // that landed while the client sat idle in a pool, triggering a re-AUTH before
    // the command runs. Shared across clones (like `current_database`). `0` for
    // non-IAM clients (never read).
    last_iam_generation: Arc<AtomicU64>,
    // True for a pool-managed client. Gates the borrow-time immediate re-AUTH in
    // `send_command`: a pooled client sits idle between borrows, so its live
    // connection can hold a token that rotated in the gap; a direct client stays
    // hot and keeps the existing reconnect-deferred `token_changed` refresh.
    is_pool_managed: Arc<AtomicBool>,
    // Set when the pool discards this client (abandon reclaim, failed reset,
    // destroy). A discarded connection is never lent again, so every clone,
    // including a borrower's stale handle, fails instead of sending on it.
    pool_discarded: Arc<AtomicBool>,
    // Serializes the borrow-time IAM reconcile so concurrent commands on the same
    // client don't each re-AUTH; see `prepare_for_borrow` for the full protocol.
    iam_reconcile_lock: Arc<tokio::sync::Mutex<()>>,
    // Whether a raw MULTI is open on the live connection (set by MULTI, cleared by
    // EXEC/DISCARD in the dispatch path; also set by `prepare_for_borrow` when its
    // re-AUTH is queued). `prepare_for_borrow` defers the re-AUTH
    // while it's set. Mirrors the open-transaction half of the scope path's
    // `defer_reauth`; the scope path also defers RESP2 subscribed mode, which is out
    // of contract for a pooled client (see `reset_connection_state`).
    multi_active: Arc<AtomicBool>,
    // Whether this client is in cluster mode (immutable).
    is_cluster: bool,
    /// Set by `kill()` once the tracked requests have ended. A lazy client checks it before
    /// connecting, so an untracked command queued before `close()` cannot open a connection
    /// afterwards.
    killed: AtomicBool,
    /// Requests the bindings counted with `track_request` and that have not finished yet.
    unfinished_requests: AtomicUsize,
    /// Notified when `unfinished_requests` drops to zero.
    no_unfinished_requests: Notify,
    /// Lazy connect attempts that failed. A command reads it before it waits for the client,
    /// so one that waited through a failed attempt fails with that attempt's error instead
    /// of starting another: commands queued behind an attempt share it.
    lazy_connect_failures: AtomicU64,
    // Whether this client is in read-only mode (immutable).
    read_only: bool,
    search_coordinator: bool,
    // TLS certificate material the live connection was built with. Scope
    // connections read it to inherit the parent's mTLS identity and trust roots.
    // A shared write-once cell because the connection is built after
    // `ClientShared` exists — and for a lazy client, not until the first command,
    // behind `&self`.
    cert_material: Arc<OnceLock<InheritedCertMaterial>>,
    // Custom address resolver, if configured. A plain field, not a cell like
    // `cert_material`: it comes off the connection request, so it is known here.
    address_resolver: Option<Arc<dyn AddressResolver>>,
    // Whether custom certificate material was configured, also straight off the
    // request. `cert_material` only says whether material is *reachable* yet, so
    // it cannot distinguish "nothing configured" from "configured but the parent
    // has not connected" — the scope guard needs that distinction.
    configures_cert_material: bool,
    // The open fabric endpoint when RDMA is configured.
    #[cfg(feature = "rdma")]
    rdma_fabric: Option<crate::rdma::Fabric>,
    // Every region registered through any clone of this client, revoked by `close_rdma`.
    #[cfg(feature = "rdma")]
    rdma_regions: crate::rdma::Regions,
    // Written where the Client pushes a new password or username down for
    // reconnect; read by scope connections, which are built and re-authenticated
    // outside those layers. Unused by IAM clients, whose scopes read the token
    // manager.
    credentials: credentials::CredentialsHandle,
}

/// Where the borrow's WATCHes may be, for the release UNWATCH.
#[derive(Debug, PartialEq)]
enum WatchedPrimaries {
    /// Each watched slot and its primary's address at WATCH time, one entry per
    /// slot however many WATCHes. Only primaries get here: a WATCH that may have
    /// reached a replica marks the client `unresettable` instead.
    Known(std::collections::HashMap<u16, String>),
    /// Any primary: a batch or random-primary WATCH, an unknown owner, or a slot
    /// seen under two owners during the borrow.
    Any,
}

impl Default for WatchedPrimaries {
    fn default() -> Self {
        Self::Known(Default::default())
    }
}

impl WatchedPrimaries {
    /// Record a watched slot and its owner now. A slot already recorded under
    /// another owner moved between WATCHes, so the earlier WATCH may be on the old
    /// owner: fall back to [`Any`](Self::Any), which sticks until release.
    fn record(&mut self, slot: u16, owner: String) {
        if let Self::Known(map) = self
            && map.entry(slot).or_insert_with(|| owner.clone()) != &owner
        {
            *self = Self::Any;
        }
    }

    fn mark_any(&mut self) {
        *self = Self::Any;
    }

    /// One UNWATCH per primary if every recorded slot is still owned by the
    /// primary it had at WATCH time; every primary when a slot moved, an owner is
    /// unknown, or nothing was recorded. An ASK-redirected WATCH isn't seen here
    /// (ASK doesn't update the slot map).
    fn unwatch_targets(&self, owner_now: impl Fn(u16) -> Option<String>) -> UnwatchTargets {
        use redis::cluster_routing::SlotAddr;
        let Self::Known(recorded) = self else {
            return UnwatchTargets::AllPrimaries;
        };
        let mut by_address = std::collections::HashMap::new();
        for (&slot, address) in recorded {
            if owner_now(slot).as_ref() != Some(address) {
                return UnwatchTargets::AllPrimaries;
            }
            // `Master` holds by construction: only primaries are recorded.
            by_address
                .entry(address)
                .or_insert(Route::new(slot, SlotAddr::Master));
        }
        if by_address.is_empty() {
            return UnwatchTargets::AllPrimaries;
        }
        UnwatchTargets::Primaries(by_address.into_values().collect())
    }
}

/// Where the release reset sends UNWATCH.
#[derive(Debug, PartialEq)]
enum UnwatchTargets {
    /// These primaries, one route each.
    Primaries(Vec<Route>),
    /// Default routing: every primary on cluster, the server on standalone.
    AllPrimaries,
}

/// Where a WATCH lands, for the pool release reset.
#[derive(Debug, PartialEq)]
enum WatchTarget {
    /// These slot primaries.
    Primaries(Vec<Route>),
    /// Some primary, which one unknown.
    AnyPrimary,
    /// Possibly a replica, which UNWATCH can't reliably reach.
    MaybeReplica,
}

/// Why [`Client::address_for_slot`] / [`Client::try_address_for_slot`] could not
/// produce a primary address for a hash slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotAddressError {
    /// The client is not in cluster mode; slots have no per-node meaning.
    NotClusterMode,
    /// No primary is mapped for the slot in the current slot map (initial
    /// topology not yet fetched, or mid-resharding).
    Unmapped,
    /// The client wrapper is write-locked (mid-reconnect) or the cluster slot
    /// map is write-locked (mid-topology-refresh), and the non-blocking lookup
    /// declined to wait. Only `try_address_for_slot` returns this.
    TopologyLocked,
}

/// A request [`Client::track_request`] counts as unfinished until this drops.
#[must_use = "the request counts as unfinished only while this is held"]
pub struct UnfinishedRequest(Arc<ClientShared>);

impl Drop for UnfinishedRequest {
    fn drop(&mut self) {
        if self.0.unfinished_requests.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.no_unfinished_requests.notify_waiters();
        }
    }
}

#[derive(Clone)]
pub struct Client {
    shared: Arc<ClientShared>,
    // IAM token manager for automatic credential refresh. Assigned once during
    // construction (the manager is created after the client), so it is kept as a
    // direct field rather than inside `shared`. It is an `Option<Arc<_>>`, so the
    // per-command clone is at most a single refcount bump.
    iam_token_manager: Option<Arc<crate::iam::IAMTokenManager>>,
    // Per-clone diagnostic metadata. `db_namespace` is updated on `&mut self`
    // (after SELECT) via copy-on-write, so this is an `Arc` — the per-command
    // `Client::clone` is then a single refcount bump instead of cloning two
    // `String`s (host + db_namespace) on every command.
    otel_metadata: Arc<types::OTelMetadata>,
}

impl std::ops::Deref for Client {
    type Target = ClientShared;
    #[inline]
    fn deref(&self) -> &ClientShared {
        &self.shared
    }
}

/// A connection-class error (Node `ConnectionError`). Java would close the client on
/// it, so Java needs its own handling before it exposes the option.
fn not_connected_yet(last_error: Option<&str>) -> RedisError {
    let mut detail = "the client is still connecting in the background".to_string();
    if let Some(error) = last_error {
        detail.push_str("; last attempt: ");
        detail.push_str(error);
    }
    RedisError::from((
        ErrorKind::AllConnectionsUnavailable,
        "Not connected yet",
        detail,
    ))
}

const MAX_LAST_ERROR_LEN: usize = 512;

/// A failed attempt's error as commands and the retry log report it: one line, capped,
/// without trailing whitespace.
fn last_attempt_error(error: &str) -> String {
    error[..error.floor_char_boundary(MAX_LAST_ERROR_LEN)]
        .trim_end()
        .replace('\n', " ")
}

fn background_password(config: &ConnectionRequest) -> Option<String> {
    config
        .authentication_info
        .as_ref()
        .and_then(|info| info.password.clone())
}

/// Between attempts the task holds only weak references, so closing the client stops
/// the retries and the IAM token refresh.
fn spawn_background_connect(
    client: &Client,
    retry_strategy: RetryStrategy,
    attempt_timeout: Duration,
) {
    let shared = Arc::downgrade(&client.shared);
    let iam_token_manager = client.iam_token_manager.as_ref().map(Arc::downgrade);
    let otel_metadata = client.otel_metadata.clone();
    tokio::spawn(async move {
        let mut backoff = retry_strategy.get_infinite_backoff_dur_iterator();
        loop {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            // Every client clone holds the IAM manager, so a dead one means no client.
            let iam_token_manager = match iam_token_manager.as_ref().map(Weak::upgrade) {
                Some(None) => return,
                manager => manager.flatten(),
            };
            let client = Client {
                shared,
                iam_token_manager,
                otel_metadata: otel_metadata.clone(),
            };
            let error =
                match tokio::time::timeout(attempt_timeout, client.connect_in_background_once())
                    .await
                {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) => last_attempt_error(&e.to_string()),
                    Err(_) => "timed out".to_string(),
                };
            client.record_background_connect_error(&error).await;
            drop(client);
            let Some(delay) = backoff.next() else {
                return;
            };
            log_warn(
                "background connect",
                format!("Connect failed ({error}), retrying in {delay:?}"),
            );
            tokio::time::sleep(delay).await;
        }
    });
}

/// Counts a request timeout in `glide.timeout_errors`, if telemetry is initialized.
fn record_timeout_error() {
    if let Err(e) = GlideOpenTelemetry::record_timeout_error() {
        log_error(
            "OpenTelemetry:timeout_error",
            format!("Failed to record timeout error: {e}"),
        );
    }
}

/// Detail of the error returned, on the scope and pooled paths, when a rotation
/// re-AUTH is answered QUEUED. The known cause is a DISCARD the server refused:
/// the refusal flags the transaction, so EXEC answers EXECABORT and the queued
/// AUTH never runs.
const QUEUED_REAUTH_DETAIL: &str = "if EXEC commits, its reply includes the AUTH's; the first command after EXEC or DISCARD re-authenticates";

/// The error for a command on a scope connection whose rotation re-AUTH was
/// answered QUEUED: the command was not sent.
pub(crate) fn queued_scope_reauth_error() -> RedisError {
    RedisError::from((
        ErrorKind::ClientError,
        "scope re-authentication was queued in an open transaction; the command was not sent",
        QUEUED_REAUTH_DETAIL.to_string(),
    ))
}

/// How a scope connection's rotation re-AUTH ended, when the server answered it
/// without an error.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScopeReauth {
    /// The connection is on the current credential: it needed no AUTH, or the
    /// AUTH ran and the bookmark advanced.
    Current,
    /// The AUTH was answered QUEUED: a transaction the caller lost track of is
    /// open, so the AUTH hasn't run and the bookmark stays.
    Queued,
}

/// Counts `result` in `glide.timeout_errors` if it failed by timing out.
fn record_if_timed_out<T>(result: &RedisResult<T>) {
    if matches!(result, Err(e) if e.is_timeout()) {
        record_timeout_error();
    }
}

/// The error a request fails with once the user closed the client.
fn client_closed() -> RedisError {
    RedisError::from((ErrorKind::ClientClosed, "Client was closed"))
}

/// How long creating a client, eagerly or on a lazy client's first command, may take: the
/// connection timeout plus a margin, so the connection logic inside can finish before this
/// outer timeout fires.
fn creation_timeout(request: &ConnectionRequest) -> Duration {
    request.get_connection_timeout() + Duration::from_millis(500)
}

async fn run_with_timeout<T>(
    timeout: Option<Duration>,
    future: impl futures::Future<Output = RedisResult<T>> + Send,
) -> redis::RedisResult<T> {
    match timeout {
        Some(duration) => match tokio::time::timeout(duration, future).await {
            Ok(result) => result,
            Err(_) => {
                record_timeout_error();
                Err(io::Error::from(io::ErrorKind::TimedOut).into())
            }
        },
        None => future.await,
    }
}

/// Extension to the request timeout for blocking commands to ensure we won't return with timeout error before the server responded
const BLOCKING_CMD_TIMEOUT_EXTENSION: f64 = 0.5; // seconds

enum TimeUnit {
    Milliseconds = 1000,
    Seconds = 1,
}

/// Enumeration representing different request timeout options.
#[derive(Default, PartialEq, Debug)]
enum RequestTimeoutOption {
    // Indicates no timeout should be set for the request.
    NoTimeout,
    // Indicates the request timeout should be based on the client's configured timeout.
    #[default]
    ClientConfig,
    // Indicates the request timeout should be based on the timeout specified in the blocking command.
    BlockingCommand(Duration),
}

/// Helper function for parsing a timeout argument to f64.
/// Attempts to parse the argument found at `timeout_idx` from bytes into an f64.
fn parse_timeout_to_f64(cmd: &Cmd, timeout_idx: usize) -> RedisResult<f64> {
    let create_err = |err_msg| {
        RedisError::from((
            ErrorKind::ResponseError,
            err_msg,
            format!(
                "Expected to find timeout value at index {:?} for command {:?}.",
                timeout_idx,
                std::str::from_utf8(&cmd.command().unwrap_or_default()),
            ),
        ))
    };
    let timeout_bytes = cmd
        .arg_idx(timeout_idx)
        .ok_or(create_err("Couldn't find timeout index"))?;
    let timeout_str = std::str::from_utf8(timeout_bytes)
        .map_err(|_| create_err("Failed to parse the timeout argument to string"))?;
    timeout_str
        .parse::<f64>()
        .map_err(|_| create_err("Failed to parse the timeout argument to f64"))
}

/// Attempts to get the timeout duration from the command argument at `timeout_idx`.
/// If the argument can be parsed into a duration, it returns the duration in seconds with BlockingCmdTimeout.
/// If the timeout argument value is zero, NoTimeout will be returned. Otherwise, ClientConfigTimeout is returned.
fn get_timeout_from_cmd_arg(
    cmd: &Cmd,
    timeout_idx: usize,
    time_unit: TimeUnit,
) -> RedisResult<RequestTimeoutOption> {
    let timeout_secs = parse_timeout_to_f64(cmd, timeout_idx)? / ((time_unit as i32) as f64);
    if timeout_secs < 0.0 {
        // Timeout cannot be negative, return the client's configured request timeout
        Err(RedisError::from((
            ErrorKind::ResponseError,
            "Timeout cannot be negative",
            format!("Received timeout = {timeout_secs:?}."),
        )))
    } else if timeout_secs == 0.0 {
        // `0` means we should set no timeout
        Ok(RequestTimeoutOption::NoTimeout)
    } else {
        // We limit the maximum timeout due to restrictions imposed by Redis and the Duration crate
        if timeout_secs > u32::MAX as f64 {
            Err(RedisError::from((
                ErrorKind::ResponseError,
                "Timeout is out of range, max timeout is 2^32 - 1 (u32::MAX)",
                format!("Received timeout = {timeout_secs:?}."),
            )))
        } else {
            // Extend the request timeout to ensure we don't timeout before receiving a response from the server.
            Ok(RequestTimeoutOption::BlockingCommand(
                Duration::from_secs_f64(
                    (timeout_secs + BLOCKING_CMD_TIMEOUT_EXTENSION).min(u32::MAX as f64),
                ),
            ))
        }
    }
}

/// Returns true for commands that can legitimately run long on the server: commands
/// with a blocking timeout, such as `BLPOP` or `XREAD BLOCK`, the FalkorDB graph
/// commands the server flags `blocking`, and RDMA transfers (which must not be cut
/// short). They are excluded from latency tracking (they distort p99), and the pool
/// abandon monitor skips clients executing them. If one fails with an I/O error,
/// timeout or dropped connection, its pooled client is discarded rather than
/// reused, and its scoped connection is treated as poisoned.
pub fn is_blocking_command(cmd: &Cmd) -> bool {
    // The name on the stack: the bindings check the commands they accept.
    is_blocking_cmd_named(cmd, name_bytes(&CmdName::of(cmd)))
}

/// [`is_blocking_command`] with the uppercased command name (`Routable::command()`
/// bytes) already computed, so the `send_command` path does not allocate it again.
fn is_blocking_cmd_named(cmd: &Cmd, upper_name: &[u8]) -> bool {
    match upper_name {
        b"XREAD" | b"XREADGROUP" => cmd.position(b"BLOCK").is_some(),
        // The only arg-dependent case, XREAD/XREADGROUP, is handled above via
        // `cmd.position`.
        name => is_blocking_upper_name(name),
    }
}

/// Blocking-command check that avoids building a `redis::Cmd`.
///
/// `name` is the command name (matched case-insensitively); `args` are the
/// remaining arguments, scanned only for the `BLOCK` token of XREAD/XREADGROUP.
/// This lets FFI hot paths detect blocking commands without allocating a `Cmd`
/// and copying every argument byte (e.g. a large SET payload). It recognizes the
/// exact same set as [`is_blocking_command`].
pub fn is_blocking_command_name(name: &[u8], args: &[Vec<u8>]) -> bool {
    let upper = name.to_ascii_uppercase();
    match upper.as_slice() {
        // BLOCK is matched case-insensitively, mirroring `Cmd::position`.
        b"XREAD" | b"XREADGROUP" => args.iter().any(|a| a.eq_ignore_ascii_case(b"BLOCK")),
        name => is_blocking_upper_name(name),
    }
}

/// The argument-independent blocking commands, by uppercased name. Shared by
/// [`is_blocking_command`] and [`is_blocking_command_name`] so the two recognize
/// the same set; XREAD/XREADGROUP (blocking only with `BLOCK`) are handled by the
/// callers.
fn is_blocking_upper_name(upper_name: &[u8]) -> bool {
    match upper_name {
        b"BLPOP" | b"BRPOP" | b"BLMOVE" | b"BZPOPMAX" | b"BZPOPMIN" | b"BRPOPLPUSH" | b"BLMPOP"
        | b"BZMPOP" | b"WAIT" | b"WAITAOF" => true,
        // An RDMA transfer is treated as blocking so that nothing which gives up
        // on slow commands, such as the pool abandon monitor or the scope
        // watchdog, cuts it short, and so that its wait is not tracked as latency.
        // A transfer cut short ends without the server's reply, which revokes its
        // region and loses the caller's buffer.
        b"BLOB.RDMA_GET" | b"BLOB.RDMA_SET" => true,
        // FalkorDB flags these `blocking`: it runs them on its own worker threads,
        // and a query, or a `GRAPH.MEMORY USAGE` walk of a large graph, can
        // legitimately run far longer than an ordinary command.
        // Being here keeps them out of latency tracking and stops the pool
        // abandon monitor and the scope watchdog from cutting them short. The
        // request timeout from `get_request_timeout` still applies.
        b"GRAPH.QUERY" | b"GRAPH.RO_QUERY" | b"GRAPH.EXPLAIN" | b"GRAPH.PROFILE"
        | b"GRAPH.MEMORY" | b"GRAPH.RECORD" => true,
        _ => false,
    }
}

/// A partial-results fan-out stops waiting this long before `request_timeout`
/// and its watchdog fires this long after, so the reply reaches the caller
/// before the watchdog fails the request (if the runtime is too busy, it still
/// times out as a plain call would). At least 2 ms (at most a quarter of the
/// timeout), since a smaller gap is within timer jitter.
fn partial_results_margin(request_timeout: Duration) -> Duration {
    (request_timeout / 10)
        .max(Duration::from_millis(2).min(request_timeout / 4))
        .min(Duration::from_millis(100))
}

/// Whether the circuit breaker counts `error` as the client failing to reach
/// the server. Timeouts count separately, when the breaker counts them.
fn counts_as_connection_failure(error: &RedisError) -> bool {
    matches!(
        error.kind(),
        ErrorKind::IoError | ErrorKind::FatalSendError | ErrorKind::FatalReceiveError
    ) || error.is_connection_dropped()
}

/// Returns whether any node in a partial result timed out and, when no node
/// answered, the error the circuit breaker counts instead of the plain call's.
/// The plain call fails with the first node error to arrive, and a timeout
/// arrives last, so the first connection error counts, else a timeout if no
/// other node failed. Error replies are not counted, as for a plain call. A
/// node with no connection, which the plain call leaves out, changes nothing.
fn partial_results_failure(entries: &[(Value, Value)]) -> (bool, Option<RedisError>) {
    let mut answered = false;
    let mut timed_out = false;
    let mut failed = false;
    let mut connection_error = None;
    for (_, value) in entries {
        let Value::ServerError(error) = value else {
            answered = true;
            continue;
        };
        let error = RedisError::from(error.clone());
        if error.is_timeout() {
            timed_out = true;
        } else if counts_as_connection_failure(&error) {
            connection_error.get_or_insert(error);
        } else if error.kind() != ErrorKind::ConnectionNotFoundForRoute {
            failed = true;
        }
    }
    let failure = if answered {
        None
    } else {
        connection_error.or_else(|| {
            (timed_out && !failed).then(|| io::Error::from(io::ErrorKind::TimedOut).into())
        })
    };
    (timed_out, failure)
}

/// Whether a command with this uppercased name (`Routable::command()` bytes) runs
/// one of the connection-state post-hooks in `execute_command_owned`, which need a
/// `Client` clone. Exactly the commands matched by `is_client_set_name_command`,
/// `is_select_command`, `is_auth_command`, `is_hello_command` and
/// `is_reset_command`.
fn needs_post_hook(upper_name: &[u8]) -> bool {
    matches!(
        upper_name,
        b"CLIENT SETNAME" | b"SELECT" | b"AUTH" | b"HELLO" | b"RESET"
    )
}

fn get_request_timeout(cmd: &Cmd, default_timeout: Duration) -> RedisResult<Option<Duration>> {
    let command = cmd.command().unwrap_or_default();
    get_request_timeout_named(cmd, &command, default_timeout)
}

/// [`get_request_timeout`] with the uppercased command name (`Routable::command()`
/// bytes) already computed, so the `send_command` path does not allocate it again.
fn get_request_timeout_named(
    cmd: &Cmd,
    command: &[u8],
    default_timeout: Duration,
) -> RedisResult<Option<Duration>> {
    let timeout = match command {
        b"BLPOP" | b"BRPOP" | b"BLMOVE" | b"BZPOPMAX" | b"BZPOPMIN" | b"BRPOPLPUSH" => {
            get_timeout_from_cmd_arg(cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds)
        }
        b"BLMPOP" | b"BZMPOP" => get_timeout_from_cmd_arg(cmd, 1, TimeUnit::Seconds),
        b"XREAD" | b"XREADGROUP" => cmd
            .position(b"BLOCK")
            .map(|idx| get_timeout_from_cmd_arg(cmd, idx + 1, TimeUnit::Milliseconds))
            .unwrap_or(Ok(RequestTimeoutOption::ClientConfig)),
        b"WAIT" | b"WAITAOF" => {
            let idx = if command == b"WAITAOF" { 3 } else { 2 };
            get_timeout_from_cmd_arg(cmd, idx, TimeUnit::Milliseconds)
        }
        // An RDMA transfer should not have a timeout, and neither does the
        // `BLOB.RDMA_HELLO` handshake the first transfer on a connection sends.
        //
        // Timing out would end the transfer without the server's reply, so its
        // region would be revoked and the caller's buffer lost, even if the
        // server was about to answer.
        //
        // To abort a transfer, revoke its region or call `Client::close_rdma`.
        b"BLOB.RDMA_GET" | b"BLOB.RDMA_SET" => Ok(RequestTimeoutOption::NoTimeout),
        _ => Ok(RequestTimeoutOption::ClientConfig),
    }?;

    match timeout {
        RequestTimeoutOption::NoTimeout => Ok(None),
        RequestTimeoutOption::ClientConfig => Ok(Some(default_timeout)),
        RequestTimeoutOption::BlockingCommand(blocking_cmd_duration) => {
            Ok(Some(blocking_cmd_duration))
        }
    }
}

impl Client {
    /// Returns the parent client's IAM token manager, if IAM authentication is configured.
    /// Used by scoped connections to authenticate as the IAM identity instead of
    /// running unauthenticated.
    #[cfg(feature = "proto")]
    pub(crate) fn iam_token_manager(&self) -> Option<&Arc<crate::iam::IAMTokenManager>> {
        self.iam_token_manager.as_ref()
    }

    /// Checks if the given command is a SELECT command.
    /// Returns true if the command is "SELECT", false otherwise.
    /// Handles cases where command() returns None gracefully.
    /// Note: The underlying redis-rs library normalizes commands to uppercase.
    fn is_select_command(&self, cmd: &Cmd) -> bool {
        // arg_idx(0) borrows the command name; cmd.command() would allocate an
        // uppercased Vec on every call, and this runs on the hot send_command path.
        cmd.arg_idx(0)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"SELECT"))
    }

    /// Extracts the database ID from a SELECT command.
    /// Parses the first argument of the SELECT command as an i64 database ID.
    /// Returns appropriate errors for invalid formats or missing arguments.
    fn extract_database_id_from_select(&self, cmd: &Cmd) -> RedisResult<i64> {
        // For both redis::cmd("SELECT").arg("5") and redis::Cmd::new().arg("SELECT").arg("5")
        // the database ID is at arg_idx(1)
        cmd.arg_idx(1)
            .ok_or_else(|| {
                RedisError::from((
                    ErrorKind::ResponseError,
                    "SELECT command missing database argument",
                ))
            })
            .and_then(|db_bytes| {
                std::str::from_utf8(db_bytes)
                    .map_err(|_| {
                        RedisError::from((ErrorKind::ResponseError, "Invalid database ID format"))
                    })
                    .and_then(|db_str| {
                        db_str.parse::<i64>().map_err(|_| {
                            RedisError::from((
                                ErrorKind::ResponseError,
                                "Database ID must be a valid integer",
                            ))
                        })
                    })
            })
    }

    /// Handles SELECT command processing after successful execution.
    /// Updates database state for standalone, cluster, and lazy clients.
    ///
    /// Note: `db_namespace` is updated on `&mut self`, but `Client` is cloned
    /// into each request handler. If concurrent tasks issue SELECT, a cloned
    /// Client may report a stale `db_namespace` in OTel spans. This is an
    /// acceptable trade-off since concurrent SELECTs are rare in practice.
    async fn handle_select_command(&mut self, cmd: &Cmd) -> RedisResult<()> {
        let database_id = self.extract_database_id_from_select(cmd)?;

        self.update_stored_database_id(database_id).await?;
        // Keep OTel db.namespace in sync
        Arc::make_mut(&mut self.otel_metadata).db_namespace = database_id.to_string();
        // Keep current_database in sync (used by scope connections to inherit parent state)
        self.shared
            .current_database
            .store(database_id as u32, Ordering::Release);
        Ok(())
    }

    /// Updates the stored database ID for different client types.
    /// Handles standalone, cluster, and lazy clients appropriately.
    /// Ensures thread-safe updates using existing synchronization mechanisms.
    async fn update_stored_database_id(&self, database_id: i64) -> RedisResult<()> {
        let mut guard = self.internal_client.write().await;
        match &mut *guard {
            ClientWrapper::Standalone(client) => {
                client.update_connection_database(database_id).await?;
                Ok(())
            }
            ClientWrapper::Cluster { client, .. } => {
                // Update cluster connection database configuration
                client.update_connection_database(database_id).await?;
                Ok(())
            }
            ClientWrapper::Lazy(_) => self.lazy_after_discard(),
        }
    }

    /// Checks if the given command is a CLIENT SETNAME command.
    /// Returns true if the command is "CLIENT SETNAME", false otherwise.
    fn is_client_set_name_command(&self, cmd: &Cmd) -> bool {
        // Check if the command is "CLIENT SETNAME"
        cmd.command()
            .is_some_and(|bytes| bytes == b"CLIENT SETNAME")
    }

    /// Extracts the client name from a CLIENT SETNAME command.
    /// Parses the client name argument from the CLIENT SETNAME command.
    /// Returns None if the argument is missing or invalid.
    fn extract_client_name_from_client_set_name(&self, cmd: &Cmd) -> Option<String> {
        // For redis::cmd("CLIENT").arg("SETNAME").arg("name")
        // the client name is at arg_idx(2) (after "SETNAME")
        cmd.arg_idx(2).and_then(|name_bytes| {
            std::str::from_utf8(name_bytes)
                .ok()
                .map(|name_str| name_str.to_string())
        })
    }

    /// Handles CLIENT SETNAME command processing after successful execution.
    /// Updates connection name state for standalone, cluster, and lazy clients.
    async fn handle_client_set_name_command(&mut self, cmd: &Cmd) -> RedisResult<()> {
        // Extract client name from the CLIENT SETNAME command
        let client_name = self.extract_client_name_from_client_set_name(cmd);

        // Update client name state for all client types
        self.update_stored_client_name(client_name).await?;
        Ok(())
    }

    /// Updates the stored client name for different client types.
    /// Handles standalone, cluster, and lazy clients appropriately.
    /// Ensures thread-safe updates using existing synchronization mechanisms.
    async fn update_stored_client_name(&self, client_name: Option<String>) -> RedisResult<()> {
        let mut guard = self.internal_client.write().await;
        match &mut *guard {
            ClientWrapper::Standalone(client) => {
                client.update_connection_client_name(client_name).await?;
                Ok(())
            }
            ClientWrapper::Cluster { client, .. } => {
                // Update cluster connection database configuration
                client.update_connection_client_name(client_name).await?;
                Ok(())
            }
            ClientWrapper::Lazy(_) => self.lazy_after_discard(),
        }
    }

    /// Checks if the given command is an AUTH command.
    /// Returns true if the command is "AUTH", false otherwise.
    fn is_auth_command(&self, cmd: &Cmd) -> bool {
        cmd.command().is_some_and(|bytes| bytes == b"AUTH")
    }

    /// Extracts authentication information from an AUTH command.
    /// Returns (username, password) tuple where username is None for password-only auth.
    ///
    /// AUTH command formats:
    /// - AUTH password (args: \[password\])
    /// - AUTH username password (args: \[username, password\])
    fn extract_auth_info(&self, cmd: &Cmd) -> (Option<String>, Option<String>) {
        // Get the first argument
        let first_arg = cmd
            .arg_idx(1)
            .and_then(|bytes| std::str::from_utf8(bytes).ok().map(|s| s.to_string()));

        // Get the second argument
        let second_arg = cmd
            .arg_idx(2)
            .and_then(|bytes| std::str::from_utf8(bytes).ok().map(|s| s.to_string()));

        match (first_arg, second_arg) {
            // AUTH username password
            (Some(username), Some(password)) => (Some(username), Some(password)),
            // AUTH password
            (Some(password), None) => (None, Some(password)),
            // Invalid AUTH command
            _ => (None, None),
        }
    }

    /// Handles AUTH command processing after successful execution.
    /// Updates username and password state for standalone, cluster, and lazy clients.
    async fn handle_auth_command(&mut self, cmd: &Cmd) -> RedisResult<()> {
        let (username, password) = self.extract_auth_info(cmd);
        // A one-argument AUTH authenticates the default user, so the stored
        // username is cleared, not kept.
        if password.is_some() {
            self.update_stored_username(username.clone()).await?;
            self.update_stored_password(password.clone()).await?;
        }

        self.record_credentials(username, password);
        Ok(())
    }

    /// Updates the stored username for different client types.
    async fn update_stored_username(&self, username: Option<String>) -> RedisResult<()> {
        let mut guard = self.internal_client.write().await;
        match &mut *guard {
            ClientWrapper::Standalone(client) => {
                client.update_connection_username(username).await?;
            }
            ClientWrapper::Cluster { client, .. } => {
                client.update_connection_username(username).await?;
            }
            ClientWrapper::Lazy(_) => self.lazy_after_discard()?,
        }
        Ok(())
    }

    /// Updates the stored password for different client types.
    async fn update_stored_password(&self, password: Option<String>) -> RedisResult<()> {
        let mut guard = self.internal_client.write().await;
        self.update_wrapper_password(&mut guard, password).await
    }

    async fn update_wrapper_password(
        &self,
        wrapper: &mut ClientWrapper,
        password: Option<String>,
    ) -> RedisResult<()> {
        match wrapper {
            ClientWrapper::Standalone(client) => {
                client.update_connection_password(password).await?;
            }
            ClientWrapper::Cluster { client, .. } => {
                client.update_connection_password(password).await?;
            }
            ClientWrapper::Lazy(_) => self.lazy_after_discard()?,
        }
        Ok(())
    }

    /// The handle scope connections read, or `None` for an IAM client: its scopes
    /// AUTH with the token manager, and the borrow-time reconcile routes the token
    /// through `update_connection_password`, which would otherwise keep a second
    /// copy of it that nothing reads.
    fn static_credentials(&self) -> Option<&credentials::CredentialsHandle> {
        self.iam_token_manager
            .is_none()
            .then_some(&self.credentials)
    }

    /// Mirror the credentials a successful `AUTH`/`HELLO` carried, as one write
    /// that sets both fields.
    fn record_credentials(&self, username: Option<String>, password: Option<String>) {
        if password.is_none() {
            return;
        }
        if let Some(handle) = self.static_credentials() {
            handle.update(|credentials| {
                credentials.username = username;
                credentials.password = password;
            });
        }
    }

    /// Checks if the given command is a HELLO command.
    /// Returns true if the command is "HELLO", false otherwise.
    fn is_hello_command(&self, cmd: &Cmd) -> bool {
        cmd.command().is_some_and(|bytes| bytes == b"HELLO")
    }

    /// Extracts protocol version and optional auth info from a HELLO command.
    /// Returns (protocol_version, username, password, client_name) tuple.
    ///
    /// HELLO command formats:
    /// - HELLO 3
    /// - HELLO 3 AUTH username password
    /// - HELLO 3 SETNAME clientname
    /// - HELLO 3 AUTH username password SETNAME clientname
    fn extract_hello_info(
        &self,
        cmd: &Cmd,
    ) -> (
        Option<redis::ProtocolVersion>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) {
        // Get protocol version (first argument)
        let protocol = cmd.arg_idx(1).and_then(|bytes| {
            std::str::from_utf8(bytes).ok().and_then(|s| match s {
                "2" => Some(redis::ProtocolVersion::RESP2),
                "3" => Some(redis::ProtocolVersion::RESP3),
                _ => None,
            })
        });

        let mut username = None;
        let mut password = None;
        let mut client_name = None;

        // Parse optional arguments (AUTH username password, SETNAME name)
        let mut idx = 2;
        while let Some(arg) = cmd.arg_idx(idx) {
            if let Ok(arg_str) = std::str::from_utf8(arg) {
                match arg_str.to_uppercase().as_str() {
                    "AUTH" => {
                        // Next two args are username and password
                        username = cmd.arg_idx(idx + 1).and_then(|bytes| {
                            std::str::from_utf8(bytes).ok().map(|s| s.to_string())
                        });
                        password = cmd.arg_idx(idx + 2).and_then(|bytes| {
                            std::str::from_utf8(bytes).ok().map(|s| s.to_string())
                        });
                        idx += 3;
                    }
                    "SETNAME" => {
                        // Next arg is client name
                        client_name = cmd.arg_idx(idx + 1).and_then(|bytes| {
                            std::str::from_utf8(bytes).ok().map(|s| s.to_string())
                        });
                        idx += 2;
                    }
                    _ => {
                        idx += 1;
                    }
                }
            } else {
                break;
            }
        }

        (protocol, username, password, client_name)
    }

    /// Handles HELLO command processing after successful execution.
    /// Updates protocol version and optionally auth info and client name.
    async fn handle_hello_command(&mut self, cmd: &Cmd) -> RedisResult<()> {
        let (protocol, username, password, client_name) = self.extract_hello_info(cmd);

        // Update protocol version if provided
        if let Some(protocol) = protocol {
            self.update_stored_protocol(protocol).await?;
        }

        // Update username if provided
        if username.is_some() {
            self.update_stored_username(username.clone()).await?;
        }

        // Update password if provided
        if password.is_some() {
            self.update_stored_password(password.clone()).await?;
        }

        self.record_credentials(username, password);

        // Update client name if provided
        if client_name.is_some() {
            self.update_stored_client_name(client_name).await?;
        }

        Ok(())
    }

    /// Updates the stored protocol version for different client types.
    async fn update_stored_protocol(&self, protocol: redis::ProtocolVersion) -> RedisResult<()> {
        let mut guard = self.internal_client.write().await;
        match &mut *guard {
            ClientWrapper::Standalone(client) => {
                client.update_connection_protocol(protocol).await?;
                Ok(())
            }
            ClientWrapper::Cluster { client, .. } => {
                client.update_connection_protocol(protocol).await?;
                Ok(())
            }
            ClientWrapper::Lazy(_) => self.lazy_after_discard(),
        }
    }

    fn is_reset_command(&self, cmd: &Cmd) -> bool {
        // Same borrowed, case-insensitive check as `is_select_command`.
        cmd.arg_idx(0)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"RESET"))
    }

    async fn handle_reset_command(&mut self) -> RedisResult<()> {
        // RESET resets the connection to its initial state per the Valkey spec.
        // https://valkey.io/commands/reset/
        //
        // TRACKED - glide-core updates these so reconnections restore the post-RESET state:
        //   SELECTs database 0                       -> update_stored_database_id(0)
        //   Clears client name                       -> update_stored_client_name(None)
        //   Sets protocol to RESP2                   -> update_stored_protocol(RESP2)
        //   Aborts Pub/Sub subscription state        -> remove_desired_subscriptions(all kinds)
        //     (prevents synchronizer from resubscribing on reconnect)
        //   The command itself (pooled clients)      -> flags `unresettable` at dispatch:
        //                                               release can't re-AUTH, so it discards
        //
        // NOT TRACKED - no glide-core state to update:
        //   Deauthenticates the connection           -> auth credentials kept for reconnect;
        //     (requires AUTH to reauthenticate)         live connection is deauthed until
        //                                               reconnect or manual AUTH call
        //   Discards current MULTI transaction       -> glide sends MULTI+cmds+EXEC as a
        //                                               single pipeline; no persistent state
        //   Unwatches all WATCHed keys               -> per-connection; a pooled client
        //                                               is discarded anyway (see above)
        //   Disables CLIENT TRACKING                 -> not tracked; gap exists if
        //                                               client-side caching is active
        //   Sets connection to READWRITE mode         -> not tracked; glide does not
        //                                               persist read/write mode per connection
        //   Cancels ASKING mode (cluster)             -> one-shot flag sent inline,
        //                                               not persisted by glide-core
        //   Sets CLIENT REPLY to ON                  -> a pooled client is discarded
        //   Exits MONITOR mode                          anyway (see above)
        //   Turns off NO-EVICT mode                  -> not tracked; per-connection hint
        //   Turns off NO-TOUCH mode                  -> not tracked; per-connection hint
        self.update_stored_database_id(0).await?;
        // RESET returns the connection to db 0; keep the drift signal the pool
        // release check reads (`current_database`) in sync, not just the resync db.
        self.shared.current_database.store(0, Ordering::Release);
        self.update_stored_client_name(None).await?;
        self.update_stored_protocol(redis::ProtocolVersion::RESP2)
            .await?;
        Arc::make_mut(&mut self.otel_metadata).db_namespace = "0".to_string();
        for kind in [
            redis::PubSubSubscriptionKind::Exact,
            redis::PubSubSubscriptionKind::Pattern,
            redis::PubSubSubscriptionKind::Sharded,
        ] {
            self.pubsub_synchronizer
                .remove_desired_subscriptions(None, kind);
        }
        Ok(())
    }

    async fn get_or_initialize_client(&self) -> RedisResult<ClientWrapper> {
        // Checked here as well as in the send paths, so a discarded client's
        // non-send calls (scripts, scans, AUTH) fail too. Scopes use their own
        // connection and check the parent in `scope.rs`.
        self.reject_if_pool_discarded()?;
        // Read before waiting: a connect attempt in progress holds the lock.
        let failures_seen = self.lazy_connect_failures.load(Ordering::Acquire);
        {
            let guard = self.internal_client.read().await;
            match &*guard {
                ClientWrapper::Lazy(lazy) if lazy.config.connect_in_background => {
                    if self.killed.load(Ordering::Acquire) {
                        return Err(client_closed());
                    }
                    return Err(not_connected_yet(lazy.last_error.as_deref()));
                }
                ClientWrapper::Lazy(_) => {}
                _ => return Ok(guard.clone()), // ✅ Already initialized, return clone
            }
        }

        // Handle lazy client initialization
        let (config, push_sender) = {
            let mut guard = self.internal_client.write().await;
            if let ClientWrapper::Lazy(lazy_client) = &mut *guard {
                let config = lazy_client.config.clone();
                let push_sender = lazy_client.push_sender.clone();
                (config, push_sender)
            } else {
                // Another thread initialized it while we were waiting
                return Ok(guard.clone());
            }
        };
        // Bounded like an eager creation, which waits for the subscriptions inside its
        // timeout: a subscription that can't sync would otherwise hold the commands that waited
        // for this first connect, and a close() waiting for them, forever.
        let sync_timeout_ms =
            u64::try_from(creation_timeout(&config).as_millis()).unwrap_or(u64::MAX);

        let mut guard = self.internal_client.write().await;
        // A discard while the config was copied leaves the placeholder here.
        self.reject_if_pool_discarded()?;
        if self.killed.load(Ordering::Acquire) {
            return Err(RedisError::from((
                ErrorKind::ClientClosed,
                "Client was closed before the lazy connection was established",
            )));
        }
        if let ClientWrapper::Lazy(lazy_client) = &*guard
            && let Some(err) = &lazy_client.last_failure
            && self.lazy_connect_failures.load(Ordering::Acquire) != failures_seen
        {
            // This command waited through that attempt.
            return Err(err.clone_mostly("Lazy connect failed"));
        }
        if let ClientWrapper::Lazy(_) = &*guard {
            // Bounded like an eager creation: a server that accepts the connection but never
            // answers would otherwise hold the write lock, and every queued command, forever.
            let timeout = creation_timeout(&config);
            // Boxed: this await state would otherwise be part of every command's future.
            let created = Box::pin(tokio::time::timeout(
                timeout,
                self.connect_lazy_config(config, push_sender),
            ))
            .await
            .unwrap_or_else(|_| {
                Err(RedisError::from((
                    ErrorKind::IoError,
                    "Lazy connect failed",
                    "connection attempt timed out".to_string(),
                )))
            });
            // kill() waits for this attempt: the command that waited through it fails as
            // closed, and a connection the attempt opened is dropped, which closes it.
            if self.killed.load(Ordering::Acquire) {
                return Err(client_closed());
            }
            let (wrapper, cert_material) = match created {
                Ok(created) => created,
                Err(err) => {
                    if let ClientWrapper::Lazy(lazy_client) = &mut *guard {
                        lazy_client.last_failure =
                            Some(Arc::new(err.clone_mostly("Lazy connect failed")));
                    }
                    self.lazy_connect_failures.fetch_add(1, Ordering::Release);
                    return Err(err);
                }
            };

            // Replace the lazy client with the real client
            let _ = self.cert_material.set(cert_material);
            *guard = wrapper;
        }

        // We must drop the guard so the pubsub synchronizer can acquire it when subscribing
        // to channels provided via config. Keeping the guard would cause a deadlock. We wait
        // for the subscription here to ensure the lazy client is subscribed immediately upon creation.
        drop(guard);
        if let Err(e) = self
            .pubsub_synchronizer
            .wait_for_sync(sync_timeout_ms, None, None, None)
            .await
        {
            log_warn(
                "Client::new",
                format!("Failed to establish initial subscriptions within timeout: {e:?}"),
            );
        }

        // Re-acquire for the return
        let guard = self.internal_client.read().await;
        self.reject_if_pool_discarded()?;
        Ok(guard.clone()) // ✅ Return clone of the now-initialized wrapper
    }

    /// Closes the underlying connections once the requests counted with
    /// [`Self::track_request`] have ended.
    ///
    /// It does not wait for other requests in flight: a blocking command
    /// (`XREADGROUP ... BLOCK`, `BLPOP`, ...) is cut off and the server discards it. Pending
    /// requests fail with `ClientClosed`. The client must not be used afterwards.
    ///
    /// During a lazy client's first connect it waits for that attempt to end, which takes at
    /// most the connection timeout plus 500 ms.
    ///
    /// A pool-managed client is left open: its pool lends it to the next borrower and closes
    /// it when it discards it.
    pub async fn kill(&self) {
        if self.is_pool_managed.load(Ordering::Acquire) {
            return;
        }
        // Each tracked request ends within its request timeout, after the lazy first connect
        // and its subscriptions when it waits for them (each bounded by the connection
        // timeout plus 500 ms).
        loop {
            // Registered before the count is read, so a request that ends between the two
            // still wakes it.
            let none_left = self.no_unfinished_requests.notified();
            if self.unfinished_requests.load(Ordering::Acquire) == 0 {
                break;
            }
            none_left.await;
        }
        // Set after the wait, so a tracked request can still make a lazy client's first
        // connect. A lazy client that has not connected yet checks this flag under the write
        // lock in get_or_initialize_client and refuses to connect.
        self.killed.store(true, Ordering::Release);
        self.internal_client.read().await.kill();
    }

    /// Counts a request as unfinished until the returned guard drops. [`Self::kill`] lets
    /// every unfinished request end before it closes the connections, so a command sent just
    /// before a close still reaches the server. A binding takes one when it accepts a request,
    /// before it hands the request to another task, and not for a blocking command, which
    /// `kill()` is meant to cut off.
    pub fn track_request(&self) -> UnfinishedRequest {
        self.unfinished_requests.fetch_add(1, Ordering::Relaxed);
        UnfinishedRequest(Arc::clone(&self.shared))
    }

    /// A request that [`Self::kill`] cut off fails as a closed client, not as a disconnect
    /// the client would reconnect from.
    fn closed_if_killed<T>(&self, result: RedisResult<T>) -> RedisResult<T> {
        match result {
            Err(err)
                if self.killed.load(Ordering::Acquire)
                    && (err.is_unrecoverable_error() || err.is_connection_dropped()) =>
            {
                Err(client_closed())
            }
            result => result,
        }
    }

    /// Returns the cert material too, to save only once the wrapper is installed.
    async fn connect_lazy_config(
        &self,
        mut config: ConnectionRequest,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    ) -> RedisResult<(ClientWrapper, InheritedCertMaterial)> {
        config.lazy_connect = false;
        config.connect_in_background = false;
        let iam_manager_ref = self.iam_token_manager.as_ref();
        if config.cluster_mode_enabled {
            let (client, cert_material_manager, cert_material) = create_cluster_client(
                config,
                push_sender,
                iam_manager_ref,
                self.pubsub_synchronizer.clone(),
                None,
            )
            .await?;
            let wrapper = ClientWrapper::Cluster {
                client,
                _cert_material_manager: cert_material_manager,
            };
            Ok((wrapper, cert_material))
        } else {
            let client = StandaloneClient::create_client(
                config,
                push_sender,
                iam_manager_ref,
                Some(self.pubsub_synchronizer.clone()),
            )
            .await
            // TODO #7653: Return a connection error, not a request error.
            .map_err(|e| {
                RedisError::from((
                    ErrorKind::IoError,
                    "Standalone connect failed",
                    format!("{e:?}"),
                ))
            })?;
            let cert_material = client.cert_material().clone();
            Ok((ClientWrapper::Standalone(client), cert_material))
        }
    }

    async fn record_background_connect_error(&self, error: &str) {
        if let ClientWrapper::Lazy(lazy) = &mut *self.internal_client.write().await
            && lazy.config.connect_in_background
        {
            lazy.last_error = Some(error.into());
        }
    }

    /// `None` once connected, pool-discarded or killed.
    fn background_placeholder<'a>(&self, wrapper: &'a ClientWrapper) -> Option<&'a LazyClient> {
        match wrapper {
            ClientWrapper::Lazy(lazy)
                if lazy.config.connect_in_background
                    && !self.pool_discarded.load(Ordering::Acquire)
                    && !self.killed.load(Ordering::Acquire) =>
            {
                Some(lazy)
            }
            _ => None,
        }
    }

    /// Connects without the wrapper lock, so commands keep failing at once.
    async fn connect_in_background_once(&self) -> RedisResult<()> {
        let (config, push_sender) = {
            let guard = self.internal_client.read().await;
            let Some(lazy) = self.background_placeholder(&guard) else {
                return Ok(());
            };
            (lazy.config.clone(), lazy.push_sender.clone())
        };
        let password = background_password(&config);
        let (mut wrapper, cert_material) = self.connect_lazy_config(config, push_sender).await?;
        // Read-only and static discovery build a client even when every node failed.
        if let ClientWrapper::Standalone(client) = &wrapper {
            client.ensure_connected_node()?;
        }
        {
            let mut guard = self.internal_client.write().await;
            let Some(lazy) = self.background_placeholder(&guard) else {
                return Ok(());
            };
            // A password stored while this attempt ran is the one to reconnect with.
            // Applied before publishing, so a later update cannot be overwritten.
            let current = background_password(&lazy.config);
            if current != password {
                self.update_wrapper_password(&mut wrapper, current).await?;
            }
            let _ = self.cert_material.set(cert_material);
            *guard = wrapper;
        }
        // Nothing waits on the subscriptions here, and a wait would hold the client.
        self.pubsub_synchronizer.trigger_reconciliation();
        Ok(())
    }

    /// Internal command execution logic. Borrows the command for the request's
    /// lifetime (no per-command `Cmd` clone or `Arc`, except the cluster copy in
    /// `shared_cmd` when the event loop routes it); the returned future is still
    /// `Send`.
    ///
    /// `self_clone` is needed only by the connection-state post-hooks (CLIENT
    /// SETNAME, SELECT, AUTH, HELLO, RESET; see [`needs_post_hook`]); the caller
    /// passes `None` for every other command, so they skip the `Client` clone.
    /// `cmd_name` is `Routable::command()` of `cmd` (`None` iff `cmd` has no
    /// arguments), computed once by the caller. `search_coordinator` is the
    /// client's flag, passed by value because `self_clone` is `None` for most
    /// commands. `shared_cmd` receives the copy of a cluster `cmd` that redis-rs
    /// routes, if it makes one, so the caller can read that copy's watchdog fields.
    /// `fan_out_deadline` is set only for a partial-results fan-out.
    #[allow(clippy::too_many_arguments)]
    async fn execute_command_owned(
        self_clone: Option<Client>,
        cmd: &Cmd,
        cmd_name: Option<&[u8]>,
        routing: Option<RoutingInfo>,
        search_coordinator: bool,
        shared_cmd: &OnceLock<Arc<Cmd>>,
        fan_out_deadline: Option<Instant>,
        client: ClientWrapper,
        compression_manager: Option<Arc<CompressionManager>>,
    ) -> RedisResult<Value> {
        let raw_value = match client {
            ClientWrapper::Standalone(mut client) => {
                client.send_command_with_name(cmd, cmd_name).await
            }
            ClientWrapper::Cluster { mut client, .. } => {
                let final_routing = if let Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::Random,
                )) = routing
                {
                    let cmd_name = cmd.command().unwrap_or_default();
                    let cmd_name = String::from_utf8_lossy(&cmd_name);
                    if redis::cluster_routing::is_readonly_cmd(cmd_name.as_bytes()) {
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)
                    } else {
                        log_warn(
                            "send_command",
                            format!(
                                "User provided 'Random' routing which is not suitable for the writeable command '{cmd_name}'. Changing it to 'RandomPrimary'"
                            ),
                        );
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::RandomPrimary)
                    }
                } else {
                    routing
                        .or_else(|| {
                            RoutingInfo::for_routable_with_search_coordinator(
                                cmd,
                                search_coordinator,
                            )
                        })
                        .unwrap_or(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
                };
                match fan_out_deadline {
                    // The fast path sends `cmd` itself; only the event loop gets a copy.
                    None => {
                        client
                            .route_command_with_event_loop_copy(cmd, final_routing, shared_cmd)
                            .await
                    }
                    // redis-rs takes a fan-out's command as a shared `Arc`, whose
                    // watchdog fields its per-node requests update.
                    Some(deadline) => {
                        client
                            .route_command_with_fan_out_deadline(
                                shared_cmd.get_or_init(|| Arc::new(cmd.clone())).clone(),
                                final_routing,
                                Some(deadline),
                            )
                            .await
                    }
                }
            }
            ClientWrapper::Lazy(_) => unreachable!("Lazy client should have been initialized"),
        }?;

        // Post-process: decompress and convert to expected type.
        // Done after the mutable borrow on cmd is released.
        let processed_value = match &compression_manager {
            Some(compression_manager) => match extract_request_type_from_cmd(cmd) {
                Some(request_type) => crate::compression::process_response_for_decompression(
                    raw_value,
                    request_type,
                    Some(compression_manager.as_ref()),
                )?,
                None => raw_value,
            },
            None => raw_value,
        };

        let expected_type = cmd_name.and_then(|name| expected_type_for_cmd_name(cmd, name));
        let value = convert_to_expected_type(processed_value, expected_type)?;

        // A partial result is `Ok` even when nodes failed, where the plain call
        // fails, so it must not update the client's state below.
        if cmd.allow_partial_results()
            && matches!(&value, Value::Map(entries)
                if entries.iter().any(|(_, v)| matches!(v, Value::ServerError(_))))
        {
            return Ok(value);
        }

        // Post-hooks: only the connection-state commands carry a `Client` clone
        // (see `needs_post_hook`); the checks themselves are unchanged.
        if let Some(mut self_clone) = self_clone {
            if self_clone.is_client_set_name_command(cmd) {
                self_clone.handle_client_set_name_command(cmd).await?;
            }
            if self_clone.is_select_command(cmd) {
                self_clone.handle_select_command(cmd).await?;
            }
            if self_clone.is_auth_command(cmd) {
                self_clone.handle_auth_command(cmd).await?;
            }
            if self_clone.is_hello_command(cmd) {
                self_clone.handle_hello_command(cmd).await?;
            }
            if self_clone.is_reset_command(cmd) {
                self_clone.handle_reset_command().await?;
            }
        }
        Ok(value)
    }

    /// Gated dispatch entry: reconcile pool-borrowed IAM auth, then dispatch through
    /// `send_command_ungated`.
    ///
    /// Not boxed: every caller only `.await`s the returned future, so it is
    /// awaited inline by its caller instead of costing one heap allocation per
    /// command (made before the request's await and freed after it, usually on
    /// another worker thread). A caller that needs a nameable type can box it.
    // Not `async fn`: the explicit `+ Send` keeps the guarantee the boxed
    // `RedisFuture` gave callers (FFI, Java, Node, Python, Rust) in the signature,
    // so a non-`Send` change fails here rather than in a binding.
    #[allow(clippy::manual_async_fn)]
    pub fn send_command<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        routing: Option<RoutingInfo>,
    ) -> impl Future<Output = RedisResult<Value>> + Send + 'a {
        async move {
            self.admit(cmd).await?;
            // A typed graph call: core completes the server command and decodes
            // the reply. One flag check; raw `GRAPH.*` commands aren't marked.
            if cmd.is_typed_graph_call() {
                return self
                    .send_typed_graph_call(cmd, routing)
                    .await
                    .map(crate::graph::GraphReply::into_value);
            }
            // The uppercased command name, computed once (on the stack) and reused
            // by every name-based check below instead of one `Routable::command()`
            // allocation per check.
            let cmd_name = CmdName::of(cmd);
            self.send_command_ungated(cmd, cmd_name, routing).await
        }
    }

    /// The checks every command passes before it is sent, shared by
    /// [`Self::send_command`] and [`Self::send_graph_command`].
    async fn admit(&mut self, cmd: &Cmd) -> RedisResult<()> {
        // Checked first so a discarded pooled client keeps returning `ClientClosed`.
        self.reject_if_pool_discarded()?;
        reject_empty_command(cmd)?;
        // `BLOB.*` transfers lend a buffer, so only the rdma methods send them.
        crate::rdma::refuse_direct_command(cmd)?;
        // Refresh IAM auth before the command (see `reconcile_iam_before_dispatch`).
        self.reconcile_iam_before_dispatch().await
    }

    /// Sends a typed graph query and returns core's decoded reply. Glide-core's
    /// Rust callers use it (the Rust client, which converts the reply to its
    /// own types); the other bindings send `RequestType::GraphQuery` or
    /// `GraphRoQuery` through [`Self::send_command`], which returns the tagged
    /// form of this reply. `routing`, when given, names the one node to send
    /// it to; otherwise the routing table picks it.
    ///
    /// # Errors
    ///
    /// Besides the errors any command can return (below), a typed call fails
    /// in one of four ways, which differ in whether the query reached the
    /// server, and so in whether sending it again is safe:
    ///
    /// - **Not sent**, `ClientError` "Unsupported typed graph command": a raw
    ///   `MULTI` is open on the client. Send it again once the transaction is
    ///   closed. (A NUL byte in the graph name or the query is refused by
    ///   [`crate::graph::GraphQuery::new`], and `routing` can name only one
    ///   node.)
    /// - **Sent and queued**, `ClientError` "Typed graph command queued in a
    ///   transaction": the client's tracking missed a transaction open on the
    ///   connection (a raw `DISCARD` the server rejected, a `MULTI` only some
    ///   nodes accepted), so the server queued the query and `EXEC` will run it
    ///   and return its raw reply. Sending it again queues a second copy.
    /// - **Ran but undecodable**, `TypeError`: for example a value type this
    ///   version doesn't support yet. A write is not undone, and sending it
    ///   again repeats it.
    /// - **The server's own error**, unchanged: a Cypher error, or
    ///   `GRAPH.RO_QUERY` given a write.
    ///
    /// It can also fail as any command does ([`Self::send_command`]): a
    /// connection error, a timeout (the query may have run), a read-only
    /// client. The two `ClientError`s differ only in their message until the
    /// bindings get their own error codes (#8280).
    pub async fn send_graph_command(
        &mut self,
        query: &crate::graph::GraphQuery,
        routing: Option<SingleNodeRoutingInfo>,
    ) -> RedisResult<crate::graph::GraphReply> {
        let mut cmd = query.to_cmd();
        self.admit(&cmd).await?;
        self.refuse_graph_query_in_multi()?;
        self.send_graph_query(&mut cmd, routing.map(RoutingInfo::SingleNode))
            .await
    }

    /// The graph hook for a marked command from the bindings, already
    /// admitted: checks and completes it, then sends it.
    async fn send_typed_graph_call(
        &mut self,
        cmd: &mut Cmd,
        routing: Option<RoutingInfo>,
    ) -> RedisResult<crate::graph::GraphReply> {
        // First, so a refused command is left as it was given.
        self.refuse_graph_query_in_multi()?;
        crate::graph::prepare(cmd, routing.as_ref())?;
        self.send_graph_query(cmd, routing).await
    }

    /// Refuses a typed graph call while a raw `MULTI` is open: the server
    /// would only queue the query, and `EXEC` would return its reply
    /// undecoded.
    fn refuse_graph_query_in_multi(&self) -> RedisResult<()> {
        if self.multi_active.load(Ordering::Acquire) {
            return Err(crate::graph::GraphError::Unsupported(
                crate::graph::UnsupportedPlace::OpenMulti,
            )
            .into());
        }
        Ok(())
    }

    /// Sends a complete, admitted graph query through the normal path (routing
    /// table, request timeout) and decodes the reply. An error reply returns
    /// before decoding.
    async fn send_graph_query(
        &mut self,
        cmd: &mut Cmd,
        routing: Option<RoutingInfo>,
    ) -> RedisResult<crate::graph::GraphReply> {
        let cmd_name = CmdName::of(cmd);
        let reply = self.send_command_ungated(cmd, cmd_name, routing).await?;
        // The callers' open-MULTI refusal reads client-side tracking, which can
        // miss an open transaction; the server's `QUEUED` is the proof.
        crate::graph::refuse_queued(&reply)?;
        Ok(crate::graph::decode_reply(reply)?)
    }

    /// Record what an admitted command may change on the connection, for the
    /// re-AUTH defer and the release reset.
    ///
    /// `cmd_name` is the command's `Routable::command()` bytes.
    fn track_command(&self, cmd: &Cmd, cmd_name: &[u8], routing: Option<&RoutingInfo>) {
        // Read-only standalone rejects MULTI/WATCH/EXEC/DISCARD locally, in
        // pipelines too, so they never reach the server.
        if self.is_cluster || !self.read_only {
            self.track_transaction_state(cmd_name);
        }
        // Only the pool reset reads the routes, so other clients don't collect them.
        if self.is_cluster && self.is_pool_managed.load(Ordering::Acquire) && Self::is_watch(cmd) {
            self.record_watch_routes(cmd, routing);
        }
        self.track_unresettable(cmd);
        // Flag a possible db change before dispatch (see `db_maybe_dirty`).
        if self.is_select_command(cmd) {
            self.shared.db_maybe_dirty.store(true, Ordering::Release);
        }
    }

    /// Dispatch for the pool release reset: takes an in-flight slot but skips the
    /// circuit breaker, which would refuse the reset locally and discard a client
    /// whose connection is fine, and the tracking and IAM reconcile that serve
    /// borrower commands.
    async fn send_reset_command(
        &mut self,
        cmd: &mut Cmd,
        routing: Option<RoutingInfo>,
    ) -> RedisResult<Value> {
        let permit = Admission::check_ignoring_breaker(self)
            .await?
            .reserve(self)?;
        let cmd_name = CmdName::of(cmd);
        self.dispatch(permit, cmd, cmd_name, routing).await
    }

    /// Ungated dispatch: everything `send_command` does after the borrow gate. The
    /// pool-borrow reconcile AUTH targets this directly, so it bypasses the gate
    /// structurally rather than via a re-entrancy flag. Kept private and off
    /// `RedisFuture`/`Box::pin` so it neither exports a gate-skipping entry point nor
    /// adds a second heap allocation on the hot path.
    ///
    /// `cmd_name` must be `CmdName::of(cmd)`.
    async fn send_command_ungated<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        cmd_name: Option<CmdName>,
        routing: Option<RoutingInfo>,
    ) -> RedisResult<Value> {
        // Track only once admitted: a command refused here never reached the
        // server, so it must not mark the client for reset or discard.
        let admission = Admission::check(self).await?;

        // Answered locally, so it never takes an in-flight slot; an intercepted
        // SUBSCRIBE still subscribes, so track it here.
        // `may_intercept_pubsub_command` is a synchronous pre-filter (default
        // `true`); the production synchronizer answers it from the exact name list
        // `intercept_pubsub_command` matches, so the boxed async call is skipped
        // for every other command without changing which commands are intercepted.
        if self
            .pubsub_synchronizer
            .may_intercept_pubsub_command(name_bytes(&cmd_name))
            && let Some(result) = self.pubsub_synchronizer.intercept_pubsub_command(cmd).await
        {
            self.track_command(cmd, name_bytes(&cmd_name), routing.as_ref());
            return result;
        }

        let permit = admission.reserve(self)?;
        // After the intercept, which answers GLIDE's own pubsub commands, and
        // before the tracking, so a rejected command leaves no state.
        self.reject_write_in_read_only_named(name_bytes(&cmd_name))?;
        // A MULTI is tracked as open before it is sent. If the server rejects it
        // (wrong arguments, an ACL denial), no transaction opened, so the flag goes
        // back to what it was; a MULTI nested in an open one restores `true`. Any
        // other failure leaves it set: the MULTI may have reached the server. So
        // does a MULTI a cluster client sends to several nodes, whose one error can
        // hide a node that accepted it; a standalone client ignores the routing and
        // sends it once.
        let multi_was_active = (name_bytes(&cmd_name) == b"MULTI"
            && !(self.is_cluster && matches!(routing, Some(RoutingInfo::MultiNode(_)))))
        .then(|| self.multi_active.load(Ordering::Acquire));
        // The request-timeout lookup in `dispatch` refuses only blocking and WAIT
        // commands, none of which are tracked.
        self.track_command(cmd, name_bytes(&cmd_name), routing.as_ref());
        let result = self.dispatch(permit, cmd, cmd_name, routing).await;
        if let (Some(was_active), Err(err)) = (multi_was_active, &result)
            && err.is_server_reply()
        {
            self.multi_active.store(was_active, Ordering::Release);
        }
        result
    }

    /// Send `cmd` with the client and in-flight slot in `permit`.
    ///
    /// Adds no checks of its own: the circuit breaker and the in-flight limit were
    /// checked when `permit` was taken. The request-timeout lookup can still refuse
    /// the command, but never an RDMA transfer's. An error from here does not prove
    /// the command reached the server: the connection layer can fail before sending.
    ///
    /// `cmd_name` must be `CmdName::of(cmd)`.
    async fn dispatch<'a>(
        &'a mut self,
        permit: DispatchPermit,
        cmd: &'a mut Cmd,
        cmd_name: Option<CmdName>,
        mut routing: Option<RoutingInfo>,
    ) -> RedisResult<Value> {
        let (client, slot) = permit.into_parts();
        let name = name_bytes(&cmd_name);
        let request_timeout = get_request_timeout_named(cmd, name, self.request_timeout)?;

        // Log at debug level when inflight usage crosses a 10% threshold.
        // Only one log per threshold crossing — zero noise when stable.
        {
            static LAST_BUCKET: AtomicIsize = AtomicIsize::new(0);
            let remaining = self.inflight_requests_allowed.load(Ordering::Relaxed);
            let used = self.inflight_requests_limit - remaining;
            let bucket = used / self.inflight_log_interval;
            let prev = LAST_BUCKET.load(Ordering::Relaxed);
            if bucket != prev {
                LAST_BUCKET.store(bucket, Ordering::Relaxed);
                log_debug(
                    "inflight",
                    format!(
                        "Inflight: {used}/{} slots used",
                        self.inflight_requests_limit
                    ),
                );
            }
        }

        // Standalone: the slot is owned by this future and released when it ends.
        // Nothing in the standalone connection holds the `Cmd` past the reply (the
        // multiplexer is sent packed bytes), so no shared guard is allocated; that
        // `Arc` was one allocation per command, made here and freed after the
        // await, usually on another worker thread. Cluster attaches the shared
        // tracker to the `Cmd` as before, because there sub-command clones outlive
        // this future in the cluster event loop.
        // A permit whose slot was already moved onto `cmd` (`attach_slot_to`, the
        // RDMA transfer path) arrives with `slot == None` and keeps it there.
        let _standalone_slot = match slot {
            Some(slot) if matches!(client, ClientWrapper::Standalone(_)) => {
                // Drop any tracker a reused `Cmd` still carries from an earlier
                // send (upstream replaced it on every send), so it holds no
                // stale slot.
                cmd.clear_inflight_tracker();
                Some(slot)
            }
            Some(slot) => {
                cmd.set_inflight_tracker(redis::cluster_async::InflightRequestTracker::from_slot(
                    slot,
                ));
                None
            }
            None => None,
        };
        cmd.set_response_timeout(request_timeout);

        // Clone compression_manager reference only if compression is enabled
        let compression_manager = if self.is_compression_enabled() {
            self.compression_manager.clone()
        } else {
            None
        };
        // Only the connection-state post-hooks need a `Client` clone (they update
        // client-side state after the reply); every other command skips it.
        let self_clone = needs_post_hook(name).then(|| self.clone());

        // Blocking commands have artificially long latencies; exclude from tracker.
        let is_blocking_cmd = is_blocking_cmd_named(cmd, name);
        // Propagate the blocking flag into the Cmd that travels to the multiplexed
        // connection, letting that connection suppress false-positive
        // response-wait warnings (#6283).
        cmd.set_is_blocking(is_blocking_cmd);
        // No per-command `Cmd` clone (its `data` and `args` Vecs were two
        // allocations, plus a tracker refcount bump): the request borrows the
        // caller's `Cmd` for its whole lifetime (a cluster command makes one shared
        // copy only when the event loop routes it). The clone used to reset the watchdog
        // diagnostics fields; reset them here instead, so a reused `Cmd` starts
        // each send as Queued with zero retries.
        cmd.watchdog_phase
            .store(redis::PHASE_QUEUED, Ordering::Release);
        cmd.watchdog_retry_count.store(0, Ordering::Relaxed);
        let owned_cmd: &Cmd = cmd;

        // Partial results apply only to a cluster fan-out that redis-rs collects
        // per node; every other request keeps its timeout and accounting as is.
        let fans_out = |routing: &RoutingInfo| match routing {
            RoutingInfo::MultiNode((nodes, policy)) => nodes.allows_partial_results(*policy),
            RoutingInfo::SingleNode(_) => false,
        };
        let mut partial_results = false;
        if cmd.allow_partial_results() && matches!(client, ClientWrapper::Cluster { .. }) {
            // A fan-out resolved here is passed on, so it is not resolved twice.
            routing = routing.or_else(|| RoutingInfo::for_routable(cmd).filter(fans_out));
            partial_results = routing.as_ref().is_some_and(fans_out);
        }

        // The watchdog's diagnosis of a timeout, for the circuit breaker's error counts.
        let mut timeout_kind: Option<&'static str> = None;

        let result = match request_timeout {
            Some(duration) => {
                // Compute inflight count (cheap atomic load)
                let inflight = Some(
                    (self.inflight_requests_limit
                        - self.inflight_requests_allowed.load(Ordering::Relaxed))
                        as usize,
                );

                // Single Instant::now() shared between watchdog, latency tracking
                // and the partial-results deadline
                let cmd_start = Instant::now();

                let mut watchdog_duration = duration;
                let mut fan_out_deadline = None;
                if partial_results {
                    let margin = partial_results_margin(duration);
                    fan_out_deadline = Some(cmd_start + duration - margin);
                    watchdog_duration += margin;
                }
                // Read by the timeout arm in place of `owned_cmd` once it holds a copy.
                let shared_cmd = OnceLock::new();

                let timeout_rx = crate::timeout_watchdog::TimeoutWatchdog::global()
                    .register(watchdog_duration, cmd_start);
                // Defer the expensive Debug-format of the route to the (rare)
                // timeout path. Cloning the routing is cheap for the common
                // single-node case (no heap allocation); previously a String was
                // allocated and Debug-formatted on EVERY command just for a
                // diagnostic field that is only read when a timeout fires.
                let routing_for_diag = routing.clone();
                let execute = Self::execute_command_owned(
                    self_clone,
                    owned_cmd,
                    cmd_name.as_ref().map(CmdName::as_bytes),
                    routing,
                    self.shared.search_coordinator,
                    &shared_cmd,
                    fan_out_deadline,
                    client,
                    compression_manager,
                );

                tokio::pin!(execute);
                // The connection's response timeout runs alongside the watchdog with the same duration,
                // and can fire first: count the timeout whichever timer noticed it.
                let result = tokio::select! {
                    result = &mut execute => {
                        // Record latency into per-client tracker
                        if !is_blocking_cmd {
                            let elapsed = cmd_start.elapsed();
                            self.latency_tracker.record(elapsed);
                        }
                        result
                    }
                    recv_result = timeout_rx => {
                        match recv_result {
                            Err(_) => {
                                // Watchdog thread died — fall through to let the
                                // command complete via Tokio's timer as fallback.
                                execute.await
                            }
                            Ok(()) => {
                                // Build diagnostic event on the consumer side (rare timeout path)
                                let actual_elapsed = cmd_start.elapsed();
                                let diag_cmd: &Cmd = shared_cmd.get().map_or(owned_cmd, |shared| &**shared);
                                let (phase, node, retry_count, command) = {
                                    let p = diag_cmd.watchdog_phase.load(Ordering::Acquire);
                                    let n: String = routing_for_diag
                                        .as_ref()
                                        .map(|r| format!("{:?}", r))
                                        .unwrap_or_else(|| "unknown".to_owned());
                                    let r = diag_cmd.watchdog_retry_count.load(Ordering::Relaxed);
                                    let c = diag_cmd.arg_idx(0)
                                        .map(crate::timeout_watchdog::cmd_name_from_bytes)
                                        .unwrap_or("UNKNOWN");
                                    (
                                        if p == redis::PHASE_SENT {
                                            crate::timeout_watchdog::CommandPhase::Sent
                                        } else {
                                            crate::timeout_watchdog::CommandPhase::Queued
                                        },
                                        n,
                                        r,
                                        c,
                                    )
                                };
                                let pending = crate::timeout_watchdog::pending_count();
                                let inflight_now = (self.inflight_requests_limit
                                    - self.inflight_requests_allowed.load(Ordering::Relaxed))
                                    as usize;
                                let p99 = self.latency_tracker.p99();
                                let cause = if phase == crate::timeout_watchdog::CommandPhase::Queued {
                                    crate::timeout_watchdog::TimeoutCause::ClientBackpressure {
                                        queue_depth: pending,
                                        scheduling_delay: actual_elapsed,
                                    }
                                } else if pending > 100 {
                                    crate::timeout_watchdog::TimeoutCause::SystemOverload {
                                        pending_total: pending,
                                    }
                                } else {
                                    crate::timeout_watchdog::TimeoutCause::ServerUnresponsive {
                                        node: node.clone(),
                                    }
                                };
                                let event = crate::timeout_watchdog::TimeoutEvent {
                                    cause,
                                    command,
                                    node,
                                    phase,
                                    configured_timeout: duration,
                                    actual_elapsed,
                                    pending_commands: pending,
                                    recent_p99_latency: p99,
                                    rss_bytes: crate::timeout_watchdog::get_rss(),
                                    suggested_timeout: p99.map(|p| (p * 3).max(duration)),
                                    inflight_at_register: inflight,
                                    inflight_at_timeout: Some(inflight_now),
                                    retry_count,
                                };

                                timeout_kind = Some(event.kind());
                                log_warn_rate_limited!(
                                    "timeout_watchdog",
                                    2,
                                    event.to_string()
                                );
                                Err(io::Error::from(io::ErrorKind::TimedOut).into())
                            }
                        }
                    }
                };
                record_if_timed_out(&result);
                result
            }
            None => {
                Self::execute_command_owned(
                    self_clone,
                    owned_cmd,
                    cmd_name.as_ref().map(CmdName::as_bytes),
                    routing,
                    self.shared.search_coordinator,
                    &OnceLock::new(),
                    None,
                    client,
                    compression_manager,
                )
                .await
            }
        };
        self.track_blocking_failure(|| is_blocking_cmd, &result);

        // A partial result holds node failures as values: a node timeout counts
        // once for the timeout metric, and a result in which no node answered
        // goes to the circuit breaker as the error the plain call would return.
        let partial_failure = if partial_results && let Ok(Value::Map(entries)) = &result {
            let (timed_out, failure) = partial_results_failure(entries);
            // As `track_blocking_failure` does for the plain call: the node may
            // still hold the blocking command, so the borrow can't be reset.
            if is_blocking_cmd
                && entries.iter().any(|(_, value)| {
                    matches!(value, Value::ServerError(error)
                        if crate::scope::is_poisoning_error(&error.clone().into()))
                })
            {
                self.unresettable.store(true, Ordering::Release);
            }
            if timed_out {
                record_timeout_error();
            }
            failure
        } else {
            None
        };

        // Report result to client-wide circuit breaker
        if let Some(cb) = &self.circuit_breaker {
            let (is_error, error_kind) = match partial_failure.as_ref().map_or(result.as_ref(), Err)
            {
                Ok(_) => (false, None),
                Err(e) => {
                    let counts = if e.is_timeout() {
                        cb.counts_timeouts()
                    } else {
                        counts_as_connection_failure(e)
                    };
                    if counts {
                        let kind_str = if e.is_timeout() {
                            timeout_kind.unwrap_or("TimeoutServerUnresponsive")
                        } else {
                            match e.kind() {
                                ErrorKind::FatalSendError => "FatalSendError",
                                ErrorKind::FatalReceiveError => "FatalReceiveError",
                                _ => "IoError",
                            }
                        };
                        (true, Some(kind_str))
                    } else {
                        (false, None)
                    }
                }
            };
            let current_inflight = (self.inflight_requests_limit
                - self.inflight_requests_allowed.load(Ordering::Relaxed))
                as u32;
            cb.on_result(is_error, error_kind, current_inflight);
        }

        self.closed_if_killed(result)
    }

    /// Execute a command on a provided dedicated connection (for isolated execution).
    ///
    /// Applies the same timeout, decompression, compression, and IAM token refresh
    /// logic as `send_command`, but routes the command to the given
    /// `MultiplexedConnection` instead of the client's internal managed connection.
    ///
    /// Rotation detection here uses `last_auth_generation` (owned by the caller)
    /// instead of the shared `token_changed` flag — see `IAMTokenManager::token_generation`.
    ///
    /// A re-AUTH the server answers QUEUED fails the command without sending it
    /// and leaves the bookmark: a transaction the caller lost track of is open on
    /// the connection. A caller that records commands runs
    /// `reauth_scope_connection` itself first and passes
    /// `defer_reauth = true`, so a refused command is never recorded.
    ///
    /// Note: OTel spans and inflight tracking are not applied here because scoped
    /// connections operate outside the multiplexer's pipeline. OTel support for
    /// scopes is tracked as a follow-up enhancement.
    pub async fn send_command_on_connection(
        &self,
        cmd: &Cmd,
        connection: &mut redis::aio::MultiplexedConnection,
        last_auth_generation: &mut AuthGeneration,
        defer_reauth: bool,
    ) -> RedisResult<Value> {
        // This path skips the graph hook, so a typed graph call can't go here.
        crate::graph::refuse_typed(cmd, crate::graph::UnsupportedPlace::ScopedConnection)?;
        // `defer_reauth` skips the re-AUTH where AUTH can't run: an open
        // transaction (queued, corrupting the EXEC reply) or RESP2 subscribed mode
        // (rejected outright). The bookmark stays unadvanced, so it retries after
        // EXEC/DISCARD, or on the next borrow for subscribed mode (subscriptions
        // clear only on release).
        if !defer_reauth
            && self
                .reauth_scope_connection(connection, last_auth_generation)
                .await?
                == ScopeReauth::Queued
        {
            return Err(queued_scope_reauth_error());
        }

        // Compression on write: compress command args if compression is enabled
        let mut cmd_to_send = if let Some(ref compression_manager) = self.compression_manager {
            if compression_manager.is_enabled() {
                // Clone the command and apply compression to its args
                // Note: for scope commands, args are already serialized — this handles
                // cases where values passed to SET/LPUSH/etc. should be compressed.
                // The scope wire format passes raw args, so compression applies here.
                cmd.clone() // TODO: apply arg compression when scope command args support it
            } else {
                cmd.clone()
            }
        } else {
            cmd.clone()
        };

        // Blocking commands must honor their own timeout, not the flat request timeout.
        let request_timeout = get_request_timeout(cmd, self.request_timeout)?;
        // Scoped connections use Duration::MAX as their base response timeout, so
        // without this, the pipeline driver's slow-response warning (gated on
        // `!is_blocking_cmd`) fires for any legitimately-blocking command that
        // waits past its threshold — mirrors the multiplexed path (see
        // `set_is_blocking` above in `send_command`).
        cmd_to_send.set_is_blocking(is_blocking_command(cmd));

        // Send with timeout
        let raw_value = match request_timeout {
            Some(duration) => {
                // The command's own response timeout can fail it before this timer does.
                let result =
                    tokio::time::timeout(duration, connection.send_packed_command(&cmd_to_send))
                        .await
                        .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()));
                record_if_timed_out(&result);
                result?
            }
            None => connection.send_packed_command(&cmd_to_send).await?,
        };

        let processed_value = match &self.compression_manager {
            Some(compression_manager) => match extract_request_type_from_cmd(cmd) {
                Some(request_type) => crate::compression::process_response_for_decompression(
                    raw_value,
                    request_type,
                    Some(compression_manager.as_ref()),
                )?,
                None => raw_value,
            },
            None => raw_value,
        };

        // Type conversion
        let expected_type = expected_type_for_cmd(cmd);
        convert_to_expected_type(processed_value, expected_type)
    }

    /// Re-authenticate a scope connection when the credential rotated (generation
    /// advanced since this connection last applied one), and advance
    /// `last_auth_generation` once the AUTH ran.
    ///
    /// The caller runs this only where AUTH can run: not inside a transaction it
    /// knows is open, nor in RESP2 subscribed mode.
    pub(crate) async fn reauth_scope_connection(
        &self,
        connection: &mut redis::aio::MultiplexedConnection,
        last_auth_generation: &mut AuthGeneration,
    ) -> RedisResult<ScopeReauth> {
        if let Some(iam_manager) = &self.iam_token_manager {
            let current_generation = AuthGeneration::from_source(iam_manager.token_generation());
            if current_generation != *last_auth_generation {
                let current_token = iam_manager.get_token().await;
                if current_token.is_empty() {
                    return Err(RedisError::from((
                        ErrorKind::ClientError,
                        "IAM token not available",
                    )));
                }
                let auth_cmd = redis::cmd("AUTH")
                    .arg(iam_manager.username())
                    .arg(current_token.as_str())
                    .to_owned();
                if self.reauth_connection(connection, &auth_cmd, "IAM").await?
                    == ScopeReauth::Queued
                {
                    return Ok(ScopeReauth::Queued);
                }
                *last_auth_generation = current_generation;
            }
        } else {
            let handle = self.credentials();
            let current_generation = handle.generation();
            if current_generation != *last_auth_generation {
                // A removed password (`update_connection_password(None)`) has
                // nothing to AUTH with; the bookmark still advances so the
                // compare is not repeated on every command.
                if let Some(auth_cmd) = handle.current().auth_command()
                    && self
                        .reauth_connection(connection, &auth_cmd, "password")
                        .await?
                        == ScopeReauth::Queued
                {
                    return Ok(ScopeReauth::Queued);
                }
                *last_auth_generation = current_generation;
            }
        }
        Ok(ScopeReauth::Current)
    }

    /// Send a rotation re-AUTH on a scope connection. An error reply or a timeout
    /// comes back as `AuthenticationFailed` so the caller discards the connection;
    /// the server never produces this kind itself, so it can't be confused with a
    /// command's own auth error.
    ///
    /// An AUTH answered QUEUED, in a transaction the scope doesn't know is open,
    /// hasn't run: it comes back as [`ScopeReauth::Queued`], so the caller's
    /// bookmark stays and the connection, which is still sound, is kept.
    async fn reauth_connection(
        &self,
        connection: &mut redis::aio::MultiplexedConnection,
        auth_cmd: &Cmd,
        what: &str,
    ) -> RedisResult<ScopeReauth> {
        match tokio::time::timeout(
            self.request_timeout,
            connection.send_packed_command(auth_cmd),
        )
        .await
        {
            Ok(Ok(Value::SimpleString(status))) if status == "QUEUED" => Ok(ScopeReauth::Queued),
            Ok(Ok(_)) => Ok(ScopeReauth::Current),
            Ok(Err(e)) => Err(RedisError::from((
                ErrorKind::AuthenticationFailed,
                "re-authentication failed",
                format!("{what}: {e}"),
            ))),
            Err(_) => Err(RedisError::from((
                ErrorKind::AuthenticationFailed,
                "re-authentication timed out",
                what.to_string(),
            ))),
        }
    }

    /// Get the primary node address for a given hash slot (cluster mode).
    /// Returns the `host:port` string for the primary that owns the slot.
    ///
    /// Used by isolated execution to open scoped connections
    /// directly to the correct node, avoiding MOVED redirects.
    ///
    /// Waits for the client wrapper lock, so it never returns
    /// [`SlotAddressError::TopologyLocked`].
    pub async fn address_for_slot(&self, slot: u16) -> Result<String, SlotAddressError> {
        let client = self.internal_client.read().await;
        Self::address_for_slot_in(&client, slot)
    }

    /// Variant of [`Client::address_for_slot`] for a caller that must not wait:
    /// the scope acquire path runs it with the scope pool's lock held, where a
    /// wait would hold up every other scope acquire and release.
    ///
    /// Neither the client wrapper lock (held across a reconnect) nor the cluster
    /// slot map's lock (held across a topology refresh) is waited for; a held
    /// lock is [`SlotAddressError::TopologyLocked`], and the caller retries.
    pub fn try_address_for_slot(&self, slot: u16) -> Result<String, SlotAddressError> {
        let client = self
            .internal_client
            .try_read()
            .map_err(|_| SlotAddressError::TopologyLocked)?;
        match &*client {
            ClientWrapper::Cluster { client, .. } => client
                .try_address_for_slot(slot)
                .map_err(|redis::cluster_async::SlotMapLocked| SlotAddressError::TopologyLocked)?
                .ok_or(SlotAddressError::Unmapped),
            other => Self::address_for_slot_in(other, slot),
        }
    }

    fn address_for_slot_in(wrapper: &ClientWrapper, slot: u16) -> Result<String, SlotAddressError> {
        match wrapper {
            ClientWrapper::Cluster { client, .. } => client
                .address_for_slot(slot)
                .ok_or(SlotAddressError::Unmapped),
            // A lazily connected client has fetched no topology yet, so no slot is
            // mapped. Its mode still comes from `shared.is_cluster`, not from here.
            ClientWrapper::Lazy(_) => Err(SlotAddressError::Unmapped),
            ClientWrapper::Standalone(_) => Err(SlotAddressError::NotClusterMode),
        }
    }

    /// Returns true if this client is connected in cluster mode.
    /// Used by scope connections to determine whether slot validation is needed.
    pub fn is_cluster_mode(&self) -> bool {
        self.shared.is_cluster
    }

    /// Returns true when the connection request declared that the search module's
    /// coordinator runs on every shard.
    pub fn search_coordinator(&self) -> bool {
        self.shared.search_coordinator
    }

    /// Errors when this is a read-only standalone client and `cmd` can write.
    /// Runs before `Client`'s pre-dispatch tracking, and on paths that bypass
    /// `StandaloneClient`, such as isolated scopes.
    pub(crate) fn reject_write_in_read_only(&self, cmd: &Cmd) -> RedisResult<()> {
        if self.shared.read_only && !self.shared.is_cluster {
            standalone_client::reject_write_command(&cmd.command().unwrap_or_default())?;
        }
        Ok(())
    }

    /// [`Self::reject_write_in_read_only`] with the command's `Routable::command()`
    /// bytes already computed (`&[]` for a command with no arguments), so the
    /// `send_command` path does not allocate the name again.
    fn reject_write_in_read_only_named(&self, cmd_name: &[u8]) -> RedisResult<()> {
        if self.shared.read_only && !self.shared.is_cluster {
            standalone_client::reject_write_command(cmd_name)?;
        }
        Ok(())
    }

    /// True until a lazy client connects, and also whenever its lock cannot be read right away.
    /// The sync FFI runs a command on a worker while this is true.
    pub fn is_lazy(&self) -> bool {
        self.internal_client
            .try_read()
            .map(|client| matches!(&*client, ClientWrapper::Lazy(_)))
            .unwrap_or(true)
    }

    /// Returns the cached value for `GET key`, or `None` to send the command as usual (which
    /// counts the miss and fills the cache). A hit uses no connection, so it is served whatever
    /// the in-flight limit, the circuit breaker or the connection state.
    /// Declines for a server-assisted cache (an invalidation push can race the read, so it could
    /// return a value another client already overwrote), while compression is on (the cache holds
    /// compressed bytes), while the client is lazy, pooled or discarded, and while a raw MULTI is
    /// open.
    /// Call [`Self::record_cache_hit`] once the value is served.
    pub fn peek_cached_string(&self, key: &[u8]) -> Option<bytes::Bytes> {
        let cache = self.client_side_cache.as_ref()?;
        if self.server_assisted_cache
            || self.is_compression_enabled()
            || self.is_pool_managed.load(Ordering::Acquire)
            || self.pool_discarded.load(Ordering::Acquire)
            || self.multi_active.load(Ordering::Acquire)
            || self.is_lazy()
        {
            return None;
        }
        match cache.get(key, CachedKeyType::String)? {
            Value::BulkString(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Counts a hit for a value returned by [`Self::peek_cached_string`].
    pub fn record_cache_hit(&self) {
        if let Some(cache) = &self.client_side_cache {
            cache.increment_hit();
        }
    }

    /// Returns the cache hit rate (hits / total requests).
    /// Returns an error if caching is not enabled or metrics are disabled.
    pub fn cache_hit_rate(&self) -> RedisResult<Value> {
        let cache = self.client_side_cache.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Client-side caching is not enabled",
            ))
        })?;

        let metrics = cache.metrics()?;

        Ok(Value::Double(metrics.hit_rate()))
    }

    /// Returns the cache miss rate (misses / total requests).
    /// Returns an error if caching is not enabled or metrics are disabled.
    pub fn cache_miss_rate(&self) -> RedisResult<Value> {
        let cache = self.client_side_cache.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Client-side caching is not enabled",
            ))
        })?;

        let metrics = cache.metrics()?;

        Ok(Value::Double(metrics.miss_rate()))
    }

    /// Returns the total number of cache entries.
    /// Returns an error if caching is not enabled.
    pub fn cache_entry_count(&self) -> RedisResult<Value> {
        let cache = self.client_side_cache.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Client-side caching is not enabled",
            ))
        })?;
        Ok(Value::Int(cache.entry_count() as i64))
    }

    /// returns the total number of evictions that occurred in the cache.
    /// Returns an error if caching is not enabled or metrics are disabled.
    pub fn cache_evictions(&self) -> RedisResult<Value> {
        let cache = self.client_side_cache.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Client-side caching is not enabled",
            ))
        })?;

        let metrics = cache.metrics()?;
        Ok(Value::Int(metrics.evictions() as i64))
    }

    /// Returns the total number of cache lookups (hits + misses).
    /// Returns an error if caching is not enabled or metrics are disabled.
    pub fn cache_total_lookups(&self) -> RedisResult<Value> {
        let cache = self.client_side_cache.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Client-side caching is not enabled",
            ))
        })?;

        let metrics = cache.metrics()?;
        Ok(Value::Int(metrics.total_lookups() as i64))
    }

    /// Returns the total number of expired entries that were removed from the cache.
    /// Returns an error if caching is not enabled or metrics are disabled.
    pub fn cache_expirations(&self) -> RedisResult<Value> {
        let cache = self.client_side_cache.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Client-side caching is not enabled",
            ))
        })?;

        let metrics = cache.metrics()?;
        Ok(Value::Int(metrics.expirations() as i64))
    }

    // Cluster scan is not passed to redis-rs as a regular command, so we need to handle it separately.
    // We send the command to a specific function in the redis-rs cluster client, which internally handles the
    // the complication of a command scan, and generate the command base on the logic in the redis-rs library.
    //
    // The function returns a tuple with the cursor and the keys found in the scan.
    // The cursor is not a regular cursor, but an ARC to a struct that contains the cursor and the data needed
    // to continue the scan called ScanState.
    // In order to avoid passing Rust GC to clean the ScanState when the cursor (ref) is passed to the wrapper,
    // which means that Rust layer is not aware of the cursor anymore, we need to keep the ScanState alive.
    // We do that by storing the ScanState in a global container, and return a cursor-id of the cursor to the wrapper.
    //
    // The wrapper create an object contain the cursor-id with a drop function that will remove the cursor from the container.
    // When the ref is removed from the hash-map, there's no more references to the ScanState, and the GC will clean it.
    pub async fn cluster_scan<'a>(
        &'a mut self,
        scan_state_cursor: &'a ScanStateRC,
        cluster_scan_args: ClusterScanArgs,
    ) -> RedisResult<Value> {
        // Clone arguments before the async block (ScanStateRC is Arc, clone is cheap)
        let scan_state_cursor_clone = scan_state_cursor.clone();
        let cluster_scan_args_clone = cluster_scan_args.clone(); // Assuming ClusterScanArgs is Clone

        self.reconcile_iam_before_dispatch().await?;
        let client = self.get_or_initialize_client().await?;

        // The SCANs have no response timeout and try_scan retries without limit, so
        // this is the only bound on the call.
        let result = run_with_timeout(Some(self.request_timeout), async move {
            match client {
                ClientWrapper::Standalone(_) => {
                    unreachable!("Cluster scan is not supported in standalone mode")
                }
                ClientWrapper::Cluster { mut client, .. } => {
                    let (cursor, keys) = client
                        .cluster_scan(scan_state_cursor_clone, cluster_scan_args_clone)
                        .await?;
                    let cluster_cursor_id = if cursor.is_finished() {
                        Value::BulkString(FINISHED_SCAN_CURSOR.into())
                    } else {
                        Value::BulkString(insert_cluster_scan_cursor(cursor).into())
                    };
                    Ok(Value::Array(vec![cluster_cursor_id, Value::Array(keys)]))
                }
                ClientWrapper::Lazy(_) => unreachable!("Lazy client should have been initialized"),
            }
        })
        .await;
        self.closed_if_killed(result)
    }

    fn unpack_transaction_values(
        mut values: Vec<Value>,
        offset: usize,
    ) -> RedisResult<Option<Vec<Value>>> {
        assert_eq!(values.len(), 1);
        let value = values.pop();
        match value {
            Some(Value::Array(values)) => Ok(Some(values)),
            Some(Value::Nil) => Ok(None),
            Some(value) => {
                if offset == 2 {
                    Ok(Some(vec![value]))
                } else {
                    Err((
                        ErrorKind::ResponseError,
                        "Received non-array response for transaction",
                        format!("(response was {:?})", get_value_type(&value)),
                    )
                        .into())
                }
            }
            None => Err((
                ErrorKind::ResponseError,
                "Received empty response for transaction",
            )
                .into()),
        }
    }

    fn convert_pipeline_values_to_expected_types(
        pipeline: &redis::Pipeline,
        values: Vec<Value>,
        command_count: usize,
        raise_on_error: bool,
    ) -> RedisResult<Value> {
        let values = values
            .into_iter()
            .map(|value| {
                if raise_on_error {
                    value.extract_error()
                } else {
                    Ok(value)
                }
            })
            .zip(
                pipeline
                    .cmd_iter()
                    .map(|cmd| expected_type_for_cmd(cmd.as_ref())),
            )
            .map(|(value, expected_type)| convert_to_expected_type(value?, expected_type))
            .try_fold(
                Vec::with_capacity(command_count),
                |mut acc, result| -> RedisResult<_> {
                    acc.push(result?);
                    Ok(acc)
                },
            )?;
        Ok(Value::Array(values))
    }

    /// Send a pipeline to the server.
    /// Transaction is a batch of commands that are sent in a single request.
    /// Unlike a pipelines, transactions are atomic, and in cluster mode, the key-based commands must route to the same slot.
    pub fn send_transaction<'a>(
        &'a mut self,
        pipeline: &'a redis::Pipeline,
        routing: Option<RoutingInfo>,
        transaction_timeout: Option<u32>,
        raise_on_error: bool,
    ) -> redis::RedisFuture<'a, Value> {
        Box::pin(async move {
            self.reject_if_pool_discarded()?;
            // An atomic batch runs on one node, so its commands can't have their own routes
            if pipeline.has_command_routes() {
                return Err(RedisError::from((
                    ErrorKind::ClientError,
                    "per-command routes are not supported in atomic batches",
                )));
            }
            crate::rdma::refuse_direct_in_batch(pipeline)?;
            // Before the tracking below, so a rejected batch leaves no state.
            for cmd in pipeline.cmd_iter() {
                reject_empty_command(cmd)?;
                crate::graph::refuse_typed(cmd, crate::graph::UnsupportedPlace::Batch)?;
                self.reject_write_in_read_only(cmd)?;
                if self.is_reset_command(cmd) {
                    return Err(RedisError::from((
                        ErrorKind::ClientError,
                        "RESET is not permitted in a transaction",
                    )));
                }
            }
            self.reconcile_iam_before_dispatch().await?;
            // Capture the batch's SELECTs now, flag a possible db change (see
            // `db_maybe_dirty`), and after dispatch apply the state changes the server
            // took. No MULTI tracking here: redis-rs brackets MULTI/EXEC at pack time
            // and it always closes.
            for cmd in pipeline.cmd_iter() {
                self.track_unresettable(cmd);
            }
            let db_changes = self.batch_db_changes(pipeline);
            if !db_changes.is_empty() {
                self.shared.db_maybe_dirty.store(true, Ordering::Release);
            }
            let client = self.get_or_initialize_client().await?;
            let command_count = pipeline.cmd_iter().count();
            // The offset is set to command_count + 1 to account for:
            // 1. The first command, which is the "MULTI" command, that returns "OK"
            // 2. The "QUEUED" responses for each of the commands in the pipeline (before EXEC)
            // After these initial responses (OK and QUEUED), we expect a single response,
            // which is an array containing the results of all the commands in the pipeline.
            let offset = command_count + 1;

            let raw_values = run_with_timeout(
                Some(to_duration(transaction_timeout, self.request_timeout)),
                async move {
                    match client {
                        ClientWrapper::Standalone(mut client) => {
                            client.send_pipeline_to_primary(pipeline, offset, 1).await
                        }
                        ClientWrapper::Cluster { mut client, .. } => {
                            match routing {
                                Some(RoutingInfo::SingleNode(route)) => {
                                    client
                                        .route_pipeline(pipeline, offset, 1, Some(route), None)
                                        .await
                                }
                                // TODO #7673: Return a client error for `RoutingInfo::MultiNode`;
                                // keep this path for `None`.
                                _ => client.req_packed_commands(pipeline, offset, 1, None).await,
                            }
                        }
                        ClientWrapper::Lazy(_) => {
                            unreachable!("Lazy client should have been initialized")
                        }
                    }
                },
            )
            .await;
            let unpacked =
                raw_values.and_then(|values| Client::unpack_transaction_values(values, offset));
            if let Ok(Some(values)) = &unpacked {
                self.apply_batch_connection_state_changes(pipeline, values, &db_changes)
                    .await;
            }
            let result = match unpacked {
                Ok(Some(values)) => Client::convert_pipeline_values_to_expected_types(
                    pipeline,
                    values,
                    command_count,
                    raise_on_error,
                ),
                Ok(None) => Ok(Value::Nil),
                Err(error) => Err(error),
            };
            self.track_blocking_failure(
                || pipeline.cmd_iter().any(|c| is_blocking_command(c)),
                &result,
            );
            self.closed_if_killed(result)
        })
    }

    /// Send a pipeline to the server.
    /// Pipeline is a batch of commands that are sent in a single request.
    /// Unlike a transaction, the commands are not executed atomically, and in cluster mode, the commands can be sent to different nodes.
    ///
    /// The `raise_on_error` parameter determines whether the pipeline should raise an error if any of the commands in the pipeline fail, or return the error as part of the response.
    /// - `pipeline_retry_strategy`: Configures the retry behavior for pipeline commands.
    ///   - If `retry_server_error` is `true`, failed commands with a retriable `RetryMethod` will be retried,
    ///     potentially causing reordering within the same slot.
    ///     ⚠️ **Caution**: This may lead to commands being executed in a different order than originally sent,
    ///     which could affect operations that rely on strict execution sequence.
    ///   - If `retry_connection_error` is `true`, sub-pipeline requests will be retried on connection errors.
    ///     ⚠️ **Caution**: Retrying after a connection error may result in duplicate executions, since the server might have already received and processed the request before the error occurred.
    ///     TODO: add wiki link.
    pub fn send_pipeline<'a>(
        &'a mut self,
        pipeline: &'a redis::Pipeline,
        routing: Option<RoutingInfo>,
        raise_on_error: bool,
        pipeline_timeout: Option<u32>,
        pipeline_retry_strategy: PipelineRetryStrategy,
    ) -> redis::RedisFuture<'a, Value> {
        Box::pin(async move {
            self.reject_if_pool_discarded()?;
            // A batch-level route sends every command to one node, which per-command routes
            // would contradict
            if routing.is_some() && pipeline.has_command_routes() {
                return Err(RedisError::from((
                    ErrorKind::ClientError,
                    "a batch can't have both a batch-level route and per-command routes",
                )));
            }
            crate::rdma::refuse_direct_in_batch(pipeline)?;
            // Before the tracking below, so a rejected batch leaves no state.
            for cmd in pipeline.cmd_iter() {
                reject_empty_command(cmd)?;
                crate::graph::refuse_typed(cmd, crate::graph::UnsupportedPlace::Batch)?;
                self.reject_write_in_read_only(cmd)?;
            }
            self.reconcile_iam_before_dispatch().await?;
            // A raw MULTI stays open after a non-atomic pipeline returns, so track
            // it pre-dispatch for `prepare_for_borrow`'s defer. The db change is
            // applied post-dispatch instead (see the store below). A raw MULTI sent
            // earlier (as a command or in a batch) and not yet closed must queue this
            // batch, so it also pins this batch to the primary.
            let multi_open = self.multi_active.load(Ordering::Acquire);
            for (index, cmd) in pipeline.cmd_iter().enumerate() {
                self.track_transaction_state(name_bytes(&CmdName::of(cmd)));
                self.track_unresettable(cmd);
                // A batch may split across nodes, so its WATCH target is unknown,
                // unless the batch routing may send it to a replica. Unlike a single
                // command, a `Random`-routed batch is not narrowed to a primary.
                if self.is_cluster
                    && self.is_pool_managed.load(Ordering::Acquire)
                    && Self::is_watch(cmd)
                {
                    if Self::batch_watch_maybe_replica(
                        cmd,
                        pipeline.command_route(index),
                        routing.as_ref(),
                    ) {
                        self.unresettable.store(true, Ordering::Release);
                    } else {
                        self.watch_routes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .mark_any();
                    }
                }
            }
            let db_changes = self.batch_db_changes(pipeline);
            if !db_changes.is_empty() {
                self.shared.db_maybe_dirty.store(true, Ordering::Release);
            }
            let client = self.get_or_initialize_client().await?;

            let command_count = pipeline.cmd_iter().count();
            if pipeline.is_empty() {
                return Err(RedisError::from((
                    ErrorKind::ResponseError,
                    "Received empty pipeline",
                )));
            }

            let raw_values = run_with_timeout(
                Some(to_duration(pipeline_timeout, self.request_timeout)),
                async move {
                    match client {
                        ClientWrapper::Standalone(mut client) if multi_open => {
                            client
                                .send_pipeline_to_primary(pipeline, 0, command_count)
                                .await
                        }
                        ClientWrapper::Standalone(mut client) => {
                            client.send_pipeline(pipeline, 0, command_count).await
                        }

                        ClientWrapper::Cluster { mut client, .. } => match routing {
                            Some(RoutingInfo::SingleNode(route)) => {
                                client
                                    .route_pipeline(
                                        pipeline,
                                        0,
                                        command_count,
                                        Some(route),
                                        Some(pipeline_retry_strategy),
                                    )
                                    .await
                            }
                            // TODO #7673: Return a client error for `RoutingInfo::MultiNode`;
                            // keep this path for `None`.
                            _ => {
                                client
                                    .route_pipeline(
                                        pipeline,
                                        0,
                                        command_count,
                                        None,
                                        Some(pipeline_retry_strategy),
                                    )
                                    .await
                            }
                        },
                        ClientWrapper::Lazy(_) => {
                            unreachable!("Lazy client should have been initialized")
                        }
                    }
                },
            )
            .await;
            if let Ok(values) = &raw_values {
                self.apply_batch_connection_state_changes(pipeline, values, &db_changes)
                    .await;
            }
            let result = raw_values.and_then(|values| {
                Client::convert_pipeline_values_to_expected_types(
                    pipeline,
                    values,
                    command_count,
                    raise_on_error,
                )
            });
            self.track_blocking_failure(
                || pipeline.cmd_iter().any(|c| is_blocking_command(c)),
                &result,
            );
            // A cluster batch carries a command that kill() cut off as an error value, which
            // `raise_on_error` turns into an extension error, so closed_if_killed sees neither.
            if self.killed.load(Ordering::Acquire) {
                let cut_off = match &result {
                    Ok(Value::Array(values)) => {
                        values.iter().any(|v| matches!(v, Value::ServerError(_)))
                    }
                    Ok(_) => false,
                    Err(_) => true,
                };
                if cut_off {
                    return Err(client_closed());
                }
            }
            result
        })
    }

    pub async fn invoke_script<'a>(
        &'a mut self,
        hash: &'a str,
        keys: &Vec<&[u8]>,
        args: &Vec<&[u8]>,
        routing: Option<RoutingInfo>,
    ) -> redis::RedisResult<Value> {
        self.invoke_script_cmd(hash, eval_cmd(hash, keys, args), routing)
            .await
    }

    /// [`Self::invoke_script`] with its `EVALSHA` already built by [`eval_cmd`], for a caller that
    /// has to build it before handing the call to another task. `eval` must be built for this same
    /// `hash`, which reloads the script after a `NOSCRIPT` reply.
    pub async fn invoke_script_cmd(
        &mut self,
        hash: &str,
        mut eval: Cmd,
        routing: Option<RoutingInfo>,
    ) -> redis::RedisResult<Value> {
        let _ = self.get_or_initialize_client().await?;

        let result = self.send_command(&mut eval, routing.clone()).await;
        let Err(err) = result else {
            return result;
        };
        if err.kind() == ErrorKind::NoScriptError {
            let Some(code) = get_script(hash) else {
                return Err(err);
            };
            let mut load = load_cmd(&code);
            self.send_command(&mut load, None).await?;
            self.send_command(&mut eval, routing).await
        } else {
            Err(err)
        }
    }

    /// Reserve an inflight slot, returning a tracker whose Drop releases it.
    /// Returns `None` if no slots available.
    pub fn reserve_inflight_request(&self) -> Option<redis::cluster_async::InflightRequestTracker> {
        self.reserve_inflight_slot()
            .map(redis::cluster_async::InflightRequestTracker::from_slot)
    }

    /// Reserve an inflight slot with a single owner (no shared guard allocation),
    /// released when dropped. Returns `None` if no slots available.
    fn reserve_inflight_slot(&self) -> Option<redis::cluster_async::InflightSlot> {
        redis::cluster_async::InflightSlot::try_new(self.inflight_requests_allowed.clone())
    }

    /// The error for a command refused because every in-flight slot is taken.
    fn inflight_requests_exhausted(&self) -> RedisError {
        let available = self.inflight_requests_allowed.load(Ordering::Relaxed);
        log_warn_rate_limited!(
            "inflight",
            10,
            format!(
                "Inflight request limit exhausted. limit={}, available={}",
                self.inflight_requests_limit, available
            )
        );
        RedisError::from((ErrorKind::ClientError, "Reached maximum inflight requests"))
    }

    /// Returns the current number of available inflight slots.
    /// For testing/observability — the inflight limit minus this value equals
    /// the number of commands currently held by the internal pipeline.
    pub fn available_inflight_count(&self) -> isize {
        self.inflight_requests_allowed.load(Ordering::Relaxed)
    }

    /// Returns true if the client-wide circuit breaker allows requests.
    /// If CB is not configured, always returns true.
    /// Fast path (Closed state) is a single atomic load. Open state may acquire a lock
    /// to check if transition to HalfOpen is needed.
    #[inline]
    pub fn is_circuit_breaker_healthy(&self) -> bool {
        self.circuit_breaker
            .as_ref()
            .is_none_or(|cb| cb.is_healthy())
    }

    /// Update the password used to authenticate with the servers.
    /// If None is passed, the password will be removed.
    /// If `immediate_auth` is true, the password will be used to authenticate with the servers immediately using the `AUTH` command.
    /// The default behavior is to update the password without authenticating immediately.
    /// If the password is empty or None, and `immediate_auth` is true, the password will be updated and an error will be returned.
    ///
    /// Scope connections built after this call use the new password. Existing
    /// scope connections re-authenticate on their next command only once
    /// `immediate_auth` has succeeded; a store-only update leaves them
    /// authenticated as they are, like this client's own connection, because
    /// the server may not hold the new password yet.
    pub async fn update_connection_password(
        &mut self,
        password: Option<String>,
        immediate_auth: bool,
    ) -> RedisResult<Value> {
        let timeout = self.request_timeout;
        // The password update operation is wrapped in a timeout to prevent it from blocking indefinitely.
        // If the operation times out, an error is returned.
        // Since the password update operation is not a command that go through the regular command pipeline,
        // it is not have the regular timeout handling, as such we need to handle it separately.
        match tokio::time::timeout(timeout, async {
            if !immediate_auth && self.store_background_connect_password(&password).await {
                return Ok(Value::Okay);
            }
            let mut client = self.get_or_initialize_client().await?;
            match client {
                ClientWrapper::Standalone(ref mut client) => {
                    client.update_connection_password(password.clone()).await
                }
                ClientWrapper::Cluster { ref mut client, .. } => {
                    client.update_connection_password(password.clone()).await
                }
                ClientWrapper::Lazy(_) => unreachable!("Lazy client should have been initialized"),
            }
        })
        .await
        {
            Ok(result) => {
                // The token borrows this local `Arc`, not `self`, so
                // `send_immediate_auth` can take `&mut self` while it is alive.
                let shared = Arc::clone(&self.shared);
                let stored = (result.is_ok() && self.static_credentials().is_some())
                    .then(|| shared.credentials.store_password(password.clone()));
                if immediate_auth {
                    // Fail before AUTHing if storing the password for reconnect failed:
                    // otherwise a transient store failure is swallowed, the AUTH runs
                    // anyway, and on success the caller advances its generation bookmark
                    // (and clears token_changed) while the reconnect password was never
                    // updated — so the next reconnect would use the stale password.
                    result?;
                    let authenticated = self
                        .send_immediate_auth(password, ResponsePolicy::AllSucceeded)
                        .await?;
                    if let Some(stored) = stored {
                        stored.accepted();
                    }
                    Ok(authenticated)
                } else {
                    result
                }
            }
            Err(_elapsed) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Password update operation timed out, please check the connection",
            )
            .into()),
        }
    }

    /// Stores `password` for the next background attempt, if still connecting.
    async fn store_background_connect_password(&self, password: &Option<String>) -> bool {
        let mut guard = self.internal_client.write().await;
        if self.background_placeholder(&guard).is_none() {
            return false;
        }
        if let ClientWrapper::Lazy(lazy) = &mut *guard {
            lazy.config
                .authentication_info
                .get_or_insert_default()
                .password = password.clone();
        }
        true
    }

    /// Send AUTH command using IAM token (preferred) or the provided password
    /// Send AUTH to every node; `response_policy` combines their replies.
    async fn send_immediate_auth(
        &mut self,
        password: Option<String>,
        response_policy: ResponsePolicy,
    ) -> RedisResult<Value> {
        // Determine the password to use for authentication
        let pass = if let Some(ref password) = password {
            if password.is_empty() {
                return Err(RedisError::from((
                    ErrorKind::UserOperationError,
                    "Empty password provided for authentication",
                )));
            }
            log_debug("send_immediate_auth", "Using password for authentication");
            password.to_string()
        } else {
            return Err(RedisError::from((
                ErrorKind::UserOperationError,
                "No password provided for authentication",
            )));
        };

        let routing =
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, Some(response_policy)));

        let username = self.get_username().await.ok().flatten();

        let mut cmd = redis::cmd("AUTH");
        if let Some(username) = username {
            cmd.arg(&username);
        }
        cmd.arg(pass);
        // Ungated: this AUTH is itself the pool-borrow reconcile's dispatch, so it
        // must not re-enter the borrow gate.
        let cmd_name = CmdName::of(&cmd);
        self.send_command_ungated(&mut cmd, cmd_name, Some(routing))
            .await
    }

    /// Returns the username if one was configured during client creation. Otherwise, returns None.
    pub async fn get_username(&mut self) -> RedisResult<Option<String>> {
        let client = self.get_or_initialize_client().await?;

        match client {
            ClientWrapper::Cluster { mut client, .. } => match client.get_username().await {
                Ok(Value::SimpleString(username)) => Ok(Some(username)),
                Ok(Value::Nil) => Ok(None),
                Ok(other) => Err(RedisError::from((
                    ErrorKind::ClientError,
                    "Unexpected type",
                    format!("Expected SimpleString or Nil, got: {other:?}"),
                ))),
                Err(e) => Err(RedisError::from((
                    ErrorKind::ResponseError,
                    "Error getting username",
                    format!("Received error - {e:?}."),
                ))),
            },
            ClientWrapper::Standalone(client) => Ok(client.get_username()),
            ClientWrapper::Lazy(_) => unreachable!("Lazy client should have been initialized"),
        }
    }

    /// Create an `IAMTokenManager` when IAM auth is configured.
    ///
    /// Client retrieves tokens on-demand during command execution.
    ///
    /// An IAM token is a bearer credential: it must never be sent over plaintext.
    /// Reject an IAM-configured client when TLS is disabled before the manager (and
    /// thus any token) is created, so initial AUTH, background refresh, and reconnect
    /// all fail closed rather than leaking the token in a cleartext `AUTH`.
    async fn create_iam_token_manager(
        auth_info: &crate::client::types::AuthenticationInfo,
        tls_mode: TlsMode,
    ) -> Result<Option<std::sync::Arc<crate::iam::IAMTokenManager>>, ConnectionError> {
        if let Some(iam_config) = &auth_info.iam_config {
            // TODO #7707: Also reject IAM authentication with `TlsMode::InsecureTls`.
            if tls_mode == TlsMode::NoTls {
                return Err(ConnectionError::IAMError(
                    "IAM authentication requires TLS; refusing to send an IAM token over a plaintext connection".to_string(),
                ));
            }
            // Fail fast on blank identifiers: an empty (or whitespace-only)
            // cluster_name otherwise surfaces only as a connect timeout and a
            // blank region as a server-side auth error, neither of which names
            // the real problem.
            if iam_config.cluster_name.trim().is_empty() {
                return Err(ConnectionError::IAMError(
                    "IAM authentication requires a non-empty cluster name".to_string(),
                ));
            }
            if iam_config.region.trim().is_empty() {
                return Err(ConnectionError::IAMError(
                    "IAM authentication requires a non-empty region".to_string(),
                ));
            }
            if let Some(username) = &auth_info.username {
                match crate::iam::IAMTokenManager::new(
                    iam_config.cluster_name.clone(),
                    username.clone(),
                    iam_config.region.clone(),
                    iam_config.service_type,
                    iam_config.refresh_interval_seconds,
                    iam_config.credentials_provider.clone(),
                )
                .await
                {
                    Ok(mut token_manager) => {
                        token_manager.start_refresh_task();
                        Ok(Some(std::sync::Arc::new(token_manager)))
                    }
                    Err(e) => Err(ConnectionError::IAMError(e.to_string())),
                }
            } else {
                Err(ConnectionError::IAMError(
                    "IAM authentication requires a username".to_string(),
                ))
            }
        } else {
            Ok(None)
        }
    }

    /// Manually retrieve IAM credentials, regenerate the authentication token, and cache the token.
    ///
    /// The refreshed token is used by subsequent reconnect and authentication flows.
    /// Credential-provider and token-signing failures are returned to the caller.
    ///
    /// # Returns
    /// - `Ok(())` if the token was successfully regenerated and cached
    /// - `Err(RedisError)` if no IAM token manager is configured, credential retrieval fails,
    ///   or token signing fails.
    pub async fn refresh_iam_token(&mut self) -> RedisResult<()> {
        // Check if IAM token manager is available
        let iam_manager = self.iam_token_manager.as_ref().ok_or_else(|| {
            RedisError::from((
                ErrorKind::ClientError,
                "No IAM token manager configured - IAM token refresh requires IAM authentication to be enabled during client creation",
            ))
        })?;

        // Refresh the token using the IAM token manager. Explicit refresh must
        // surface provider/signing failures; the manager preserves the previous
        // cached token when generation fails.
        iam_manager.refresh_token().await.map_err(|error| {
            RedisError::from((
                ErrorKind::ClientError,
                "IAM token refresh failed",
                error.to_string(),
            ))
        })
    }
}
// TODO #7683: Reject runtime subscribe commands on a RESP2 client.
/// Trait for executing PubSub commands on the internal client wrapper
pub trait PubSubCommandApplier: Send + Sync {
    /// Send a subscription command (SUBSCRIBE, UNSUBSCRIBE, etc.)
    /// If routing is provided, use it; otherwise use default routing logic
    fn apply_pubsub_command<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        routing: Option<SingleNodeRoutingInfo>,
    ) -> Pin<Box<dyn Future<Output = RedisResult<Value>> + Send + 'a>>;
}

/// Implement the trait for ClientWrapper
impl PubSubCommandApplier for ClientWrapper {
    fn apply_pubsub_command<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        routing: Option<SingleNodeRoutingInfo>,
    ) -> Pin<Box<dyn Future<Output = RedisResult<Value>> + Send + 'a>> {
        Box::pin(async move {
            match self {
                ClientWrapper::Standalone(client) => {
                    // For standalone mode, send unsubscribe commands to all nodes.
                    // This handles ElastiCache scenarios where DNS address could change
                    // So we can't know which node we subscribed to
                    if let Some(command) = cmd.command() {
                        let cmd_upper = command.to_ascii_uppercase();
                        if cmd_upper == b"UNSUBSCRIBE" || cmd_upper == b"PUNSUBSCRIBE" {
                            return client
                                .send_request_to_all_nodes(cmd, Some(ResponsePolicy::AllSucceeded))
                                .await;
                        }
                    }
                    client.send_command(cmd).await
                }
                ClientWrapper::Cluster { client, .. } => {
                    let final_routing = routing
                        .map(RoutingInfo::SingleNode)
                        .or_else(|| RoutingInfo::for_routable(cmd))
                        .unwrap_or(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random));
                    client.route_command(cmd, final_routing).await
                }
                ClientWrapper::Lazy(_) => Err(RedisError::from((
                    ErrorKind::ClientError,
                    "Client not initialized",
                ))),
            }
        })
    }
}

fn load_cmd(code: &[u8]) -> Cmd {
    let mut cmd = redis::cmd("SCRIPT");
    cmd.arg("LOAD").arg(code);
    cmd
}

/// The `EVALSHA` that [`Client::invoke_script`] sends.
pub fn eval_cmd(hash: &str, keys: &Vec<&[u8]>, args: &Vec<&[u8]>) -> Cmd {
    let mut cmd = redis::cmd("EVALSHA");
    cmd.arg(hash).arg(keys.len());
    for key in keys {
        cmd.arg(key);
    }
    for arg in args {
        cmd.arg(arg);
    }
    cmd
}

pub(crate) fn to_duration(time_in_millis: Option<u32>, default: Duration) -> Duration {
    time_in_millis
        .map(|val| Duration::from_millis(val as u64))
        .unwrap_or(default)
}

/// Combine the provided root/CA certificate PEM blobs into a single buffer,
/// rejecting any empty entry. Returns `Ok(None)` when no root certs are provided.
///
/// Shared by the standalone and cluster connection paths so the combining rule and
/// the empty-entry validation live in one place. Callers run this *before* building
/// the cert-reload manager, so the manager never sees unvalidated root material.
/// (Root/CA reload itself is out of scope; see #6529.)
pub(super) fn combine_root_certs(root_certs: &[Vec<u8>]) -> RedisResult<Option<Vec<u8>>> {
    if root_certs.is_empty() {
        return Ok(None);
    }
    if root_certs.iter().any(|cert| cert.is_empty()) {
        return Err(RedisError::from((
            ErrorKind::InvalidClientConfig,
            "Root certificate cannot be empty byte string",
        )));
    }
    // Without a newline between entries, an entry's END line runs into the next
    // entry's BEGIN line and the PEM reader silently skips the next certificate.
    Ok(Some(root_certs.join(&b'\n')))
}

/// Validate the combination of byte-based and path-based mTLS client material.
///
/// Shared by the standalone and cluster connection paths. The byte-based cert/key
/// must be provided together, the path-based cert/key must be provided together,
/// and the two families must not be mixed in the same request (byte-based lands the
/// static, non-reloading material; path-based lands the reloadable material).
pub(super) fn validate_client_cert_config(
    has_client_cert_bytes: bool,
    has_client_key_bytes: bool,
    has_cert_path: bool,
    has_key_path: bool,
) -> RedisResult<()> {
    if has_client_cert_bytes != has_client_key_bytes {
        return Err(RedisError::from((
            ErrorKind::InvalidClientConfig,
            "client_cert and client_key must both be provided or both be empty",
        )));
    }
    if has_cert_path != has_key_path {
        return Err(RedisError::from((
            ErrorKind::InvalidClientConfig,
            "client_cert_path and client_key_path must both be provided or both be empty",
        )));
    }
    if has_cert_path && has_client_cert_bytes {
        return Err(RedisError::from((
            ErrorKind::InvalidClientConfig,
            "client certificate path and client certificate bytes cannot both be provided; use one or the other",
        )));
    }
    Ok(())
}

/// Build a [`crate::tls_reload::CertReloadManager`] for a cluster client when
/// path-based mTLS is configured, starting its background reload task if reload is
/// enabled. Returns `Ok(None)` when no cert paths are configured. `root_cert` is the
/// already-combined-and-validated root material (see [`combine_root_certs`]).
async fn build_cluster_cert_material_manager(
    request: &ConnectionRequest,
    root_cert: Option<Vec<u8>>,
) -> RedisResult<Option<Arc<crate::tls_reload::CertReloadManager>>> {
    let (Some(cert_path), Some(key_path)) = (
        request.client_cert_path.as_ref(),
        request.client_key_path.as_ref(),
    ) else {
        return Ok(None);
    };

    let interval_seconds = request
        .cert_reload
        .as_ref()
        .filter(|cfg| cfg.enabled)
        .map(|cfg| cfg.interval_seconds);

    let mut manager = crate::tls_reload::CertReloadManager::new(
        cert_path.into(),
        key_path.into(),
        root_cert,
        interval_seconds.flatten(),
    )
    .await
    .map_err(|err| {
        RedisError::from((
            ErrorKind::InvalidClientConfig,
            "TLS certificate reload configuration error",
            err.to_string(),
        ))
    })?;

    if interval_seconds.is_some() {
        manager.start_reload_task();
    }

    Ok(Some(Arc::new(manager)))
}

#[allow(clippy::type_complexity)]
async fn create_cluster_client(
    request: ConnectionRequest,
    push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    iam_token_manager: Option<&Arc<crate::iam::IAMTokenManager>>,
    pubsub_synchronizer: Arc<dyn crate::pubsub::PubSubSynchronizer>,
    _rdma_fabric: Option<crate::rdma::Fabric>,
) -> RedisResult<(
    redis::cluster_async::ClusterConnection<GlideConnection>,
    Option<Arc<crate::tls_reload::CertReloadManager>>,
    InheritedCertMaterial,
)> {
    let tls_mode = request.tls_mode.unwrap_or_default();

    let valkey_connection_info = get_valkey_connection_info(&request, iam_token_manager).await;

    let has_root_certs = !request.root_certs.is_empty();
    let has_client_cert = !request.client_cert.is_empty();
    let has_client_key = !request.client_key.is_empty();
    let has_cert_path = request.client_cert_path.is_some();
    let has_key_path = request.client_key_path.is_some();
    validate_client_cert_config(has_client_cert, has_client_key, has_cert_path, has_key_path)?;

    // Combine + validate the root certs first (fail fast on an empty entry) so the
    // cert-reload manager, built next, never sees unvalidated root material.
    let root_cert_bytes = combine_root_certs(&request.root_certs)?;

    // Build the certificate reload manager when path-based mTLS is configured; it
    // validates the initial material and, if reload is enabled, drives the
    // background re-read task. The handle is wired into the cluster reconnect loop
    // so rotated certificates are adopted on reconnect (see
    // `refresh_cert_params_in_cluster_params`).
    let cert_material_manager =
        build_cluster_cert_material_manager(&request, root_cert_bytes.clone()).await?;
    let cert_material_handle = cert_material_manager.as_ref().map(|m| m.get_handle());

    // `tls_params` seeds the initial nodes and (when present) is handed to the
    // cluster builder directly. `tls_certificates` carries the raw byte material for
    // the byte-based case, which the builder re-parses at connect time. For the
    // path-based case we intentionally leave `tls_certificates` as `None` and pass
    // the manager's already-validated params instead, so the builder does not
    // re-read/re-parse the files (which would skip the key-match check and could
    // observe a torn rotation).
    let (tls_params, tls_certificates) = if let Some(manager) = &cert_material_manager {
        if tls_mode == TlsMode::NoTls {
            return Err(RedisError::from((
                ErrorKind::InvalidClientConfig,
                "TLS certificates provided but TLS is disabled",
            )));
        }
        // Path-based mTLS: reuse the manager's validated params as the single source
        // of truth for the initial cluster connection.
        (Some(manager.get_params().await), None)
    } else if has_root_certs || has_client_cert || has_client_key {
        // TODO #7707: Reject root certificates with `TlsMode::InsecureTls`, which ignores them.
        if tls_mode == TlsMode::NoTls {
            return Err(RedisError::from((
                ErrorKind::InvalidClientConfig,
                "TLS certificates provided but TLS is disabled",
            )));
        }

        let client_tls = if has_client_cert && has_client_key {
            Some(redis::ClientTlsConfig {
                client_cert: request.client_cert.clone(),
                client_key: request.client_key.clone(),
            })
        } else {
            None
        };

        let tls_certs = TlsCertificates {
            client_tls,
            root_cert: root_cert_bytes,
        };
        let params = retrieve_tls_certificates(tls_certs.clone())?;
        (Some(params), Some(tls_certs))
    } else {
        (None, None)
    };
    // Snapshot both halves before the locals are consumed by the builder below;
    // scoped connections inherit them from the parent `Client`.
    let inherited_cert_material = InheritedCertMaterial {
        tls_params: tls_params.clone(),
        reload_handle: cert_material_handle.clone(),
    };
    let periodic_topology_checks = match request.periodic_checks {
        Some(PeriodicCheck::Disabled) => None,
        Some(PeriodicCheck::Enabled) => Some(DEFAULT_PERIODIC_TOPOLOGY_CHECKS_INTERVAL),
        Some(PeriodicCheck::ManualInterval(interval)) => Some(interval),
        None => Some(DEFAULT_PERIODIC_TOPOLOGY_CHECKS_INTERVAL),
    };
    let connection_timeout = request.get_connection_timeout();
    let address_resolver = &request.address_resolver;
    let initial_nodes: Vec<_> = request
        .addresses
        .into_iter()
        .map(|address| {
            get_connection_info(
                &address,
                tls_mode,
                valkey_connection_info.clone(),
                tls_params.clone(),
                address_resolver.as_ref(),
            )
        })
        .collect();

    let mut builder = redis::cluster::ClusterClientBuilder::new(initial_nodes)
        .connection_timeout(connection_timeout)
        .retries(DEFAULT_RETRIES);
    let read_from_strategy = request.read_from.unwrap_or_default();
    builder = builder.read_from(match read_from_strategy {
        ReadFrom::AZAffinity(az) => ReadFromReplicaStrategy::AZAffinity(az),
        ReadFrom::AZAffinityReplicasAndPrimary(az) => {
            ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(az)
        }
        ReadFrom::PreferReplica => ReadFromReplicaStrategy::RoundRobin,
        ReadFrom::AllNodes => ReadFromReplicaStrategy::AllNodes,
        ReadFrom::AZAffinityAllNodes(az) => ReadFromReplicaStrategy::AZAffinityAllNodes(az),
        ReadFrom::Primary => ReadFromReplicaStrategy::AlwaysFromPrimary,
    });
    if let Some(interval_duration) = periodic_topology_checks {
        builder = builder.periodic_topology_checks(interval_duration);
    }
    builder = builder.use_protocol(request.protocol.unwrap_or_default());
    builder = builder.database_id(valkey_connection_info.db);
    builder = builder.cache(valkey_connection_info.cache);
    builder = builder.server_assisted_cache(valkey_connection_info.server_assisted_cache);
    #[cfg(feature = "rdma")]
    {
        builder = builder.rdma_fabric(_rdma_fabric.map(crate::rdma::Fabric::opened));
    }
    if let Some(client_name) = valkey_connection_info.client_name {
        builder = builder.client_name(client_name);
    }
    if let Some(lib_name) = valkey_connection_info.lib_name {
        builder = builder.lib_name(lib_name);
    }
    if let Some(lib_ver) = valkey_connection_info.lib_ver {
        builder = builder.lib_ver(lib_ver);
    }
    if tls_mode != TlsMode::NoTls {
        let tls = if tls_mode == TlsMode::SecureTls {
            redis::cluster::TlsMode::Secure
        } else {
            redis::cluster::TlsMode::Insecure
        };
        builder = builder.tls(tls);
        if let Some(certs) = tls_certificates {
            // Byte-based mTLS: the builder re-parses these at connect time.
            builder = builder.certs(certs);
        } else if let Some(params) = tls_params {
            // Path-based mTLS: hand the manager's already-validated params to the
            // builder so it reuses them verbatim instead of re-reading from disk.
            builder = builder.tls_params(params);
        }
    }

    let retry_strategy = match request.connection_retry_strategy {
        Some(strategy) => RetryStrategy::try_new(
            strategy.exponent_base,
            strategy.factor,
            strategy.number_of_retries,
            strategy.jitter_percent,
        )?,
        None => RetryStrategy::default(),
    };
    builder = builder.reconnect_retry_strategy(retry_strategy);

    builder =
        builder.refresh_topology_from_initial_nodes(request.refresh_topology_from_initial_nodes);

    builder = builder.tcp_nodelay(request.tcp_nodelay);

    builder = builder.search_coordinator(request.search_coordinator);

    // Pass the address resolver to the builder for use during topology refresh
    if let Some(resolver) = address_resolver.clone() {
        builder = builder.address_resolver(resolver);
    }

    // Always use with Glide
    builder = builder.periodic_connections_checks(Some(CONNECTION_CHECKS_INTERVAL));

    let recovery_requests_queue_size = request
        .recovery_requests_queue_size
        .unwrap_or(DEFAULT_RECOVERY_REQUESTS_QUEUE_SIZE);
    builder = builder.recovery_requests_queue_size(recovery_requests_queue_size);

    let client = builder.build()?;
    let iam_token_provider: Option<Arc<dyn redis::IAMTokenProvider>> = iam_token_manager
        .map(|manager| Arc::new(manager.get_token_handle()) as Arc<dyn redis::IAMTokenProvider>);

    let cert_params_provider: Option<Arc<dyn redis::CertParamsProvider>> =
        cert_material_handle.map(|handle| Arc::new(handle) as Arc<dyn redis::CertParamsProvider>);

    let mut con = client
        .get_generic_async_connection(
            push_sender,
            Some(pubsub_synchronizer),
            iam_token_provider,
            cert_params_provider,
        )
        .await?;

    // This validation ensures that sharded subscriptions are not applied to Redis engines older than version 7.0,
    // preventing scenarios where the client becomes inoperable or, worse, unaware that sharded pubsub messages are not being received.
    // The issue arises because `client.get_async_connection()` might succeed even if the engine does not support sharded pubsub.
    // For example, initial connections may exclude the target node for sharded subscriptions, allowing the creation to succeed,
    // but subsequent resubscription tasks will fail when `setup_connection()` cannot establish a connection to the node.
    //
    // One approach to handle this would be to check the engine version inside `setup_connection()` and skip applying sharded subscriptions.
    // However, this approach would leave the application unaware that the subscriptions were not applied, requiring the user to analyze logs to identify the issue.
    // Instead, we explicitly check the engine version here and fail the connection creation if it is incompatible with sharded subscriptions.

    if let Some(pubsub_subscriptions) = &request.pubsub_subscriptions
        && pubsub_subscriptions.contains_key(&redis::PubSubSubscriptionKind::Sharded)
    {
        let info_res = con
            .route_command(
                redis::cmd("INFO").arg("SERVER"),
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random),
            )
            .await?;
        let info_dict: InfoDict = FromRedisValue::from_redis_value(&info_res)?;
        match info_dict.get::<String>("redis_version") {
            Some(version) => match (Versioning::new(version), Versioning::new("7.0")) {
                (Some(server_ver), Some(min_ver)) => {
                    if server_ver < min_ver {
                        return Err(RedisError::from((
                            ErrorKind::InvalidClientConfig,
                            "Sharded subscriptions provided, but the engine version is < 7.0",
                        )));
                    }
                }
                _ => {
                    return Err(RedisError::from((
                        ErrorKind::ResponseError,
                        "Failed to parse engine version",
                    )));
                }
            },
            _ => {
                return Err(RedisError::from((
                    ErrorKind::ResponseError,
                    "Could not determine engine version from INFO result",
                )));
            }
        }
    }
    Ok((con, cert_material_manager, inherited_cert_material))
}

#[derive(thiserror::Error)]
pub enum ConnectionError {
    Standalone(standalone_client::StandaloneClientConnectionError),
    Cluster(redis::RedisError),
    Timeout,
    IoError(std::io::Error),
    Configuration(String),
    /// The compression configuration was rejected. Kept apart from `Configuration` because
    /// `is_configuration` must not include it: wrappers reported it like any other creation
    /// failure before 2.6, and changing its exception type would break callers.
    CompressionConfiguration(String),
    IAMError(String),
    Rdma(crate::rdma::RdmaUnavailable),
}

impl From<crate::rdma::RdmaUnavailable> for ConnectionError {
    fn from(reason: crate::rdma::RdmaUnavailable) -> Self {
        ConnectionError::Rdma(reason)
    }
}

impl std::fmt::Debug for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Standalone(arg0) => f.debug_tuple("Standalone").field(arg0).finish(),
            Self::Cluster(arg0) => f.debug_tuple("Cluster").field(arg0).finish(),
            Self::IoError(arg0) => f.debug_tuple("IoError").field(arg0).finish(),
            Self::Timeout => write!(f, "Timeout"),
            Self::Configuration(arg0) => f.debug_tuple("Configuration").field(arg0).finish(),
            Self::CompressionConfiguration(arg0) => f
                .debug_tuple("CompressionConfiguration")
                .field(arg0)
                .finish(),
            Self::IAMError(arg0) => f.debug_tuple("IAMError").field(arg0).finish(),
            Self::Rdma(arg0) => f.debug_tuple("Rdma").field(arg0).finish(),
        }
    }
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectionError::Standalone(err) => write!(f, "{err:?}"),
            ConnectionError::Cluster(err) => write!(f, "{err}"),
            ConnectionError::IoError(err) => write!(f, "{err}"),
            ConnectionError::Timeout => f.write_str("connection attempt timed out"),
            ConnectionError::Configuration(msg)
            | ConnectionError::CompressionConfiguration(msg) => {
                write!(f, "configuration error: {msg}")
            }
            ConnectionError::IAMError(msg) => write!(f, "IAM authentication error: {msg}"),
            ConnectionError::Rdma(reason) => write!(f, "RDMA unavailable: {reason}"),
        }
    }
}

fn format_optional_value<T>(name: &'static str, value: Option<T>) -> String
where
    T: std::fmt::Display,
{
    if let Some(value) = value {
        format!("\n{name}: {value}")
    } else {
        String::new()
    }
}

impl ConnectionError {
    /// Whether the request was rejected by validation, before any connection was attempted.
    ///
    /// Excludes `CompressionConfiguration`, whose reported type predates this check.
    pub fn is_configuration(&self) -> bool {
        matches!(self, ConnectionError::Configuration(_))
    }
}

fn sanitized_request_string(request: &ConnectionRequest) -> String {
    let addresses = request
        .addresses
        .iter()
        .map(NodeAddress::endpoint)
        .collect::<Vec<_>>()
        .join(", ");
    let tls_mode = request
        .tls_mode
        .map(|tls_mode| {
            format!(
                "\nTLS mode: {}",
                match tls_mode {
                    TlsMode::NoTls => "No TLS",
                    TlsMode::SecureTls => "Secure",
                    TlsMode::InsecureTls => "Insecure",
                }
            )
        })
        .unwrap_or_default();
    let cluster_mode = if request.cluster_mode_enabled {
        "\nCluster mode"
    } else {
        "\nStandalone mode"
    };
    let request_timeout = format!(
        "\nRequest timeout: {}",
        request
            .request_timeout
            .unwrap_or(DEFAULT_RESPONSE_TIMEOUT.as_millis() as u32)
    );
    let connection_timeout = format!(
        "\nConnection timeout: {}",
        request.get_connection_timeout().as_millis()
    );
    let database_id = format!("\ndatabase ID: {}", request.database_id);
    let rfr_strategy = request
        .read_from
        .clone()
        .map(|rfr| {
            format!(
                "\nRead from Replica mode: {}",
                match rfr {
                    ReadFrom::Primary => "Only primary",
                    ReadFrom::PreferReplica => "Prefer replica",
                    ReadFrom::AZAffinity(_) => "Prefer replica in user's availability zone",
                    ReadFrom::AZAffinityReplicasAndPrimary(_) =>
                        "Prefer replica and primary in user's availability zone",
                    ReadFrom::AllNodes => "All nodes (primary and replicas)",
                    ReadFrom::AZAffinityAllNodes(_) =>
                        "All nodes (primary and replicas) in user's availability zone",
                }
            )
        })
        .unwrap_or_default();
    let connection_retry_strategy = request.connection_retry_strategy.as_ref().map(|strategy|
            format!("\nreconnect backoff strategy: number of increasing duration retries: {}, base: {}, factor: {}, jitter: {:?}",
        strategy.number_of_retries, strategy.exponent_base, strategy.factor, strategy.jitter_percent)).unwrap_or_default();
    let protocol = request
        .protocol
        .map(|protocol| format!("\nProtocol: {protocol:?}"))
        .unwrap_or_default();
    let client_name = request
        .client_name
        .as_ref()
        .map(|client_name| format!("\nClient name: {client_name}"))
        .unwrap_or_default();
    let periodic_checks = if request.cluster_mode_enabled {
        match request.periodic_checks {
            Some(PeriodicCheck::Disabled) => "\nPeriodic Checks: Disabled".to_string(),
            Some(PeriodicCheck::Enabled) => format!(
                "\nPeriodic Checks: Enabled with default interval of {DEFAULT_PERIODIC_TOPOLOGY_CHECKS_INTERVAL:?}"
            ),
            Some(PeriodicCheck::ManualInterval(interval)) => format!(
                "\nPeriodic Checks: Enabled with manual interval of {:?}s",
                interval.as_secs()
            ),
            None => String::new(),
        }
    } else {
        String::new()
    };

    let pubsub_subscriptions = request
        .pubsub_subscriptions
        .as_ref()
        .map(|pubsub_subscriptions| format!("\nPubsub subscriptions: {pubsub_subscriptions:?}"))
        .unwrap_or_default();

    let inflight_requests_limit = format_optional_value(
        "\nInflight requests limit: {}",
        request.inflight_requests_limit,
    );

    let recovery_requests_queue_size = format_optional_value(
        "\nRecovery requests queue size: {}",
        request.recovery_requests_queue_size,
    );

    let node_discovery_mode = match request.node_discovery_mode {
        NodeDiscoveryMode::Standard => "\nNode discovery mode: Standard",
        NodeDiscoveryMode::Static => "\nNode discovery mode: Static",
        NodeDiscoveryMode::DiscoverAll => "\nNode discovery mode: DiscoverAll",
    };

    // Log only that path-based mTLS / reload is configured, and its interval —
    // never the certificate/key material itself.
    let client_cert_paths = if request.client_cert_path.is_some() {
        "\nmTLS client certificate: path-based (reloadable)"
    } else if !request.client_cert.is_empty() {
        "\nmTLS client certificate: byte-based (static)"
    } else {
        ""
    };
    let cert_reload = request
        .cert_reload
        .as_ref()
        .filter(|cfg| cfg.enabled)
        .map(|cfg| {
            format!(
                "\nmTLS certificate reload: enabled (interval: {}s)",
                cfg.interval_seconds.unwrap_or(300)
            )
        })
        .unwrap_or_default();

    let rdma = request.rdma.log_summary();

    format!(
        "\nAddresses: {addresses}{tls_mode}{cluster_mode}{request_timeout}{connection_timeout}{rfr_strategy}{connection_retry_strategy}{database_id}{protocol}{client_name}{periodic_checks}{pubsub_subscriptions}{inflight_requests_limit}{recovery_requests_queue_size}{node_discovery_mode}{client_cert_paths}{cert_reload}{rdma}",
    )
}

/// Rejects a command with no arguments. The server sends no reply to it, which would
/// shift every later reply on the connection to the wrong request.
pub(crate) fn reject_empty_command(cmd: &Cmd) -> RedisResult<()> {
    if cmd.args_iter().next().is_none() {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Received command without a command name or arguments",
        )));
    }
    Ok(())
}

/// The error for a command refused because the client circuit breaker is open.
fn circuit_breaker_open() -> RedisError {
    RedisError::from((
        ErrorKind::CircuitBreakerOpen,
        "Client circuit breaker is open - core unhealthy",
    ))
}
/// Create a compression manager from the given configuration
/// Returns None if compression is disabled or not configured
fn create_compression_manager(
    compression_config: Option<CompressionConfig>,
) -> Result<Option<Arc<CompressionManager>>, ConnectionError> {
    let Some(config) = compression_config else {
        return Ok(None);
    };

    if !config.enabled {
        return Ok(None);
    }

    let backend: Box<dyn crate::compression::CompressionBackend> = match config.backend {
        CompressionBackendType::Zstd => Box::new(ZstdBackend::new()),
        CompressionBackendType::Lz4 => Box::new(Lz4Backend::new()),
    };

    let manager = CompressionManager::new(backend, config).map_err(|e| {
        ConnectionError::CompressionConfiguration(format!(
            "Failed to create compression manager: {}",
            e
        ))
    })?;

    Ok(Some(Arc::new(manager)))
}

impl Client {
    pub async fn new(
        mut request: ConnectionRequest,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    ) -> Result<Self, ConnectionError> {
        // Every binding reaches this through the protobuf conversion, and the Rust client
        // builds `ConnectionRequest` directly. `StandaloneClient::create_client` repeats it
        // for direct callers.
        request.read_from = request.read_from.map(ReadFrom::with_trimmed_client_az);
        // Validate library name and version.
        if let Some(lib_name) = request.lib_name.as_deref() {
            validate_effective_lib_name(lib_name).map_err(ConnectionError::Configuration)?;
        }
        if let Some(lib_ver) = request.lib_ver.as_deref() {
            validate_effective_lib_ver(lib_ver).map_err(ConnectionError::Configuration)?;
        }
        let connection_retry_strategy = match &request.connection_retry_strategy {
            Some(strategy) => RetryStrategy::try_new(
                strategy.exponent_base,
                strategy.factor,
                strategy.number_of_retries,
                strategy.jitter_percent,
            )
            .map_err(|err| {
                ConnectionError::Configuration(match err.detail() {
                    Some(detail) => format!("invalid reconnect strategy: {detail}"),
                    None => err.to_string(),
                })
            })?,
            None => RetryStrategy::default(),
        };
        validate_unix_socket_addresses(&request).map_err(ConnectionError::Configuration)?;
        // TODO #7683: Reject Pub/Sub subscriptions combined with RESP2 with a configuration error.
        // TODO #7690: Reject sharded subscriptions on a standalone client with a configuration
        // error.

        if let Some(conflict) = request.rdma_conflict() {
            return Err(crate::rdma::RdmaUnavailable::IncompatibleSetting(conflict).into());
        }

        // Open the fabric before connecting, or fail fast with the root cause.
        let rdma_fabric = crate::rdma::open(&request.rdma)?;

        let client_creation_timeout = creation_timeout(&request);

        log_info(
            "Connection configuration",
            sanitized_request_string(&request),
        );
        let request_timeout = to_duration(request.request_timeout, DEFAULT_RESPONSE_TIMEOUT);
        let inflight_requests_limit = request
            .inflight_requests_limit
            .unwrap_or(DEFAULT_MAX_INFLIGHT_REQUESTS);
        let inflight_requests_allowed = Arc::new(AtomicIsize::new(
            inflight_requests_limit.try_into().unwrap(),
        ));

        // Create compression manager from configuration
        let compression_manager = create_compression_manager(request.compression_config.clone())?;

        let reconciliation_interval = match request.pubsub_reconciliation_interval_ms {
            Some(ms) if ms > 0 => Some(Duration::from_millis(ms as u64)),
            _ => None,
        };

        let client_side_cache = request.client_side_cache.as_ref().map(|config| {
            get_or_create_cache(
                &config.cache_id,
                config.max_cache_kb,
                config.entry_ttl_ms,
                config.eviction_policy,
                config.enable_metrics,
            )
        });
        let server_assisted_cache = request
            .client_side_cache
            .as_ref()
            .is_some_and(|config| config.server_assisted);

        tokio::time::timeout(client_creation_timeout, async move {
            // Create shared, thread-safe wrapper for the internal client that starts as lazy
            // Arc<RwLock<T>> enables multiple async tasks to safely share and modify the client state
            let internal_client_arc =
                Arc::new(RwLock::new(ClientWrapper::Lazy(Box::new(LazyClient {
                    config: request.clone(),
                    push_sender: push_sender.clone(),
                    last_failure: None,
                    last_error: None,
                }))));

            let initial_subscriptions = request.pubsub_subscriptions.clone();

            let pubsub_synchronizer = create_pubsub_synchronizer(
                push_sender.clone(),
                initial_subscriptions,
                request.cluster_mode_enabled,
                Arc::downgrade(&internal_client_arc),
                reconciliation_interval,
                request_timeout,
            )
            .await;

            // Extract connection metadata for OTel span attributes.
            // Port 0 is normalized to the default (6379) for OTel reporting. A Unix
            // socket address reports its path as the address and has no port.
            let (server_address, server_port) = match request.addresses.first() {
                Some(addr) => match &addr.unix_socket_path {
                    Some(path) => (path.display().to_string(), None),
                    None => (addr.host.clone(), Some(get_port(addr))),
                },
                None => ("unknown".to_string(), Some(6379)),
            };
            let otel_metadata = types::OTelMetadata {
                server_address,
                server_port,
                db_namespace: request.database_id.to_string(),
            };

            // Create the Client first without IAM token manager
            let inflight_limit: isize = inflight_requests_limit.try_into().unwrap();
            let inflight_log_interval = (inflight_limit / 10).max(1);
            // Filled in below, once the internal client has been built and its TLS
            // certificate material is known.
            let cert_material_cell: Arc<OnceLock<InheritedCertMaterial>> = Arc::default();
            let client = Self {
                shared: Arc::new(ClientShared {
                    internal_client: internal_client_arc.clone(),
                    request_timeout,
                    inflight_requests_allowed,
                    inflight_requests_limit: inflight_limit,
                    inflight_log_interval,
                    compression_manager: compression_manager.clone(),
                    pubsub_synchronizer: pubsub_synchronizer.clone(),
                    client_side_cache,
                    server_assisted_cache,
                    #[cfg(feature = "rdma")]
                    rdma_fabric: rdma_fabric.clone(),
                    #[cfg(feature = "rdma")]
                    rdma_regions: Default::default(),
                    latency_tracker: Arc::new(crate::timeout_watchdog::LatencyTracker::new(4096)),
                    circuit_breaker: request.client_circuit_breaker.as_ref().map(|config| {
                        let defaults = circuit_breaker::ClientCircuitBreakerConfig::default();
                        Arc::new(circuit_breaker::ClientCircuitBreaker::new(
                            circuit_breaker::ClientCircuitBreakerConfig {
                                window_size: Duration::from_millis(if config.window_size_ms > 0 {
                                    config.window_size_ms as u64
                                } else {
                                    defaults.window_size.as_millis() as u64
                                }),
                                failure_rate_threshold: if config.failure_rate_threshold > 0.0 {
                                    config.failure_rate_threshold
                                } else {
                                    defaults.failure_rate_threshold
                                },
                                min_errors: if config.min_errors > 0 {
                                    config.min_errors
                                } else {
                                    defaults.min_errors
                                },
                                open_timeout: Duration::from_millis(
                                    if config.open_timeout_ms > 0 {
                                        config.open_timeout_ms as u64
                                    } else {
                                        defaults.open_timeout.as_millis() as u64
                                    },
                                ),
                                count_timeouts: config.count_timeouts,
                                consecutive_successes: if config.consecutive_successes > 0 {
                                    config.consecutive_successes
                                } else {
                                    defaults.consecutive_successes
                                },
                            },
                        ))
                    }),
                    current_database: Arc::new(AtomicU32::new(request.database_id as u32)),
                    db_maybe_dirty: Arc::new(AtomicBool::new(false)),
                    unresettable: Arc::new(AtomicBool::new(false)),
                    multi_seen: Arc::new(AtomicBool::new(false)),
                    watch_seen: Arc::new(AtomicBool::new(false)),
                    watch_routes: Arc::new(std::sync::Mutex::new(Default::default())),
                    last_iam_generation: Arc::new(AtomicU64::new(0)),
                    is_pool_managed: Arc::new(AtomicBool::new(false)),
                    pool_discarded: Arc::new(AtomicBool::new(false)),
                    iam_reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
                    multi_active: Arc::new(AtomicBool::new(false)),
                    is_cluster: request.cluster_mode_enabled,
                    killed: AtomicBool::new(false),
                    unfinished_requests: AtomicUsize::new(0),
                    no_unfinished_requests: Notify::new(),
                    lazy_connect_failures: AtomicU64::new(0),
                    read_only: request.read_only,
                    search_coordinator: request.search_coordinator,
                    cert_material: cert_material_cell.clone(),
                    address_resolver: request.address_resolver.clone(),
                    configures_cert_material: request_configures_cert_material(&request),
                    credentials: credentials::CredentialsHandle::new(
                        credentials::PasswordCredentials {
                            username: request
                                .authentication_info
                                .as_ref()
                                .and_then(|info| info.username.clone()),
                            password: request
                                .authentication_info
                                .as_ref()
                                .and_then(|info| info.password.clone()),
                        },
                    ),
                }),
                iam_token_manager: None,
                otel_metadata: Arc::new(otel_metadata),
            };

            let client_arc = Arc::new(RwLock::new(client));

            // TODO #7707: Warn once when a password is configured with `TlsMode::NoTls`.
            // Create IAM token manager if needed
            let iam_token_manager = if let Some(auth_info) = &request.authentication_info {
                Self::create_iam_token_manager(auth_info, request.tls_mode.unwrap_or_default())
                    .await?
            } else {
                None
            };

            // Update the client with the IAM token manager
            {
                let mut client_guard = client_arc.write().await;
                client_guard.iam_token_manager = iam_token_manager.clone();
                // Seed the bookmark to the generation the initial connection AUTHs
                // with, so the first borrow of a fresh IAM client skips a redundant
                // re-AUTH.
                if let Some(manager) = &iam_token_manager {
                    client_guard
                        .last_iam_generation
                        .store(manager.token_generation(), Ordering::Release);
                }
            }

            let connect_in_background = request.connect_in_background;
            let is_lazy = request.lazy_connect || connect_in_background;
            let internal_client = if is_lazy {
                ClientWrapper::Lazy(Box::new(LazyClient {
                    config: request,
                    push_sender,
                    last_failure: None,
                    last_error: None,
                }))
            } else if request.cluster_mode_enabled {
                let (client, cert_material_manager, cert_material) = create_cluster_client(
                    request,
                    push_sender,
                    iam_token_manager.as_ref(),
                    pubsub_synchronizer.clone(),
                    rdma_fabric,
                )
                .await
                .map_err(ConnectionError::Cluster)?;
                let _ = cert_material_cell.set(cert_material);
                ClientWrapper::Cluster {
                    client,
                    _cert_material_manager: cert_material_manager,
                }
            } else {
                let standalone = StandaloneClient::create_client_with_rdma(
                    request,
                    push_sender,
                    iam_token_manager.as_ref(),
                    Some(pubsub_synchronizer.clone()),
                    rdma_fabric,
                )
                .await
                .map_err(ConnectionError::Standalone)?;
                let _ = cert_material_cell.set(standalone.cert_material().clone());
                ClientWrapper::Standalone(standalone)
            };

            // Update the internal client with the actual client
            {
                let mut guard = internal_client_arc.write().await;
                *guard = internal_client;
            }

            if !is_lazy {
                pubsub_synchronizer.trigger_reconciliation();
                if let Err(e) = pubsub_synchronizer.wait_for_sync(0, None, None, None).await {
                    log_error(
                        "Client::new",
                        format!(
                            "Failed to establish initial subscriptions within timeout: {:?}",
                            e
                        ),
                    );
                }
            }

            // Return the client from the Arc
            let client = {
                let client_guard = client_arc.read().await;
                client_guard.clone()
            };
            if connect_in_background {
                spawn_background_connect(
                    &client,
                    connection_retry_strategy,
                    client_creation_timeout,
                );
            }

            Ok(client)
        })
        .await
        .map_err(|_| ConnectionError::Timeout)?
    }

    /// Get the compression manager if compression is enabled
    ///
    /// # Returns
    /// * `Some(Arc<CompressionManager>)` - If compression is enabled and configured
    /// * `None` - If compression is disabled or not configured
    pub fn compression_manager(&self) -> Option<Arc<CompressionManager>> {
        self.compression_manager.clone()
    }

    /// Returns the configured request timeout for this client.
    pub fn get_request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Returns the current database the client is operating on.
    /// Updated whenever SELECT is called. Scope connections use this to inherit
    /// the parent's current database at acquire time.
    pub fn current_database(&self) -> u32 {
        self.current_database.load(Ordering::Acquire)
    }

    /// The static TLS parameters the live connection was built with (`None` until
    /// a lazy client connects, or when no custom certificate material is
    /// configured). A scoped connection reads these only when no reload handle is
    /// configured — i.e. for inline (byte-based) certificate material; with
    /// path-based reload the handle is the source, since this snapshot goes stale
    /// at the first rotation.
    pub(crate) fn tls_params(&self) -> Option<redis::TlsConnParams> {
        self.cert_material
            .get()
            .and_then(|material| material.tls_params.clone())
    }

    /// The live certificate-reload handle, when path-based reload is configured.
    /// A scoped connection reads the freshest adopted material off the handle when
    /// it is created, rather than the `tls_params` snapshot taken at
    /// parent-connect. A live scope does not re-handshake, so it keeps the material
    /// it was created with until it is released.
    pub(crate) fn cert_reload_handle(&self) -> Option<crate::tls_reload::CertReloadHandle> {
        self.cert_material
            .get()
            .and_then(|material| material.reload_handle.clone())
    }

    /// Seed the write-once cert-material cell the way a live connect does, so tests
    /// can build a parent that already carries inherited material.
    #[cfg(test)]
    pub(crate) fn set_cert_material_for_test(&self, material: InheritedCertMaterial) {
        let _ = self.cert_material.set(material);
    }

    /// Open the circuit breaker the way failing commands do.
    #[cfg(test)]
    pub(crate) fn trip_circuit_breaker_for_test(&self) {
        let cb = self.circuit_breaker.as_ref().expect("breaker configured");
        for _ in 0..64 {
            if !cb.is_healthy() {
                return;
            }
            cb.on_result(true, Some("Timeout"), 0);
        }
        panic!("the breaker did not open after 64 failures");
    }

    /// Whether the release reset would have anything to send or would fail.
    #[cfg(test)]
    pub(crate) fn borrow_is_dirty_for_test(&self) -> bool {
        self.multi_seen.load(Ordering::Acquire)
            || self.watch_seen.load(Ordering::Acquire)
            || self.unresettable.load(Ordering::Acquire)
            || self.shared.db_maybe_dirty.load(Ordering::Acquire)
    }

    /// Mark the borrow as having sent MULTI, as `track_transaction_state` does.
    #[cfg(test)]
    pub(crate) fn set_multi_sent_for_test(&self, sent: bool) {
        self.multi_active.store(sent, Ordering::Release);
        self.multi_seen.store(sent, Ordering::Release);
    }

    /// The configured custom address resolver, if any. Applied to a standalone
    /// scope's seed; see `scope::build_scope_connection_addr` for the cluster case.
    pub(crate) fn address_resolver(&self) -> Option<Arc<dyn AddressResolver>> {
        self.address_resolver.clone()
    }

    /// Whether this client configured custom certificate material (see the field).
    pub(crate) fn configures_cert_material(&self) -> bool {
        self.configures_cert_material
    }

    /// See `credentials`.
    pub(crate) fn credentials(&self) -> &credentials::CredentialsHandle {
        &self.credentials
    }

    /// Returns a reference to the per-client latency tracker (for watchdog diagnostics).
    pub fn latency_tracker(&self) -> &Arc<crate::timeout_watchdog::LatencyTracker> {
        &self.latency_tracker
    }

    /// Reset connection state to a clean baseline after a pool borrow is returned.
    /// Like the scope pool's `ConnectionState`, it sends only the commands the
    /// borrow's own dispatches call for, so a clean borrow sends nothing. A reset
    /// that does send fans out, so an unreachable node can still fail it, which
    /// discards the client (the safe direction).
    ///
    /// - DISCARD — if the borrow sent MULTI (`multi_seen`); to `AllNodes` on
    ///   cluster, then a PING to every node to confirm none still has it open. A
    ///   "DISCARD without MULTI" reply is ignored (see the call site); any other
    ///   failure, `NOPERM` included, fails the reset.
    /// - UNWATCH — if the borrow sent WATCH (`watch_seen`): DISCARD only unwatches
    ///   when a MULTI is still open. On cluster, only to the primaries the WATCHes
    ///   reached (`watch_routes`) when those are known.
    /// - SELECT <configured_db> — when the database drifted
    ///   (`current_database() != configured_db`) or a SELECT may have applied
    ///   untracked (`db_maybe_dirty`). A clean db-0 cluster pool must not send a
    ///   `SELECT` the cluster server rejects; cluster supports multiple databases
    ///   since Valkey 9.0.0 (`cluster-databases`), so a drift is undone there too.
    ///
    /// Fails without sending anything when the borrow left state no command undoes
    /// (`unresettable`), or when a read-only standalone client, which rejects
    /// DISCARD/UNWATCH locally, has MULTI or WATCH tracked as sent. Does not
    /// UNSUBSCRIBE: callers must not subscribe on a pooled client (use the parent
    /// client's pub/sub API, which keeps dedicated connections).
    pub async fn reset_connection_state(&mut self, configured_db: u32) -> RedisResult<()> {
        if self.unresettable.load(Ordering::Acquire) {
            return Err(RedisError::from((
                ErrorKind::ClientError,
                "Pooled client subscribed, ran MONITOR or RESET, changed CLIENT REPLY, \
                 sent WATCH to a replica, or had a blocking command fail with a timeout \
                 or IO error during the borrow; its connection cannot be reset",
            )));
        }
        let is_cluster = self.is_cluster_mode();
        let all_nodes = || RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None));
        // Taken, not loaded: a MULTI/WATCH a stray task dispatches during the reset
        // sets the flag again and is cleaned up on the next release (the borrower
        // in between can see it; concurrent use of a borrow is out of contract). A
        // failed reset discards the client, so clearing them early loses nothing.
        let multi_seen = self.multi_seen.swap(false, Ordering::AcqRel);
        let watch_seen = self.watch_seen.swap(false, Ordering::AcqRel);
        if (multi_seen || watch_seen) && !is_cluster && self.read_only {
            return Err(RedisError::from((
                ErrorKind::ClientError,
                "Read-only pooled client sent MULTI or WATCH; its connection cannot be reset",
            )));
        }
        if multi_seen {
            let discard_result = self
                .send_reset_command(&mut redis::cmd("DISCARD"), is_cluster.then(all_nodes))
                .await;
            // Classify by message, not `is_err()`. "DISCARD without MULTI" means the
            // borrow already closed its transaction. On cluster it is unavoidable
            // even on success: DISCARD fans out to AllNodes but a MULTI lives on one
            // node, so the others answer "without MULTI" and the `None`-policy
            // aggregate surfaces that as an Err.
            if let Err(e) = &discard_result
                && !Self::is_discard_without_multi(e)
            {
                return discard_result.map(|_| ());
            }
            // The reset isn't tracked, so close the re-AUTH defer here.
            self.multi_active.store(false, Ordering::Release);
            // The aggregate keeps only the first node's error, so a sibling's
            // "without MULTI" can mask a real one from the node holding the MULTI.
            // Every node must answer PONG: QUEUED means a MULTI is still open.
            if is_cluster {
                let pong = Value::SimpleString("PONG".into());
                let all_pong = match self
                    .send_reset_command(&mut redis::cmd("PING"), Some(all_nodes()))
                    .await?
                {
                    Value::Map(replies) => replies.iter().all(|(_, v)| *v == pong),
                    other => other == pong,
                };
                if !all_pong {
                    return Err(RedisError::from((
                        ErrorKind::ClientError,
                        "Pooled client's MULTI is still open after DISCARD; its connection \
                         cannot be reset",
                    )));
                }
            }
        }
        if watch_seen {
            // Taken after `watch_seen`: a WATCH racing the reset re-sets the flag, so
            // its route is cleaned up on this release or the next.
            let watched =
                std::mem::take(&mut *self.watch_routes.lock().unwrap_or_else(|e| e.into_inner()));
            let targets = match &watched {
                WatchedPrimaries::Known(recorded) if is_cluster => {
                    let mut owners = std::collections::HashMap::new();
                    for &slot in recorded.keys() {
                        if let Ok(address) = self.address_for_slot(slot).await {
                            owners.insert(slot, address);
                        }
                    }
                    watched.unwatch_targets(|slot| owners.get(&slot).cloned())
                }
                _ => UnwatchTargets::AllPrimaries,
            };
            match targets {
                // Only the primaries the WATCHes reached, sent together, so a down
                // node elsewhere can't fail the reset.
                UnwatchTargets::Primaries(routes) => {
                    futures::future::try_join_all(routes.into_iter().map(|route| {
                        let mut client = self.clone();
                        async move {
                            let to =
                                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route));
                            client
                                .send_reset_command(&mut redis::cmd("UNWATCH"), Some(to))
                                .await
                        }
                    }))
                    .await?;
                }
                UnwatchTargets::AllPrimaries => {
                    self.send_reset_command(&mut redis::cmd("UNWATCH"), None)
                        .await?;
                }
            }
        }

        // `None` routing is intentional: SELECT is an AllNodes command, so it fans
        // out to every node without spelling it out like DISCARD above.
        if self.current_database() != configured_db
            || self.shared.db_maybe_dirty.load(Ordering::Acquire)
        {
            let mut select_cmd = redis::cmd("SELECT");
            select_cmd.arg(configured_db.to_string());
            self.send_reset_command(&mut select_cmd, None).await?;
        }
        // Cleared only after a successful reset: the connection is now on the
        // configured db.
        self.shared.db_maybe_dirty.store(false, Ordering::Release);

        Ok(())
    }

    /// True when `e` is the server's "DISCARD without MULTI" reply (no transaction
    /// open) — the one DISCARD error `reset_connection_state` tolerates.
    fn is_discard_without_multi(e: &RedisError) -> bool {
        e.detail()
            .map(|d| d.contains("DISCARD without MULTI"))
            .unwrap_or(false)
    }

    /// Refresh IAM authentication before dispatching a command, transaction, or
    /// pipeline — the shared entry gate for all three execution APIs.
    ///
    /// A pool-managed client sits idle between borrows, so its live connection can
    /// hold a token that rotated in the gap: `prepare_for_borrow` re-AUTHs it before
    /// the first command runs, so the borrower never runs on a stale-auth connection.
    /// A direct client stays hot and keeps the reconnect-deferred pull model: refresh
    /// the stored password on `token_changed` without an immediate AUTH.
    async fn reconcile_iam_before_dispatch(&mut self) -> RedisResult<()> {
        if self.is_pool_managed.load(Ordering::Acquire) {
            return self.prepare_for_borrow().await;
        }
        if let Some(iam_manager) = &self.iam_token_manager
            && iam_manager.token_changed()
        {
            let current_token = iam_manager.get_token().await;
            if current_token.is_empty() {
                return Err(RedisError::from((
                    ErrorKind::ClientError,
                    "IAM token not available",
                )));
            }
            iam_manager.clear_token_changed();
            log_debug(
                "update_connection_password",
                "Updating connection password with IAM token",
            );
            self.update_connection_password(Some(current_token), false)
                .await?;
        }
        Ok(())
    }

    /// Mark this client as pool-managed. Called at the pool ownership boundary
    /// (`ClientPool::add_client`/`add_client_reserved`, and the FFI
    /// `create_pool_client`). Enables the borrow-time IAM reconcile in
    /// `send_command`; direct clients leave it unset.
    pub fn mark_pool_managed(&self) {
        self.is_pool_managed.store(true, Ordering::Release);
    }

    /// Mark this client discarded by its pool: every clone's later sends fail
    /// with [`ErrorKind::ClientClosed`].
    ///
    /// Also closes its sockets, so sends in flight fail and the server drops a
    /// command blocked on them, and drops the connection for every clone.
    pub fn mark_pool_discarded(&self) {
        self.pool_discarded.store(true, Ordering::Release);
        // Kill before the swap: a sender's clone of the wrapper keeps the
        // connection, and `try_write` fails while one is being taken.
        if let Ok(wrapper) = self.internal_client.try_read() {
            wrapper.kill();
        }
        let closed = || {
            ClientWrapper::Lazy(Box::new(LazyClient {
                config: ConnectionRequest::default(),
                push_sender: None,
                last_failure: None,
                last_error: None,
            }))
        };
        // The replaced wrapper is killed too: the `try_read` above fails while a
        // writer (lazy init, an `update_stored_*`) holds or waits for the lock.
        let internal_client = self.internal_client.clone();
        if let Ok(mut wrapper) = internal_client.try_write() {
            std::mem::replace(&mut *wrapper, closed()).kill();
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                std::mem::replace(&mut *internal_client.write().await, closed()).kill();
            });
        } else {
            // Outside a runtime (e.g. a binding thread destroying the pool while
            // holding its lock): wait for the wrapper lock on another thread so
            // disposal never blocks the caller.
            let _ = std::thread::Builder::new().spawn(move || {
                futures::executor::block_on(async {
                    std::mem::replace(&mut *internal_client.write().await, closed()).kill();
                });
            });
        }
    }

    /// A `Lazy` wrapper seen after a command ran: the pool discarded the client
    /// mid-command, and its connection is never reused, so skip the bookkeeping.
    fn lazy_after_discard(&self) -> RedisResult<()> {
        if self.pool_discarded.load(Ordering::Acquire) {
            return Ok(());
        }
        unreachable!("Lazy client should have been initialized")
    }

    pub(crate) fn reject_if_pool_discarded(&self) -> RedisResult<()> {
        if self.pool_discarded.load(Ordering::Acquire) {
            return Err(RedisError::from((
                ErrorKind::ClientClosed,
                "Pooled client was reclaimed by the pool",
            )));
        }
        Ok(())
    }

    /// Whether this client has been marked pool-managed (test/introspection helper).
    #[cfg(test)]
    pub(crate) fn is_pool_managed(&self) -> bool {
        self.is_pool_managed.load(Ordering::Acquire)
    }

    /// Track raw MULTI/WATCH: `multi_active` for
    /// [`prepare_for_borrow`](Self::prepare_for_borrow)'s re-AUTH defer,
    /// `multi_seen`/`watch_seen` for the release reset. A single `MULTI` that the
    /// server rejects puts `multi_active` back after its reply (see
    /// `send_command_ungated`); `multi_seen` stays set. A `MULTI` sent in a
    /// non-atomic batch stays tracked as open even when rejected (#8281), which
    /// errs on the side of an open transaction. `send_transaction` is not
    /// tracked: redis-rs adds its MULTI/EXEC bracket at pack time, outside
    /// `cmd_iter()`, so it always closes, and the server rejects a WATCH inside it.
    /// `upper_name` is the command's `Routable::command()` bytes.
    fn track_transaction_state(&self, upper_name: &[u8]) {
        match upper_name {
            b"MULTI" => {
                self.multi_active.store(true, Ordering::Release);
                self.multi_seen.store(true, Ordering::Release);
            }
            b"WATCH" => self.watch_seen.store(true, Ordering::Release),
            // RESET also discards an open transaction.
            b"EXEC" | b"DISCARD" | b"RESET" => self.multi_active.store(false, Ordering::Release),
            _ => {}
        }
    }

    fn is_watch(cmd: &Cmd) -> bool {
        cmd.arg_idx(0)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"WATCH"))
    }

    /// Whether a WATCH in a non-atomic batch may reach a replica. A WATCH with its own
    /// route goes to that route's node; otherwise the batch-level route applies. Unlike a
    /// single command, a `Random` route is not narrowed to a primary.
    fn batch_watch_maybe_replica(
        cmd: &Cmd,
        command_route: Option<&SingleNodeRoutingInfo>,
        routing: Option<&RoutingInfo>,
    ) -> bool {
        let command_routing = command_route.cloned().map(RoutingInfo::SingleNode);
        let watch_routing = command_routing.as_ref().or(routing);
        matches!(
            watch_routing,
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
        ) || Self::classify_watch(cmd, watch_routing) == WatchTarget::MaybeReplica
    }

    /// Where a WATCH will land, from the routing the cluster client would use for it.
    fn classify_watch(cmd: &Cmd, routing: Option<&RoutingInfo>) -> WatchTarget {
        use redis::cluster_routing::SlotAddr;
        let routes = match routing.cloned().or_else(|| RoutingInfo::for_routable(cmd)) {
            Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(route))) => {
                vec![route]
            }
            Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::MultiSlot((routes, _)), _))) => {
                routes.into_iter().map(|(route, _)| route).collect()
            }
            // `Random` too: the cluster client sends a write such as WATCH to a
            // random primary.
            Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::Random | SingleNodeRoutingInfo::RandomPrimary,
            ))
            | Some(RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, _)))
            | None => return WatchTarget::AnyPrimary,
            // By address or all nodes: may include a replica.
            Some(_) => Vec::new(),
        };
        if routes.is_empty() || routes.iter().any(|r| r.slot_addr() != SlotAddr::Master) {
            WatchTarget::MaybeReplica
        } else {
            WatchTarget::Primaries(routes)
        }
    }

    /// Add a WATCH's target primaries to `watch_routes`, each with its owner's
    /// address now, so release can tell if the slot has moved since. A WATCH that
    /// may have reached a replica can't be undone (UNWATCH is primary-routed and
    /// replica picks rotate), so it marks the client `unresettable`.
    fn record_watch_routes(&self, cmd: &Cmd, routing: Option<&RoutingInfo>) {
        let routes = match Self::classify_watch(cmd, routing) {
            WatchTarget::MaybeReplica => {
                self.unresettable.store(true, Ordering::Release);
                return;
            }
            WatchTarget::Primaries(routes) => routes
                .into_iter()
                .map(|route| {
                    self.try_address_for_slot(route.slot())
                        .ok()
                        .map(|address| (route.slot(), address))
                })
                .collect::<Option<Vec<_>>>(),
            WatchTarget::AnyPrimary => None,
        };
        let mut watched = self.watch_routes.lock().unwrap_or_else(|e| e.into_inner());
        match routes {
            Some(routes) => routes
                .into_iter()
                .for_each(|(slot, owner)| watched.record(slot, owner)),
            None => watched.mark_any(),
        }
    }

    /// Flag a (S|P)SUBSCRIBE, MONITOR, RESET or `CLIENT REPLY OFF|SKIP` before
    /// dispatch (see `unresettable`).
    fn track_unresettable(&self, cmd: &Cmd) {
        // arg_idx avoids cmd.command()'s allocation on the hot path.
        let Some(name) = cmd.arg_idx(0) else {
            return;
        };
        let poisoning = [
            &b"SUBSCRIBE"[..],
            b"PSUBSCRIBE",
            b"SSUBSCRIBE",
            b"SUBSCRIBE_BLOCKING",
            b"PSUBSCRIBE_BLOCKING",
            b"SSUBSCRIBE_BLOCKING",
            b"MONITOR",
            // Deauthenticates the connection, which the reset can't undo.
            b"RESET",
        ];
        let reply_off = || {
            name.eq_ignore_ascii_case(b"CLIENT")
                && cmd
                    .arg_idx(1)
                    .is_some_and(|sub| sub.eq_ignore_ascii_case(b"REPLY"))
                && cmd.arg_idx(2).is_some_and(|mode| {
                    mode.eq_ignore_ascii_case(b"OFF") || mode.eq_ignore_ascii_case(b"SKIP")
                })
        };
        if poisoning.iter().any(|p| name.eq_ignore_ascii_case(p)) || reply_off() {
            self.unresettable.store(true, Ordering::Release);
        }
    }

    /// Flag a blocking command (or a batch holding one) that failed with a timeout
    /// or IO error: its server-side waiter may still be armed, so the next borrower
    /// would queue behind it. Same rule as the scope pool's `blocking_in_flight`.
    /// `blocking` is only evaluated on such a failure, so a batch's command scan
    /// stays off the success path.
    fn track_blocking_failure(&self, blocking: impl FnOnce() -> bool, result: &RedisResult<Value>) {
        if matches!(result, Err(e) if crate::scope::is_poisoning_error(e)) && blocking() {
            self.unresettable.store(true, Ordering::Release);
        }
    }

    /// The command index and database id of each database change in a batch, in
    /// order: a `SELECT`, or a `RESET`, which returns the connection to db 0. The
    /// index is the command's `cmd_iter()` position, which is also its reply
    /// position in the result array. A pure read; never mutates db state, and does
    /// not allocate for a batch without a database change.
    ///
    /// The batch replies are applied by
    /// [`Self::apply_batch_connection_state_changes`], which also tracks the
    /// connection state cleared by `RESET` and resyncs replica databases.
    fn batch_db_changes(&self, pipeline: &redis::Pipeline) -> Vec<(usize, u32)> {
        pipeline
            .cmd_iter()
            .enumerate()
            .filter_map(|(idx, cmd)| {
                if self.is_select_command(cmd) {
                    self.extract_database_id_from_select(cmd)
                        .ok()
                        .map(|db| (idx, db as u32))
                } else if self.is_reset_command(cmd) {
                    Some((idx, 0))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Apply each successful connection-state command from a batch in execution
    /// order. `values` are the raw replies, one per command (a transaction's are
    /// the unpacked `EXEC` array), read before `raise_on_error` conversion, so a
    /// later command error does not hide state changes the server already applied.
    ///
    /// A batch that fails as a whole (a timeout, or a reply nested deeper than the
    /// parser's limit) has no replies to read, so a `SELECT`, `RESET`, `AUTH`,
    /// `HELLO` or `CLIENT SETNAME` the server applied is not recorded (#8380). The
    /// connection then keeps the new state while replica reads, scoped connections
    /// and reconnects use the recorded one. A pooled client's release repairs only
    /// the database (`db_maybe_dirty`) and discards a client that sent `RESET`
    /// (`unresettable`); an unrecorded `AUTH`, `HELLO` or `CLIENT SETNAME` stays
    /// on it too. For a too-deep reply, redis-rs has already dropped the batch's
    /// other replies.
    async fn apply_batch_connection_state_changes(
        &mut self,
        pipeline: &redis::Pipeline,
        values: &[Value],
        db_changes: &[(usize, u32)],
    ) {
        let mut last_database = None;
        for (idx, cmd) in pipeline.cmd_iter().enumerate() {
            if !needs_post_hook(name_bytes(&CmdName::of(cmd))) {
                continue;
            }
            let Some(reply) = values.get(idx) else {
                continue;
            };
            if self.is_reset_command(cmd) && Self::batch_reset_reply_applied(reply) {
                if let Err(error) = self.handle_reset_command().await {
                    log_warn(
                        "apply_batch_connection_state_changes",
                        format!("failed to handle batch RESET: {error}"),
                    );
                }
                last_database = Some(0);
            } else if self.is_select_command(cmd)
                && matches!(reply, Value::Okay)
                && let Some((_, db)) = db_changes.iter().find(|(change_idx, _)| *change_idx == idx)
            {
                last_database = Some(*db);
            } else if self.is_hello_command(cmd) && Self::batch_hello_reply_applied(reply) {
                if let Err(error) = self.handle_hello_command(cmd).await {
                    log_warn(
                        "apply_batch_connection_state_changes",
                        format!("failed to handle batch HELLO: {error}"),
                    );
                }
            } else if self.is_auth_command(cmd) && matches!(reply, Value::Okay) {
                if let Err(error) = self.handle_auth_command(cmd).await {
                    log_warn(
                        "apply_batch_connection_state_changes",
                        format!("failed to handle batch AUTH: {error}"),
                    );
                }
            } else if self.is_client_set_name_command(cmd)
                && matches!(reply, Value::Okay)
                && let Err(error) = self.handle_client_set_name_command(cmd).await
            {
                log_warn(
                    "apply_batch_connection_state_changes",
                    format!("failed to handle batch CLIENT SETNAME: {error}"),
                );
            }
        }
        // The primary has already executed the batch. Replicas need only its
        // final database, even when it includes several successful changes.
        if let Some(db) = last_database {
            self.apply_batch_db_change(db).await;
        }
    }

    /// Record a batch `SELECT` or `RESET`'s db, mirroring the single-command
    /// `handle_select_command` so all three db trackers stay in step: the reconnect
    /// db (through the standalone or cluster client), the OTel `db_namespace`, and
    /// `current_database` (read by scope connections).
    ///
    /// A standalone batch ran the change on the primary only. The standalone
    /// client records it without the `internal_client` write lock and selects the
    /// db on its replicas in the background, so this never waits on a replica.
    async fn apply_batch_db_change(&mut self, db: u32) {
        let update_result = match self.get_or_initialize_client().await {
            Ok(ClientWrapper::Standalone(client)) => {
                client.update_database_after_batch_db_change(db as i64, self.request_timeout);
                Ok(())
            }
            Ok(_) => self.update_stored_database_id(db as i64).await,
            Err(e) => Err(e),
        };
        if let Err(e) = update_result {
            log_warn(
                "apply_batch_db_change",
                format!("failed to update reconnect database to {db}: {e}"),
            );
        }
        Arc::make_mut(&mut self.otel_metadata).db_namespace = db.to_string();
        self.shared.current_database.store(db, Ordering::Release);
    }

    fn batch_reset_reply_applied(reply: &Value) -> bool {
        matches!(reply, Value::SimpleString(value) if value == "RESET")
    }

    fn batch_hello_reply_applied(reply: &Value) -> bool {
        matches!(reply, Value::Map(_) | Value::Array(_))
    }

    /// Whether any node answered QUEUED, in a reply from `ResponsePolicy::Special`:
    /// a map of node address to reply (a single reply is checked as is).
    fn queued_on_any_node(reply: &Value) -> bool {
        let queued =
            |value: &Value| matches!(value, Value::SimpleString(status) if status == "QUEUED");
        match reply {
            Value::Map(replies) => replies.iter().any(|(_, value)| queued(value)),
            other => queued(other),
        }
    }

    /// Reconcile per-borrow IAM authentication on the first command after a borrow.
    ///
    /// Borrow-side sibling of [`reset_connection_state`](Self::reset_connection_state),
    /// which reconciles per-borrow *state* (db/MULTI) on release. Here we reconcile
    /// per-borrow *auth*: if the IAM token rotated while this pool-managed client sat
    /// idle, its live connection still holds the old (possibly expired) token — the
    /// background refresh only updates the manager's token cache, which reconnect
    /// reads — so we re-AUTH the live connection with the
    /// current token. Invoked from `send_command`
    /// so it runs on the client's own runtime and is awaited (never blocking an async
    /// caller's event loop), before the command dispatches — so no command runs on a
    /// stale-auth connection, matching how the scope path re-auths at command time.
    ///
    /// The gate is a zero-cost generation compare; the AUTH round-trip runs only
    /// when a rotation is pending. Non-IAM (password) clients are a no-op. An `Err`
    /// means the connection could not be re-authenticated and the command fails
    /// rather than running on a stale-auth connection. That includes a re-AUTH a
    /// node answers QUEUED, in a transaction the client didn't know was open: it
    /// hasn't run, and if EXEC commits, its reply includes the AUTH's.
    ///
    /// Concurrency: all clones share one `ClientShared`, and the FFI dispatches
    /// parallel commands on separate tasks, so several commands can enter here at
    /// once after a rotation. The AUTH is serialized by `iam_reconcile_lock`: the
    /// first command to take the lock re-AUTHs; every command that then acquires it
    /// re-reads the generation and — seeing it already advanced — skips. So no
    /// command dispatches on the old-token connection while an AUTH is in flight,
    /// which a bare check-then-set flag could not guarantee.
    pub async fn prepare_for_borrow(&mut self) -> RedisResult<()> {
        let Some(iam_manager) = self.iam_token_manager.clone() else {
            return Ok(());
        };
        // Fast path: no rotation pending — the common case, no lock taken.
        if iam_manager.token_generation() == self.last_iam_generation.load(Ordering::Acquire) {
            return Ok(());
        }

        // Defer while a raw MULTI is open: an AUTH sent mid-transaction is queued
        // into the MULTI (read back as +QUEUED, corrupting EXEC) or dropped by
        // DISCARD, and advancing the bookmark then would mark a connection re-authed
        // that never was. Retry on the next command after EXEC/DISCARD clears it.
        //
        // `multi_active` is tracked pre-dispatch (like the scope path's
        // `update_state_for_command`), so it assumes sequential use within a borrow:
        // it reflects intended transaction state, except that a MULTI the server
        // rejects puts it back afterwards (`send_command_ungated`; not a cluster
        // MULTI sent to several nodes). Neither a MULTI in a batch nor the scope
        // path puts it back yet (#8281). A borrower that fires commands
        // concurrently on one borrowed client, or whose EXEC or DISCARD fails
        // without a server reply (a timeout), can momentarily desync the flag —
        // both self-heal on release.
        if self.multi_active.load(Ordering::Acquire) {
            return Ok(());
        }

        // Serialize the AUTH (see the Concurrency note above): hold the lock across
        // the re-check and the round-trip.
        let lock = self.iam_reconcile_lock.clone();
        let _reconcile_guard = lock.lock().await;

        // A prior holder may have re-AUTHed while we waited, or found its AUTH
        // queued in a transaction (below); either way, nothing to do now.
        let current_generation = iam_manager.token_generation();
        if current_generation == self.last_iam_generation.load(Ordering::Acquire)
            || self.multi_active.load(Ordering::Acquire)
        {
            return Ok(());
        }

        let current_token = iam_manager.get_token().await;
        if current_token.is_empty() {
            return Err(RedisError::from((
                ErrorKind::ClientError,
                "IAM token not available",
            )));
        }

        // Keep the stored password in step with the live session, as
        // `update_connection_password(.., true)` does; IAM reconnect itself re-reads
        // the manager's cache, so this is not what protects the reconnect path.
        self.update_connection_password(Some(current_token.clone()), false)
            .await?;

        // `AuthenticationFailed` is never emitted by the server, so it lets the
        // borrower tell a stale-token failure from a command's own auth error (same
        // contract as the scope path). Local admission refusals are exempt because
        // `AuthenticationFailed` maps to `RetryMethod::Reconnect`, which would
        // misreport them to bindings as a disconnect. Kept out of
        // `send_immediate_auth` so `UpdateConnectionPassword` keeps its own kinds.
        // Every node's reply, not the last one: a transaction is open on one node,
        // and its QUEUED would hide behind the others' OK.
        let reply = self
            .send_immediate_auth(Some(current_token), ResponsePolicy::Special)
            .await
            .map_err(|e| match e.kind() {
                ErrorKind::CircuitBreakerOpen | ErrorKind::ClientError => e,
                _ => RedisError::from((
                    ErrorKind::AuthenticationFailed,
                    "IAM borrow re-authentication failed",
                    e.to_string(),
                )),
            })?;
        // A transaction the client doesn't track (a DISCARD the server rejected
        // clears `multi_active` but leaves it open) queues the AUTH instead of
        // running it. Keep the bookmark, so the connection is re-authenticated
        // later. Mark the transaction open, so borrows defer until EXEC or DISCARD
        // instead of queuing more AUTHs into it, and seen, so the release reset
        // sends DISCARD.
        if Self::queued_on_any_node(&reply) {
            self.multi_active.store(true, Ordering::Release);
            self.multi_seen.store(true, Ordering::Release);
            return Err(RedisError::from((
                ErrorKind::ClientError,
                "IAM borrow re-authentication was queued in an open transaction; the command was not sent",
                QUEUED_REAUTH_DETAIL.to_string(),
            )));
        }

        if let Some(iam_manager) = &self.iam_token_manager {
            iam_manager.clear_token_changed();
        }
        self.last_iam_generation
            .store(current_generation, Ordering::Release);
        Ok(())
    }

    /// Check if compression is enabled for this client
    ///
    /// # Returns
    /// * `true` if compression is enabled and configured
    /// * `false` if compression is disabled or not configured
    pub fn is_compression_enabled(&self) -> bool {
        self.compression_manager
            .as_ref()
            .map(|manager| manager.is_enabled())
            .unwrap_or(false)
    }

    /// Returns the initial connection address (the socket path for a Unix domain
    /// socket), used as the default OTel `server.address` span attribute.
    pub fn server_address(&self) -> &str {
        &self.otel_metadata.server_address
    }

    /// Returns the initial connection port, used as the default OTel `server.port`
    /// span attribute. `None` for a Unix domain socket, which has no port.
    pub fn server_port(&self) -> Option<u16> {
        self.otel_metadata.server_port
    }

    pub fn db_namespace(&self) -> &str {
        &self.otel_metadata.db_namespace
    }
}

pub trait GlideClientForTests {
    fn send_command<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        routing: Option<RoutingInfo>,
    ) -> redis::RedisFuture<'a, redis::Value>;
}

impl GlideClientForTests for Client {
    fn send_command<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        routing: Option<RoutingInfo>,
    ) -> redis::RedisFuture<'a, redis::Value> {
        Box::pin(Client::send_command(self, cmd, routing))
    }
}

impl GlideClientForTests for StandaloneClient {
    fn send_command<'a>(
        &'a mut self,
        cmd: &'a mut Cmd,
        _routing: Option<RoutingInfo>,
    ) -> redis::RedisFuture<'a, redis::Value> {
        self.send_command(cmd).boxed()
    }
}

// This is used for pubsub tests
impl GlideClientForTests for ClusterConnection<GlideConnection> {
    fn send_command<'a>(
        &'a mut self,
        cmd: &'a mut redis::Cmd,
        routing: Option<RoutingInfo>,
    ) -> redis::RedisFuture<'a, Value> {
        let final_routing =
            routing.unwrap_or(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random));

        async move { self.route_command(cmd, final_routing).await }.boxed()
    }
}

impl Client {
    /// Create a Client wrapping an existing internal_client Arc and synchronizer.
    /// Used in tests to build a Client that shares state with an existing connection.
    #[cfg(feature = "test-util")]
    pub fn new_for_test(
        internal_client: Arc<RwLock<ClientWrapper>>,
        pubsub_synchronizer: Arc<dyn PubSubSynchronizer>,
    ) -> Self {
        use crate::client::types::OTelMetadata;
        Client {
            shared: Arc::new(ClientShared {
                internal_client,
                request_timeout: Duration::from_millis(1000),
                inflight_requests_allowed: Arc::new(AtomicIsize::new(1000)),
                inflight_requests_limit: 1000,
                inflight_log_interval: 100,
                compression_manager: None,
                pubsub_synchronizer,
                client_side_cache: None,
                server_assisted_cache: false,
                latency_tracker: Arc::new(crate::timeout_watchdog::LatencyTracker::new(64)),
                circuit_breaker: None,
                current_database: Arc::new(AtomicU32::new(0)),
                db_maybe_dirty: Arc::new(AtomicBool::new(false)),
                unresettable: Arc::new(AtomicBool::new(false)),
                multi_seen: Arc::new(AtomicBool::new(false)),
                watch_seen: Arc::new(AtomicBool::new(false)),
                watch_routes: Arc::new(std::sync::Mutex::new(Default::default())),
                last_iam_generation: Arc::new(AtomicU64::new(0)),
                is_pool_managed: Arc::new(AtomicBool::new(false)),
                pool_discarded: Arc::new(AtomicBool::new(false)),
                iam_reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
                multi_active: Arc::new(AtomicBool::new(false)),
                is_cluster: false,
                killed: AtomicBool::new(false),
                unfinished_requests: AtomicUsize::new(0),
                no_unfinished_requests: Notify::new(),
                lazy_connect_failures: AtomicU64::new(0),
                read_only: false,
                search_coordinator: false,
                cert_material: Arc::default(),
                address_resolver: None,
                configures_cert_material: false,
                #[cfg(feature = "rdma")]
                rdma_fabric: None,
                #[cfg(feature = "rdma")]
                rdma_regions: Default::default(),
                credentials: credentials::CredentialsHandle::new(
                    credentials::PasswordCredentials::default(),
                ),
            }),
            iam_token_manager: None,
            otel_metadata: Arc::new(OTelMetadata {
                server_address: "localhost".to_string(),
                server_port: Some(6379),
                db_namespace: "0".to_string(),
            }),
        }
    }
}

/// Creates a no-connection (lazy) [`Client`] suitable for unit tests that need a
/// `GlideClient` value but do not issue any real network commands.
///
/// The client uses `lazy_connect = true` so no TCP connection is attempted at
/// construction time.  It **must not** be used to send actual Valkey commands.
#[cfg(test)]
pub fn create_test_glide_client() -> Client {
    use crate::client::types::{NodeAddress, OTelMetadata};
    use crate::pubsub::create_pubsub_synchronizer;
    use std::sync::atomic::AtomicIsize;
    use std::sync::atomic::AtomicU32;
    use tokio::sync::RwLock;

    let config = ConnectionRequest {
        database_id: 0,
        cluster_mode_enabled: false,
        addresses: vec![NodeAddress {
            host: "127.0.0.1".to_string(),
            port: 6379,
            unix_socket_path: None,
        }],
        lazy_connect: true,
        ..Default::default()
    };

    let lazy_client = LazyClient {
        config,
        push_sender: None,
        last_failure: None,
        last_error: None,
    };

    // A throwaway runtime just to create the pubsub synchronizer.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime for test client");
    let pubsub_synchronizer = rt.block_on(create_pubsub_synchronizer(
        None,
        None,
        false,
        std::sync::Weak::new(),
        None,
        Duration::from_millis(250),
    ));

    Client {
        shared: Arc::new(ClientShared {
            internal_client: Arc::new(RwLock::new(ClientWrapper::Lazy(Box::new(lazy_client)))),
            request_timeout: Duration::from_millis(250),
            inflight_requests_allowed: Arc::new(AtomicIsize::new(1000)),
            inflight_requests_limit: 1000,
            inflight_log_interval: 100,
            compression_manager: None,
            pubsub_synchronizer,
            client_side_cache: None,
            server_assisted_cache: false,
            latency_tracker: Arc::new(crate::timeout_watchdog::LatencyTracker::new(64)),
            circuit_breaker: None,
            current_database: Arc::new(AtomicU32::new(0)),
            db_maybe_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            unresettable: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            multi_seen: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            watch_seen: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            watch_routes: Arc::new(std::sync::Mutex::new(Default::default())),
            last_iam_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            is_pool_managed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pool_discarded: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            iam_reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            multi_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            is_cluster: false,
            killed: AtomicBool::new(false),
            unfinished_requests: AtomicUsize::new(0),
            no_unfinished_requests: Notify::new(),
            lazy_connect_failures: AtomicU64::new(0),
            read_only: false,
            search_coordinator: false,
            cert_material: Arc::default(),
            address_resolver: None,
            configures_cert_material: false,
            #[cfg(feature = "rdma")]
            rdma_fabric: None,
            #[cfg(feature = "rdma")]
            rdma_regions: Default::default(),
            credentials: credentials::CredentialsHandle::new(
                credentials::PasswordCredentials::default(),
            ),
        }),
        iam_token_manager: None,
        otel_metadata: Arc::new(OTelMetadata {
            server_address: "127.0.0.1".to_string(),
            server_port: Some(6379),
            db_namespace: "0".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use redis::Cmd;

    #[test]
    fn test_combine_root_certs_rejects_empty_entry() {
        let err = super::combine_root_certs(&[b"cert".to_vec(), Vec::new()]).unwrap_err();
        assert_eq!(err.kind(), redis::ErrorKind::InvalidClientConfig);
    }

    /// A command's reply can land after the pool discarded its client and
    /// swapped in the placeholder; its bookkeeping must not panic.
    #[test]
    fn bookkeeping_after_discard_does_not_panic() {
        let client = super::create_test_glide_client();
        client.mark_pool_discarded();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            client.update_stored_database_id(3).await.unwrap();
            client
                .update_stored_client_name(Some("n".into()))
                .await
                .unwrap();
        });
    }

    use crate::client::types::{
        ConnectionRequest, ConnectionRetryStrategy, NodeAddress, OTelMetadata, ReadFrom, TlsMode,
    };
    use crate::client::{
        BLOCKING_CMD_TIMEOUT_EXTENSION, ClientShared, RequestTimeoutOption, TimeUnit,
        get_request_timeout, is_blocking_command, is_blocking_command_name,
        partial_results_failure, partial_results_margin,
    };

    use super::{
        AddressResolver, Client, ClientWrapper, ConnectionError, LazyClient, credentials,
        get_connection_info, get_timeout_from_cmd_arg, sanitized_request_string,
        validate_effective_lib_name, validate_effective_lib_ver, validate_unix_socket_addresses,
    };
    use crate::errors::{RequestErrorType, error_type};
    use std::sync::{Arc, Weak};

    #[test]
    fn test_validate_effective_lib_name_accepts_supported_values() {
        for lib_name in [
            "!",
            "~",
            "GlideRust",
            "client!#$%&'*+,-./:;<=>?@[\\]^_`{|}~",
            "GlideJava(framework:1.2)",
        ] {
            assert_eq!(
                validate_effective_lib_name(lib_name),
                Ok(()),
                "{lib_name:?}"
            );
        }
    }

    #[test]
    fn test_get_connection_info_trims_ipv6_brackets() {
        use crate::client::types::NodeAddress;
        use redis::ConnectionAddr;

        for (configured, expected_host) in [
            ("[::1]", "::1"),
            ("::1", "::1"),
            ("127.0.0.1", "127.0.0.1"),
            ("example.com", "example.com"),
        ] {
            let address = NodeAddress {
                host: configured.to_string(),
                port: 6379,
                unix_socket_path: None,
            };
            let info = get_connection_info(
                &address,
                super::TlsMode::NoTls,
                redis::RedisConnectionInfo::default(),
                None,
                None,
            );
            match info.addr {
                ConnectionAddr::Tcp(host, port) => {
                    assert_eq!(host, expected_host, "host for {configured:?}");
                    assert_eq!(port, 6379);
                }
                other => panic!("expected Tcp addr, got {other:?}"),
            }
        }
    }

    fn unix_address(path: &str) -> NodeAddress {
        NodeAddress {
            host: String::new(),
            port: 0,
            unix_socket_path: Some(std::path::PathBuf::from(path)),
        }
    }

    #[test]
    fn test_get_connection_info_unix_socket_bypasses_resolver() {
        #[derive(Debug)]
        struct PanickingResolver;
        impl AddressResolver for PanickingResolver {
            fn resolve(&self, _host: &str, _port: u16) -> (String, u16) {
                panic!("the address resolver must not be called for a Unix socket address");
            }
        }

        let resolver: Arc<dyn AddressResolver> = Arc::new(PanickingResolver);
        let info = get_connection_info(
            &unix_address("/tmp/valkey.sock"),
            TlsMode::NoTls,
            redis::RedisConnectionInfo::default(),
            None,
            Some(&resolver),
        );
        assert_eq!(
            info.addr,
            redis::ConnectionAddr::Unix(std::path::PathBuf::from("/tmp/valkey.sock"))
        );
    }

    #[cfg(unix)]
    fn tcp_address() -> NodeAddress {
        NodeAddress {
            host: "10.0.0.1".to_string(),
            port: 6380,
            unix_socket_path: None,
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_validate_unix_socket_addresses_rejects_socket_on_windows() {
        let request = ConnectionRequest {
            addresses: vec![unix_address("/tmp/valkey.sock")],
            ..Default::default()
        };
        assert_eq!(
            validate_unix_socket_addresses(&request),
            Err("Unix domain sockets are not supported on this platform".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_unix_socket_addresses_accepts_supported_requests() {
        for (name, request) in [
            (
                "tcp only",
                ConnectionRequest {
                    addresses: vec![tcp_address()],
                    cluster_mode_enabled: true,
                    tls_mode: Some(TlsMode::SecureTls),
                    ..Default::default()
                },
            ),
            (
                "single socket",
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/valkey.sock")],
                    ..Default::default()
                },
            ),
            (
                "several sockets, static discovery",
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/a.sock"), unix_address("/tmp/b.sock")],
                    node_discovery_mode: crate::client::NodeDiscoveryMode::Static,
                    tls_mode: Some(TlsMode::NoTls),
                    ..Default::default()
                },
            ),
        ] {
            assert_eq!(validate_unix_socket_addresses(&request), Ok(()), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_unix_socket_addresses_rejects_unsupported_requests() {
        let unix_with_host = NodeAddress {
            host: "localhost".to_string(),
            ..unix_address("/tmp/valkey.sock")
        };
        let unix_with_port = NodeAddress {
            port: 6379,
            ..unix_address("/tmp/valkey.sock")
        };
        let too_long = format!("/tmp/{}.sock", "a".repeat(200));
        for (request, expected) in [
            (
                ConnectionRequest {
                    addresses: vec![tcp_address(), unix_address("/tmp/valkey.sock")],
                    cluster_mode_enabled: true,
                    ..Default::default()
                },
                "not supported in cluster mode",
            ),
            (
                ConnectionRequest {
                    addresses: vec![tcp_address(), unix_address("/tmp/valkey.sock")],
                    ..Default::default()
                },
                "cannot be combined with TCP addresses",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/valkey.sock"), tcp_address()],
                    ..Default::default()
                },
                "cannot be combined with TCP addresses",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/valkey.sock")],
                    node_discovery_mode: crate::client::NodeDiscoveryMode::DiscoverAll,
                    ..Default::default()
                },
                "DiscoverAll node discovery is not supported",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/a.sock"), unix_address("/tmp/b.sock")],
                    tls_mode: Some(TlsMode::SecureTls),
                    ..Default::default()
                },
                "TLS is not supported",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/valkey.sock")],
                    tls_mode: Some(TlsMode::InsecureTls),
                    ..Default::default()
                },
                "TLS is not supported",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/a.sock"), unix_address("")],
                    ..Default::default()
                },
                "must be absolute",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("run/valkey.sock")],
                    ..Default::default()
                },
                "must be absolute",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address("/tmp/val\0key.sock")],
                    ..Default::default()
                },
                "Invalid Unix domain socket path",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_address(&too_long)],
                    ..Default::default()
                },
                "Invalid Unix domain socket path",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_with_host],
                    ..Default::default()
                },
                "must not also set a host or port",
            ),
            (
                ConnectionRequest {
                    addresses: vec![unix_with_port],
                    ..Default::default()
                },
                "must not also set a host or port",
            ),
        ] {
            let error = validate_unix_socket_addresses(&request).expect_err(&format!(
                "expected `{expected}` for {:?}",
                request.addresses
            ));
            assert!(
                error.contains(expected),
                "expected `{expected}`, got `{error}`"
            );
            // Error text crosses the FFI as a C string, so it must never carry a raw NUL.
            assert!(!error.contains('\0'), "raw NUL in `{error:?}`");
        }
    }

    #[test]
    fn test_sanitized_request_string_shows_unix_socket_path() {
        let request = ConnectionRequest {
            addresses: vec![
                unix_address("/tmp/valkey.sock"),
                NodeAddress {
                    host: "10.0.0.1".to_string(),
                    port: 6380,
                    unix_socket_path: None,
                },
            ],
            ..Default::default()
        };
        let sanitized = sanitized_request_string(&request);
        assert!(
            sanitized.contains("Addresses: unix:/tmp/valkey.sock, 10.0.0.1:6380"),
            "{sanitized}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_otel_metadata_reports_unix_socket_path_without_port() {
        let request = ConnectionRequest {
            addresses: vec![unix_address("/tmp/valkey.sock")],
            lazy_connect: true,
            ..Default::default()
        };
        let client = Client::new(request, None)
            .await
            .expect("lazy client construction does not touch the network");
        assert_eq!(client.server_address(), "/tmp/valkey.sock");
        assert_eq!(client.server_port(), None);
    }

    #[tokio::test]
    async fn test_otel_metadata_reports_tcp_host_and_default_port() {
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 0,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            ..Default::default()
        };
        let client = Client::new(request, None)
            .await
            .expect("lazy client construction does not touch the network");
        assert_eq!(client.server_address(), "127.0.0.1");
        assert_eq!(client.server_port(), Some(6379));
    }

    #[test]
    fn test_validate_effective_lib_name_rejects_invalid_values() {
        for lib_name in [
            "",
            "Glide Rust",
            "Glide\tRust",
            "Glide\nRust",
            "Glide\u{7f}Rust",
            "GlidéRust",
            "GlideRust(",
            "GlideRust)",
            ")GlideRust(",
            "GlideRust((tag))",
            "GlideRust(tag)(second)",
            "GlideRust(tag)suffix",
            "(tag)",
            "GlideRust()",
        ] {
            assert!(
                validate_effective_lib_name(lib_name).is_err(),
                "{lib_name:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn test_new_rejects_invalid_lib_name_before_lazy_client_creation() {
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            lib_name: Some("invalid name".to_string()),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("invalid library name should fail client creation"),
            Err(error) => error,
        };

        assert!(matches!(error, ConnectionError::Configuration(_)));
        assert!(error.to_string().contains("library name"));
    }

    /// Builds the lazy request a binding sends, so creation never touches the network.
    #[cfg(feature = "proto")]
    fn lazy_request_with_read_from(
        read_from: crate::connection_request::ReadFrom,
        client_az: &str,
    ) -> ConnectionRequest {
        let mut request = crate::connection_request::ConnectionRequest::new();
        request
            .addresses
            .push(crate::connection_request::NodeAddress {
                host: "127.0.0.1".into(),
                port: 1,
                ..Default::default()
            });
        request.lazy_connect = true;
        request.read_from = read_from.into();
        request.client_az = client_az.into();
        request.into()
    }

    #[rstest::rstest]
    #[tokio::test]
    #[cfg(feature = "proto")]
    async fn test_new_falls_back_to_prefer_replica_without_client_az(
        #[values(
            crate::connection_request::ReadFrom::AZAffinity,
            crate::connection_request::ReadFrom::AZAffinityReplicasAndPrimary,
            crate::connection_request::ReadFrom::AZAffinityAllNodes
        )]
        read_from: crate::connection_request::ReadFrom,
        #[values("", " \t\n ")] client_az: &str,
    ) {
        let client = Client::new(lazy_request_with_read_from(read_from, client_az), None)
            .await
            .expect("the strategy falls back instead of failing");

        let ClientWrapper::Lazy(lazy) = &*client.internal_client.read().await else {
            panic!("a lazy client keeps its configuration until the first command");
        };
        assert_eq!(lazy.config.read_from, Some(ReadFrom::PreferReplica));
    }

    #[tokio::test]
    async fn test_new_reports_invalid_compression_outside_is_configuration() {
        use crate::compression::{CompressionBackendType, CompressionConfig};

        let mut compression_config = CompressionConfig::new(CompressionBackendType::Zstd);
        compression_config.enabled = true;
        compression_config.compression_level = Some(100);
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            compression_config: Some(compression_config),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("invalid compression level should fail client creation"),
            Err(error) => error,
        };

        // Wrappers raise this one as before 2.6, so it must stay out of is_configuration.
        assert!(
            matches!(error, ConnectionError::CompressionConfiguration(_)),
            "{error:?}"
        );
        assert!(!error.is_configuration());
        assert!(
            error
                .to_string()
                .starts_with("configuration error: Failed to create compression manager"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_new_rejects_rdma_combined_with_compression() {
        use crate::compression::{CompressionBackendType, CompressionConfig};
        use crate::rdma::{IncompatibleSetting, RdmaSetting, RdmaUnavailable};

        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            rdma: RdmaSetting::Rejected(RdmaUnavailable::NotCompiledIn),
            compression_config: Some(CompressionConfig::new(CompressionBackendType::Zstd)),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("RDMA with compression should fail client creation"),
            Err(error) => error,
        };

        assert!(
            matches!(
                error,
                ConnectionError::Rdma(RdmaUnavailable::IncompatibleSetting(
                    IncompatibleSetting::Compression
                ))
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_new_allows_rdma_with_compression_configured_but_disabled() {
        use crate::compression::{CompressionBackendType, CompressionConfig};
        use crate::rdma::{RdmaSetting, RdmaUnavailable};

        let mut compression = CompressionConfig::new(CompressionBackendType::Zstd);
        compression.enabled = false;

        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            rdma: RdmaSetting::Rejected(RdmaUnavailable::NotCompiledIn),
            compression_config: Some(compression),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("RDMA is still unavailable in this build"),
            Err(error) => error,
        };

        assert!(
            matches!(error, ConnectionError::Rdma(RdmaUnavailable::NotCompiledIn)),
            "disabled compression must not be reported as a conflict: {error:?}"
        );
    }

    #[tokio::test]
    async fn test_new_rejects_rdma_combined_with_lazy_connect() {
        use crate::rdma::{IncompatibleSetting, RdmaSetting, RdmaUnavailable};

        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            rdma: RdmaSetting::Rejected(RdmaUnavailable::NotCompiledIn),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("RDMA with lazy_connect should fail client creation"),
            Err(error) => error,
        };

        assert!(
            matches!(
                error,
                ConnectionError::Rdma(RdmaUnavailable::IncompatibleSetting(
                    IncompatibleSetting::LazyConnect
                ))
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_new_rejects_rdma_combined_with_static_node_discovery() {
        use crate::rdma::{IncompatibleSetting, RdmaSetting, RdmaUnavailable};

        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            node_discovery_mode: crate::client::NodeDiscoveryMode::Static,
            rdma: RdmaSetting::Rejected(RdmaUnavailable::NotCompiledIn),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("RDMA with static node discovery should fail client creation"),
            Err(error) => error,
        };

        assert!(
            matches!(
                error,
                ConnectionError::Rdma(RdmaUnavailable::IncompatibleSetting(
                    IncompatibleSetting::StaticDiscovery
                ))
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_new_rejects_rdma_combined_with_read_only() {
        use crate::rdma::{IncompatibleSetting, RdmaSetting, RdmaUnavailable};

        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: false,
            read_only: true,
            rdma: RdmaSetting::Rejected(RdmaUnavailable::NotCompiledIn),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("RDMA with read-only mode should fail client creation"),
            Err(error) => error,
        };

        assert!(
            matches!(
                error,
                ConnectionError::Rdma(RdmaUnavailable::IncompatibleSetting(
                    IncompatibleSetting::ReadOnly
                ))
            ),
            "{error:?}"
        );
    }

    #[test]
    fn test_validate_effective_lib_ver_accepts_supported_values() {
        for lib_ver in ["unknown", "0.2.0", "1.2.3-rc.1+build.5", "255.255.255"] {
            assert_eq!(validate_effective_lib_ver(lib_ver), Ok(()), "{lib_ver:?}");
        }
    }

    #[test]
    fn test_validate_effective_lib_ver_rejects_invalid_values() {
        for lib_ver in [
            "",
            "1.2.3 ",
            "1.2 3",
            "1.2\t3",
            "1.2\n3",
            "1.2\u{7f}3",
            "1.2.é",
        ] {
            assert!(
                validate_effective_lib_ver(lib_ver).is_err(),
                "{lib_ver:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn test_new_rejects_invalid_lib_ver_before_lazy_client_creation() {
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            lib_ver: Some("bad version".to_string()),
            ..Default::default()
        };

        let error = match Client::new(request, None).await {
            Ok(_) => panic!("invalid library version should fail client creation"),
            Err(error) => error,
        };

        assert!(matches!(error, ConnectionError::Configuration(_)));
        assert!(error.to_string().contains("library version"));
    }

    #[tokio::test]
    async fn test_new_rejects_jitter_above_max_before_client_creation() {
        for cluster_mode_enabled in [false, true] {
            for lazy_connect in [true, false] {
                let request = ConnectionRequest {
                    addresses: vec![NodeAddress {
                        host: "127.0.0.1".to_string(),
                        port: 1,
                        unix_socket_path: None,
                    }],
                    cluster_mode_enabled,
                    lazy_connect,
                    connection_retry_strategy: Some(ConnectionRetryStrategy {
                        exponent_base: 2,
                        factor: 100,
                        number_of_retries: 3,
                        jitter_percent: Some(101),
                    }),
                    ..Default::default()
                };

                let error = match Client::new(request, None).await {
                    Ok(_) => panic!(
                        "jitter 101 should fail client creation (cluster: {cluster_mode_enabled}, lazy: {lazy_connect})"
                    ),
                    Err(error) => error,
                };

                assert!(
                    matches!(error, ConnectionError::Configuration(_)),
                    "unexpected error (cluster: {cluster_mode_enabled}, lazy: {lazy_connect}): {error:?}"
                );
                let message = error.to_string();
                assert!(
                    message.contains(
                        "invalid reconnect strategy: jitter_percent must be between 0 and 100, got 101"
                    ),
                    "{message}"
                );
                assert!(!message.contains("InvalidClientConfig"), "{message}");
            }
        }
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_correct_duration_int() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key1").arg("key2").arg("5");
        let result = get_timeout_from_cmd_arg(&cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds);
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            RequestTimeoutOption::BlockingCommand(Duration::from_secs_f64(
                5.0 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_correct_duration_float() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key1").arg("key2").arg(0.5);
        let result = get_timeout_from_cmd_arg(&cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds);
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            RequestTimeoutOption::BlockingCommand(Duration::from_secs_f64(
                0.5 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_correct_duration_milliseconds() {
        let mut cmd = Cmd::new();
        cmd.arg("XREAD").arg("BLOCK").arg("500").arg("key");
        let result = get_timeout_from_cmd_arg(&cmd, 2, TimeUnit::Milliseconds);
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            RequestTimeoutOption::BlockingCommand(Duration::from_secs_f64(
                0.5 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_err_when_timeout_isnt_passed() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key1").arg("key2").arg("key3");
        let result = get_timeout_from_cmd_arg(&cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds);
        assert!(result.is_err());
        let err = result.unwrap_err();
        println!("{err:?}");
        assert!(err.to_string().to_lowercase().contains("index"), "{err}");
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_err_when_timeout_is_larger_than_u32_max() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP")
            .arg("key1")
            .arg("key2")
            .arg(u32::MAX as u64 + 1);
        let result = get_timeout_from_cmd_arg(&cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds);
        assert!(result.is_err());
        let err = result.unwrap_err();
        println!("{err:?}");
        assert!(err.to_string().to_lowercase().contains("u32"), "{err}");
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_err_when_timeout_is_negative() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key1").arg("key2").arg(-1);
        let result = get_timeout_from_cmd_arg(&cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().to_lowercase().contains("negative"), "{err}");
    }

    #[test]
    fn test_get_timeout_from_cmd_returns_no_timeout_when_zero_is_passed() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key1").arg("key2").arg(0);
        let result = get_timeout_from_cmd_arg(&cmd, cmd.args_iter().len() - 1, TimeUnit::Seconds);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), RequestTimeoutOption::NoTimeout,);
    }

    #[test]
    fn test_partial_results_margin_is_a_tenth_of_the_timeout_from_2ms_to_100ms() {
        assert_eq!(
            partial_results_margin(Duration::from_millis(250)),
            Duration::from_millis(25)
        );
        // At least 2 ms, but at most a quarter of the timeout.
        assert_eq!(
            partial_results_margin(Duration::from_millis(10)),
            Duration::from_millis(2)
        );
        assert_eq!(
            partial_results_margin(Duration::from_millis(5)),
            Duration::from_micros(1250)
        );
        assert_eq!(
            partial_results_margin(Duration::from_secs(5)),
            Duration::from_millis(100)
        );
        assert_eq!(partial_results_margin(Duration::ZERO), Duration::ZERO);
    }

    /// A node's entry in a partial result.
    fn node_entry(value: redis::Value) -> (redis::Value, redis::Value) {
        (redis::Value::BulkString(b"a:1".to_vec().into()), value)
    }

    /// A node's entry for `error`, held as partial results hold it.
    fn failed_entry(error: redis::RedisError) -> (redis::Value, redis::Value) {
        node_entry(redis::Value::ServerError(
            redis::ServerError::from_error_keeping_kind(error),
        ))
    }

    fn timeout_entry() -> (redis::Value, redis::Value) {
        failed_entry(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
    }

    /// A node's entry for the error reply `wire`.
    fn reply_entry(wire: &[u8]) -> (redis::Value, redis::Value) {
        node_entry(redis::parse_redis_value(wire).unwrap())
    }

    #[test]
    fn test_partial_results_failure_stands_for_the_plain_error_when_no_node_answered() {
        let reply = || node_entry(redis::Value::BulkString(b"# Server".to_vec().into()));
        let timeout = timeout_entry;
        let failed = failed_entry;
        let denied = || reply_entry(b"-NOPERM no permissions\r\n");

        // Every node timed out: a timeout for the metric and for the breaker.
        let (timed_out, failure) = partial_results_failure(&[timeout(), timeout()]);
        assert!(timed_out);
        assert!(failure.unwrap().is_timeout());

        // A node answered: the metric still sees the timeout, the breaker a success.
        let (timed_out, failure) = partial_results_failure(&[reply(), timeout()]);
        assert!(timed_out);
        assert!(failure.is_none());

        // A connection error counts before a timeout, with its kind.
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset).into();
        let (_, failure) = partial_results_failure(&[timeout(), failed(reset), denied()]);
        assert_eq!(failure.unwrap().kind(), redis::ErrorKind::IoError);
        let lost = (redis::ErrorKind::FatalReceiveError, "lost").into();
        let (_, failure) = partial_results_failure(&[denied(), failed(lost)]);
        assert_eq!(failure.unwrap().kind(), redis::ErrorKind::FatalReceiveError);

        // Error replies do not count, as for the plain call.
        let (timed_out, failure) = partial_results_failure(&[denied(), denied()]);
        assert!(!timed_out);
        assert!(failure.is_none());
    }

    #[test]
    fn test_partial_results_failure_counts_a_timeout_only_when_no_other_node_failed() {
        // The plain call fails first with the error reply, which is not counted.
        let denied = reply_entry(b"-NOPERM no permissions\r\n");
        let (timed_out, failure) = partial_results_failure(&[denied, timeout_entry()]);
        assert!(timed_out);
        assert!(failure.is_none());

        // The plain call leaves out a node with no connection and times out.
        let unconnected = failed_entry(
            (
                redis::ErrorKind::ConnectionNotFoundForRoute,
                "Connection not found",
            )
                .into(),
        );
        let (_, failure) = partial_results_failure(&[unconnected, timeout_entry()]);
        assert!(failure.unwrap().is_timeout());
    }

    #[test]
    fn test_partial_results_failure_does_not_count_a_reply_coded_like_a_connection_error() {
        // A script can reply with any error code.
        let forged = || reply_entry(b"-IoError not really\r\n");
        let (_, failure) = partial_results_failure(&[forged(), forged()]);
        assert!(failure.is_none());
    }

    #[test]
    fn test_partial_results_node_lost_mid_reply_is_a_disconnect_like_the_plain_call() {
        // What a node's connection raises when it closes partway through a reply.
        let cut_short = || {
            redis::RedisError::from((
                redis::ErrorKind::ParseError,
                "parse error",
                "unexpected end of input".to_string(),
            ))
        };
        let (_, redis::Value::ServerError(entry)) = failed_entry(cut_short()) else {
            unreachable!("failed_entry holds a ServerError");
        };
        let plain = error_type(&cut_short());
        assert_eq!(plain, RequestErrorType::Disconnect);
        assert_eq!(error_type(&entry.into()), plain);
    }

    #[test]
    fn test_get_request_timeout_with_blocking_command_returns_cmd_arg_timeout() {
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key1").arg("key2").arg("500");
        let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
        assert_eq!(
            result,
            Some(Duration::from_secs_f64(
                500.0 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );

        let mut cmd = Cmd::new();
        cmd.arg("XREADGROUP").arg("BLOCK").arg("500").arg("key");
        let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
        assert_eq!(
            result,
            Some(Duration::from_secs_f64(
                0.5 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );

        let mut cmd = Cmd::new();
        cmd.arg("BLMPOP").arg("0.857").arg("key");
        let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
        assert_eq!(
            result,
            Some(Duration::from_secs_f64(
                0.857 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );

        let mut cmd = Cmd::new();
        cmd.arg("WAIT").arg(1).arg("500");
        let result = get_request_timeout(&cmd, Duration::from_millis(500)).unwrap();
        assert_eq!(
            result,
            Some(Duration::from_secs_f64(
                0.5 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );

        // WAITAOF
        let mut cmd = Cmd::new();
        cmd.arg("WAITAOF").arg(1).arg(1).arg("500");
        let result = get_request_timeout(&cmd, Duration::from_millis(500)).unwrap();
        assert_eq!(
            result,
            Some(Duration::from_secs_f64(
                0.5 + BLOCKING_CMD_TIMEOUT_EXTENSION
            ))
        );

        // Infinite block (0) — returns None (no client timeout)
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key").arg("0");
        let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_request_timeout_non_blocking_command_returns_default_timeout() {
        let mut cmd = Cmd::new();
        cmd.arg("SET").arg("key").arg("value").arg("PX").arg("500");
        let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
        assert_eq!(result, Some(Duration::from_millis(100)));

        let mut cmd = Cmd::new();
        cmd.arg("XREADGROUP").arg("key");
        let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
        assert_eq!(result, Some(Duration::from_millis(100)));
    }

    #[test]
    fn test_rdma_transfers_have_no_timeout() {
        // `BLOB.RDMA_GET <key> <rkey> <remote-address> <len>`,
        // `BLOB.RDMA_SET <key> <len> [CRC <crc32c>] <rkey> <remote-address> <len>`
        for name in ["BLOB.RDMA_GET", "BLOB.RDMA_SET"] {
            let mut cmd = Cmd::new();
            cmd.arg(name)
                .arg("key")
                .arg("439041101")
                .arg("140229324210176");
            let result = get_request_timeout(&cmd, Duration::from_millis(250)).unwrap();
            assert_eq!(
                result, None,
                "{name} waits for the transfer rather than the client's timeout"
            );
        }
    }

    #[test]
    fn test_blob_tcp_commands_keep_the_default_timeout() {
        // The TCP variants are ordinary round trips over RESP. The RDMA handshake is
        // not checked here: it never goes through `send_command`, which refuses it.
        for name in ["BLOB.TCP_GET", "BLOB.TCP_SET"] {
            let mut cmd = Cmd::new();
            cmd.arg(name);
            let result = get_request_timeout(&cmd, Duration::from_millis(250)).unwrap();
            assert_eq!(result, Some(Duration::from_millis(250)), "{name}");
        }
    }

    /// Both batch paths refuse a typed graph call before sending anything, so
    /// a lazy client that never connects gets the refusal. These pin the call
    /// sites; `graph::tests` pins `refuse_typed` itself.
    #[test]
    fn test_a_typed_graph_call_is_refused_in_either_batch() {
        let typed = || {
            let mut cmd = crate::graph::typed_command(crate::graph::GraphQueryKind::Query);
            cmd.arg("g").arg("RETURN 1");
            cmd
        };
        let mut pipeline = redis::Pipeline::new();
        pipeline
            .add_command(redis::cmd("PING"))
            .add_command(typed());
        let mut transaction = redis::Pipeline::new();
        transaction.atomic().add_command(typed());

        let mut client = create_test_client();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let errors = [
            rt.block_on(client.send_pipeline(
                &pipeline,
                None,
                false,
                None,
                redis::PipelineRetryStrategy {
                    retry_server_error: false,
                    retry_connection_error: false,
                },
            ))
            .unwrap_err(),
            rt.block_on(client.send_transaction(&transaction, None, None, false))
                .unwrap_err(),
        ];
        for err in errors {
            assert_eq!(err.kind(), redis::ErrorKind::ClientError, "{err}");
            assert!(err.to_string().contains("in a batch"), "{err}");
        }
        assert!(client.is_lazy(), "nothing was sent");
    }

    fn marked_graph_query() -> Cmd {
        let mut cmd = crate::graph::typed_command(crate::graph::GraphQueryKind::Query);
        cmd.arg("g").arg("RETURN 1");
        cmd
    }

    /// A typed call is refused while a raw MULTI is open, on both paths, and
    /// before anything else runs: the bindings' command is left as given.
    #[test]
    fn test_a_typed_graph_call_is_refused_while_a_raw_multi_is_open() {
        use crate::graph::{GraphQuery, GraphQueryKind};
        use std::sync::atomic::Ordering;
        let mut client = create_test_client();
        client.multi_active.store(true, Ordering::Release);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let query = GraphQuery::new(GraphQueryKind::Query, "g", "RETURN 1").unwrap();
        let mut marked = marked_graph_query();
        let errors = [
            rt.block_on(client.send_graph_command(&query, None))
                .unwrap_err(),
            rt.block_on(client.send_command(&mut marked, None))
                .unwrap_err(),
        ];
        for err in errors {
            assert_eq!(err.kind(), redis::ErrorKind::ClientError, "{err}");
            assert!(
                err.to_string().contains("while a raw MULTI is open"),
                "{err}"
            );
        }
        assert_eq!(marked.args_iter().count(), 3, "nothing was appended");
        assert!(client.is_lazy(), "nothing was sent");
    }

    /// The bindings' path refuses a multi-node route before sending; the Rust
    /// path's route type can't name one.
    #[test]
    fn test_a_typed_graph_call_with_a_multi_node_route_is_refused() {
        let mut client = create_test_client();
        let rt = tokio::runtime::Runtime::new().unwrap();
        use redis::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo};
        let route = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
        let err = rt
            .block_on(client.send_command(&mut marked_graph_query(), Some(route)))
            .unwrap_err();
        assert_eq!(err.kind(), redis::ErrorKind::ClientError, "{err}");
        assert!(
            err.to_string().contains("route it to a single node"),
            "{err}"
        );
        assert!(client.is_lazy(), "nothing was sent");
    }

    /// `send_graph_command` calls `admit`, the checks `send_command` runs, before
    /// its open-MULTI refusal. With `multi_active` set, only `admit` can answer
    /// `ClientClosed`: without it the MULTI refusal answers first, and the
    /// discarded check in `get_or_initialize_client` is never reached.
    #[test]
    fn test_send_graph_command_is_refused_on_a_discarded_pool_client() {
        use crate::graph::{GraphQuery, GraphQueryKind};
        let mut client = create_test_client();
        client.mark_pool_discarded();
        client
            .multi_active
            .store(true, std::sync::atomic::Ordering::Release);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let query = GraphQuery::new(GraphQueryKind::RoQuery, "g", "RETURN 1").unwrap();
        let err = rt
            .block_on(client.send_graph_command(&query, None))
            .unwrap_err();
        assert_eq!(err.kind(), redis::ErrorKind::ClientClosed, "{err}");
    }

    #[test]
    fn test_is_lazy_until_connected_and_while_the_lock_is_held() {
        let client = create_test_client();
        assert!(client.is_lazy());
        let _write = client.internal_client.try_write().unwrap();
        assert!(client.is_lazy());
    }

    #[test]
    fn test_is_select_command_detects_valid_select_commands() {
        // Test detection of valid SELECT commands
        let client = create_test_client();

        // Test uppercase SELECT command
        let mut cmd = Cmd::new();
        cmd.arg("SELECT").arg("1");
        assert!(client.is_select_command(&cmd));

        // Test SELECT with different database IDs
        let mut cmd = Cmd::new();
        cmd.arg("SELECT").arg("0");
        assert!(client.is_select_command(&cmd));
    }

    #[test]
    fn test_extract_database_id_from_select() {
        // Test detection of valid SELECT commands
        let client = create_test_client();

        // Test uppercase SELECT command
        let mut cmd = Cmd::new();
        cmd.arg("SELECT").arg("1");
        assert_eq!(client.extract_database_id_from_select(&cmd), Ok(1));

        // Test SELECT with different database IDs
        let mut cmd = Cmd::new();
        cmd.arg("SELECT").arg("0");
        assert_eq!(client.extract_database_id_from_select(&cmd), Ok(0));
    }

    #[test]
    fn test_is_select_command_rejects_non_select_commands() {
        // Test rejection of non-SELECT commands
        let client = create_test_client();

        // Test common Redis commands
        let mut cmd = Cmd::new();
        cmd.arg("GET").arg("key");
        assert!(!client.is_select_command(&cmd));

        let mut cmd = Cmd::new();
        cmd.arg("SET").arg("key").arg("value");
        assert!(!client.is_select_command(&cmd));
    }

    #[test]
    fn test_is_select_command_case_normalization() {
        // Test that redis-rs normalizes commands to uppercase
        let client = create_test_client();

        // Test lowercase select (redis-rs normalizes to uppercase, so this works too)
        let mut cmd = Cmd::new();
        cmd.arg("select").arg("1");
        assert!(client.is_select_command(&cmd));
    }

    #[test]
    fn test_is_select_command_handles_empty_command() {
        // Test handling of empty or malformed commands
        let client = create_test_client();

        // Test empty command
        let cmd = Cmd::new();
        assert!(!client.is_select_command(&cmd));
    }

    /// Helper function to create a test client for unit tests
    fn create_test_client() -> Client {
        use crate::pubsub::create_pubsub_synchronizer;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::AtomicIsize;
        use std::sync::atomic::AtomicU32;
        use std::sync::atomic::AtomicU64;
        use tokio::sync::RwLock;

        // A port nothing listens on, so connecting always fails (6379 may be taken).
        let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map(|addr| addr.port())
            .expect("bind a free port");
        let config = ConnectionRequest {
            database_id: 0,
            cluster_mode_enabled: false,
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: dead_port,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            ..Default::default()
        };

        let lazy_client = LazyClient {
            config,
            push_sender: None,
            last_failure: None,
            last_error: None,
        };

        // Create runtime to initialize a stub pubsub synchronizer
        // We do this in order to keep the pubsub_synchronizer in the client struct non-optional.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pubsub_synchronizer = rt.block_on(create_pubsub_synchronizer(
            None,
            None,
            false,
            Weak::new(),
            None,
            Duration::from_millis(250),
        ));

        Client {
            shared: Arc::new(ClientShared {
                internal_client: Arc::new(RwLock::new(ClientWrapper::Lazy(Box::new(lazy_client)))),
                request_timeout: Duration::from_millis(250),
                inflight_requests_allowed: Arc::new(AtomicIsize::new(1000)),
                inflight_requests_limit: 1000,
                inflight_log_interval: 100,
                compression_manager: None,
                pubsub_synchronizer,
                client_side_cache: None,
                server_assisted_cache: false,
                latency_tracker: Arc::new(crate::timeout_watchdog::LatencyTracker::new(64)),
                circuit_breaker: None,
                current_database: Arc::new(AtomicU32::new(0)),
                db_maybe_dirty: Arc::new(AtomicBool::new(false)),
                unresettable: Arc::new(AtomicBool::new(false)),
                multi_seen: Arc::new(AtomicBool::new(false)),
                watch_seen: Arc::new(AtomicBool::new(false)),
                watch_routes: Arc::new(std::sync::Mutex::new(Default::default())),
                last_iam_generation: Arc::new(AtomicU64::new(0)),
                is_pool_managed: Arc::new(AtomicBool::new(false)),
                pool_discarded: Arc::new(AtomicBool::new(false)),
                iam_reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
                multi_active: Arc::new(AtomicBool::new(false)),
                is_cluster: false,
                killed: AtomicBool::new(false),
                unfinished_requests: std::sync::atomic::AtomicUsize::new(0),
                no_unfinished_requests: tokio::sync::Notify::new(),
                lazy_connect_failures: AtomicU64::new(0),
                read_only: false,
                search_coordinator: false,
                cert_material: Arc::default(),
                address_resolver: None,
                configures_cert_material: false,
                #[cfg(feature = "rdma")]
                rdma_fabric: None,
                #[cfg(feature = "rdma")]
                rdma_regions: Default::default(),
                credentials: credentials::CredentialsHandle::new(
                    credentials::PasswordCredentials::default(),
                ),
            }),
            iam_token_manager: None,
            otel_metadata: Arc::new(OTelMetadata {
                server_address: "localhost".to_string(),
                server_port: Some(6379),
                db_namespace: "0".to_string(),
            }),
        }
    }

    /// Build an offline `IAMTokenManager` for unit tests via a fake credentials
    /// provider — no env vars, no live AWS (the SigV4 signer accepts any non-empty
    /// key material).
    async fn test_iam_manager() -> std::sync::Arc<crate::iam::IAMTokenManager> {
        let callback: crate::iam::CredentialsProvider = std::sync::Arc::new(|| {
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                Some("test_session_token".to_string()),
                None,
            ))
        });
        let manager = crate::iam::IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            crate::iam::ServiceType::ElastiCache,
            None,
            Some(callback),
        )
        .await
        .expect("offline IAM manager construction should succeed");
        std::sync::Arc::new(manager)
    }

    /// Attach an IAM manager to a lazy test client and seed its bookmark to
    /// `seed_generation`, mirroring how real construction seeds `last_iam_generation`.
    /// Takes the client by value (built outside any runtime — see `borrow_test_runtime`).
    fn attach_iam(
        mut client: Client,
        manager: std::sync::Arc<crate::iam::IAMTokenManager>,
        seed_generation: u64,
    ) -> Client {
        use std::sync::atomic::Ordering;
        client
            .shared
            .last_iam_generation
            .store(seed_generation, Ordering::Release);
        client.iam_token_manager = Some(manager);
        client
    }

    /// A dedicated runtime for driving the async `prepare_for_borrow`.
    ///
    /// These tests are `#[test]` (sync), not `#[tokio::test]`: `create_test_client`
    /// `block_on`s its own runtime, which panics if called inside an active tokio
    /// runtime. So build the client outside any runtime, then drive async work here.
    fn borrow_test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Runtime::new().unwrap()
    }

    /// An explicit client refresh surfaces a custom provider failure instead of
    /// reporting success while silently retaining the cached token.
    #[test]
    fn refresh_iam_token_propagates_custom_provider_failure() {
        let client = create_test_client();
        let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_provider = std::sync::Arc::clone(&fail);
        let provider: crate::iam::CredentialsProvider = std::sync::Arc::new(move || {
            if fail_provider.load(std::sync::atomic::Ordering::Acquire) {
                return Err(crate::iam::GlideIAMError::CredentialsError(
                    "client manual refresh provider failure".to_string(),
                ));
            }
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                None,
                None,
            ))
        });
        let rt = borrow_test_runtime();
        let mut client = rt.block_on(async move {
            let manager = crate::iam::IAMTokenManager::new(
                "test-cluster".to_string(),
                "test-user".to_string(),
                "us-east-1".to_string(),
                crate::iam::ServiceType::ElastiCache,
                None,
                Some(provider),
            )
            .await
            .expect("initial provider call should succeed");
            let generation = manager.token_generation();
            attach_iam(client, std::sync::Arc::new(manager), generation)
        });

        fail.store(true, std::sync::atomic::Ordering::Release);
        let error = rt
            .block_on(client.refresh_iam_token())
            .expect_err("Client::refresh_iam_token must propagate provider failure");
        assert!(
            error
                .to_string()
                .contains("client manual refresh provider failure")
        );
    }

    /// A non-IAM (password) client must be a pure no-op: no manager, no AUTH, Ok.
    #[test]
    fn prepare_for_borrow_is_noop_for_non_iam_client() {
        use std::sync::atomic::Ordering;
        let mut client = create_test_client();
        assert!(client.iam_token_manager.is_none());
        let before = client.shared.last_iam_generation.load(Ordering::Acquire);
        let rt = borrow_test_runtime();
        assert!(
            rt.block_on(client.prepare_for_borrow()).is_ok(),
            "non-IAM client should reconcile to Ok without touching the connection"
        );
        assert_eq!(
            before,
            client.shared.last_iam_generation.load(Ordering::Acquire),
            "non-IAM reconcile must not advance the bookmark"
        );
    }

    /// No rotation: the client's bookmark already equals the manager's current
    /// generation, so `prepare_for_borrow` short-circuits before any AUTH round-trip
    /// and returns Ok even though the client has no live connection to AUTH against.
    #[test]
    fn prepare_for_borrow_is_noop_when_generation_unchanged() {
        use std::sync::atomic::Ordering;
        let client = create_test_client(); // built outside any runtime
        let rt = borrow_test_runtime();
        let (mut client, current) = rt.block_on(async move {
            let manager = test_iam_manager().await;
            let current = manager.token_generation();
            (attach_iam(client, manager, current), current)
        });
        assert!(
            rt.block_on(client.prepare_for_borrow()).is_ok(),
            "matching generation should short-circuit to Ok with no AUTH attempt"
        );
        assert_eq!(
            current,
            client.shared.last_iam_generation.load(Ordering::Acquire),
            "no-rotation reconcile must leave the bookmark unchanged"
        );
    }

    /// A-B-validated rotation detection. A rotation advances the manager's generation
    /// past the client's stale bookmark, so `prepare_for_borrow` passes its gate and
    /// attempts a re-AUTH. Against this lazy (no live connection) client the AUTH
    /// fails, so the call returns Err and leaves the bookmark un-advanced — that Err
    /// is the discriminating signal that the gate fired. Neutralizing the check to an
    /// early `Ok(())` flips this to Ok and fails the test. The successful-AUTH path is
    /// covered by the IAM integration suite (needs a server).
    #[test]
    fn prepare_for_borrow_detects_rotation_and_attempts_reauth() {
        use std::sync::atomic::Ordering;
        let client = create_test_client(); // built outside any runtime
        let rt = borrow_test_runtime();
        let (mut client, seeded) = rt.block_on(async move {
            let manager = test_iam_manager().await;
            let seeded = manager.token_generation();
            // Seed the client at the current generation, then rotate so the bookmark is stale.
            let client = attach_iam(client, manager.clone(), seeded);
            manager.refresh_token().await.unwrap(); // bumps token_generation past `seeded`
            assert!(
                manager.token_generation() > seeded,
                "refresh_token must advance the manager generation for a valid A-B setup"
            );
            (client, seeded)
        });

        let result = rt.block_on(client.prepare_for_borrow());
        let err = result.expect_err(
            "a pending rotation must drive prepare_for_borrow into a re-AUTH attempt, \
             which errors here (no live connection); neutralizing the gate makes this Ok",
        );
        // Distinguish "reached the AUTH round-trip and it failed against the dead
        // connection" from "short-circuited at the gate" (which would return Ok, not
        // Err) or "token unavailable" (a ClientError with a fixed message). The dead
        // lazy connection fails the password update with an IoError/timeout, so the
        // error must NOT be the token-unavailable ClientError.
        let msg = err.to_string();
        assert!(
            !msg.contains("IAM token not available"),
            "reconcile reached AUTH, so the error must be a connection/timeout failure, \
             not the pre-AUTH token-unavailable guard; got: {msg}"
        );
        assert_eq!(
            seeded,
            client.shared.last_iam_generation.load(Ordering::Acquire),
            "a failed re-AUTH must NOT advance the bookmark (only a successful AUTH does)"
        );
    }

    /// The borrow-time reconcile in `send_command` is gated on `is_pool_managed`, so
    /// a direct client keeps the reconnect-deferred `token_changed` path unchanged.
    /// A fresh client is not pool-managed until the pool FFI marks it.
    #[test]
    fn mark_pool_managed_flips_the_borrow_reconcile_gate() {
        use std::sync::atomic::Ordering;
        let client = create_test_client();
        assert!(
            !client.shared.is_pool_managed.load(Ordering::Acquire),
            "a fresh (direct) client must not run the borrow reconcile"
        );
        client.mark_pool_managed();
        assert!(
            client.shared.is_pool_managed.load(Ordering::Acquire),
            "mark_pool_managed must enable the borrow reconcile for pooled clients"
        );
    }

    /// While a raw MULTI is open, `prepare_for_borrow` must defer: skip the AUTH and
    /// leave the bookmark unadvanced, so a re-AUTH is not queued into the transaction
    /// (which would corrupt EXEC / be dropped by DISCARD while the bookmark falsely
    /// moved). It retries once EXEC/DISCARD clears `multi_active`.
    #[test]
    fn prepare_for_borrow_defers_while_multi_open() {
        use std::sync::atomic::Ordering;
        let client = create_test_client(); // built outside any runtime
        let rt = borrow_test_runtime();
        let mut client = rt.block_on(async move {
            let manager = test_iam_manager().await;
            let seeded = manager.token_generation();
            let client = attach_iam(client, manager.clone(), seeded);
            manager.refresh_token().await.unwrap(); // make the bookmark stale
            client
        });
        client.mark_pool_managed();
        let stale = client.shared.last_iam_generation.load(Ordering::Acquire);

        // Open a MULTI, then reconcile: it must defer without touching the bookmark.
        client.shared.multi_active.store(true, Ordering::Release);
        assert!(
            rt.block_on(client.prepare_for_borrow()).is_ok(),
            "reconcile must defer to Ok while a MULTI is open"
        );
        assert_eq!(
            client.shared.last_iam_generation.load(Ordering::Acquire),
            stale,
            "bookmark must not advance while the reconcile is deferred (no AUTH ran)"
        );
    }

    /// A re-AUTH the server answers `QUEUED` sits in a transaction the client
    /// doesn't track (a `DISCARD` the server rejected clears `multi_active` but
    /// leaves the transaction open), so it hasn't run. The borrow fails with a
    /// `ClientError` and keeps the bookmark, so the connection is re-authenticated
    /// later; and it marks the transaction open, so later borrows defer instead of
    /// queuing more AUTHs into it.
    #[test]
    fn prepare_for_borrow_refuses_a_queued_reauth() {
        let rt = borrow_test_runtime();
        let (mut client, stale) = rt.block_on(async {
            let primary = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = primary.local_addr().unwrap().port();
            tokio::spawn(serve_as_a_primary_queuing(primary, b"AUTH"));
            client_with_stale_iam(&[port]).await
        });
        assert_queued_reauth_refused(&rt, &mut client, stale);
    }

    /// With replicas, AUTH goes to every node but a transaction is open on the
    /// primary only: its QUEUED must not hide behind a replica's OK. The replica
    /// connects last, so its reply is the last one, the one a standalone client
    /// used to return.
    #[test]
    fn prepare_for_borrow_refuses_a_reauth_queued_on_the_primary() {
        let rt = borrow_test_runtime();
        let (mut client, stale) = rt.block_on(async {
            let primary = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let replica = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let primary_port = primary.local_addr().unwrap().port();
            let replica_port = replica.local_addr().unwrap().port();
            tokio::spawn(serve_as_a_primary_queuing(primary, b"AUTH"));
            tokio::spawn(serve_as_a_replica(replica, Duration::from_millis(100)));
            client_with_stale_iam(&[replica_port, primary_port]).await
        });
        assert_queued_reauth_refused(&rt, &mut client, stale);
    }

    /// After a queued re-AUTH, the release reset sends DISCARD (dropping the
    /// AUTH) and clears the open-transaction flag, and the bookmark stays stale,
    /// so the next borrow re-authenticates.
    #[test]
    fn release_after_a_queued_reauth_discards_and_leaves_reauth_pending() {
        use std::sync::atomic::Ordering;
        let rt = borrow_test_runtime();
        let (mut client, stale) = rt.block_on(async {
            let primary = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = primary.local_addr().unwrap().port();
            tokio::spawn(serve_as_a_primary_queuing(primary, b"AUTH"));
            client_with_stale_iam(&[port]).await
        });
        assert_queued_reauth_refused(&rt, &mut client, stale);

        rt.block_on(client.reset_connection_state(0))
            .expect("the release reset succeeds");
        assert!(
            !client.shared.multi_active.load(Ordering::Acquire),
            "the release reset closes the transaction"
        );
        assert_eq!(
            client.shared.last_iam_generation.load(Ordering::Acquire),
            stale,
            "the next borrow still re-authenticates"
        );
    }

    /// A borrow that waited on the reconcile lock while another's re-AUTH was
    /// queued must not send a second AUTH into the same transaction.
    #[test]
    fn a_borrow_waiting_on_a_queued_reauth_sends_no_auth() {
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::Notify;
        let rt = borrow_test_runtime();
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (client, _) = rt.block_on(async {
            let primary = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = primary.local_addr().unwrap().port();
            tokio::spawn(serve_as_a_primary_with(
                primary,
                Some(HeldReply {
                    name: b"AUTH",
                    received: received.clone(),
                    release: release.clone(),
                    closed: Arc::new(Notify::new()),
                }),
                Some(b"AUTH"),
            ));
            client_with_stale_iam(&[port]).await
        });
        rt.block_on(async {
            let mut first = client.clone();
            let first = tokio::spawn(async move { first.prepare_for_borrow().await });
            received.notified().await;
            let mut second = client.clone();
            let second = tokio::spawn(async move { second.prepare_for_borrow().await });
            // Let the second borrow pass the open-transaction check and wait on
            // the lock the first holds.
            tokio::time::sleep(Duration::from_millis(100)).await;
            release.notify_one();
            assert!(first.await.unwrap().is_err(), "the first AUTH was queued");
            let second = tokio::time::timeout(Duration::from_secs(2), second)
                .await
                .expect("a second AUTH would wait on the held reply forever");
            assert!(second.unwrap().is_ok(), "the second borrow defers");
        });
    }

    #[test]
    fn queued_on_any_node_checks_every_node() {
        use redis::Value;
        let node = |reply: Value| (Value::BulkString(b"host:1".to_vec().into()), reply);
        let queued = || Value::SimpleString("QUEUED".into());
        assert!(Client::queued_on_any_node(&queued()));
        assert!(!Client::queued_on_any_node(&Value::Okay));
        assert!(Client::queued_on_any_node(&Value::Map(vec![
            node(Value::Okay),
            node(queued()),
            node(Value::Okay),
        ])));
        assert!(!Client::queued_on_any_node(&Value::Map(vec![
            node(Value::Okay),
            node(Value::Okay),
        ])));
    }

    /// A connected client on `ports` (standalone, the first listed as the seed)
    /// whose IAM bookmark is one rotation behind.
    async fn client_with_stale_iam(ports: &[u16]) -> (Client, u64) {
        let request = ConnectionRequest {
            addresses: ports
                .iter()
                .map(|&port| NodeAddress {
                    host: "127.0.0.1".to_string(),
                    port,
                    unix_socket_path: None,
                })
                .collect(),
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("connects");
        let manager = test_iam_manager().await;
        let stale = manager.token_generation();
        let client = attach_iam(client, manager.clone(), stale);
        manager.refresh_token().await.unwrap(); // make the bookmark stale
        (client, stale)
    }

    /// The re-AUTH fails with a `ClientError`, keeps the bookmark, and marks the
    /// transaction open and seen.
    fn assert_queued_reauth_refused(rt: &tokio::runtime::Runtime, client: &mut Client, stale: u64) {
        use std::sync::atomic::Ordering;
        let err = rt
            .block_on(client.prepare_for_borrow())
            .expect_err("a queued re-AUTH didn't run, so the borrow must fail");
        assert_eq!(err.kind(), redis::ErrorKind::ClientError, "{err}");
        assert!(err.to_string().contains("queued"), "{err}");
        assert_eq!(
            client.shared.last_iam_generation.load(Ordering::Acquire),
            stale,
            "a queued re-AUTH must not advance the bookmark"
        );
        assert!(
            client.shared.multi_active.load(Ordering::Acquire),
            "a QUEUED reply shows a transaction is open"
        );
        assert!(
            client.shared.multi_seen.load(Ordering::Acquire),
            "so the release reset sends DISCARD"
        );
    }

    /// `needs_post_hook` decides whether `dispatch` clones the `Client` for the
    /// connection-state post-hooks, so it must accept exactly the commands at least
    /// one post-hook predicate matches; a command it misses would silently skip its
    /// post-hook.
    #[test]
    fn needs_post_hook_matches_the_post_hook_predicates() {
        // A runtime context, so the mock pubsub synchronizer (`mock-pubsub`) can
        // spawn its cleanup when the client drops.
        let rt = borrow_test_runtime();
        let _rt_guard = rt.enter();
        let client = create_test_client();
        let commands = [
            redis::cmd("CLIENT").arg("SETNAME").arg("n").clone(),
            redis::cmd("client").arg("setname").arg("n").clone(),
            redis::cmd("CLIENT").arg("GETNAME").clone(),
            redis::cmd("CLIENT").arg("INFO").clone(),
            redis::cmd("CLIENT").clone(),
            redis::cmd("SELECT").arg("1").clone(),
            redis::cmd("select").arg("1").clone(),
            redis::cmd("AUTH").arg("pw").clone(),
            redis::cmd("auth").arg("user").arg("pw").clone(),
            redis::cmd("HELLO").arg("3").clone(),
            redis::cmd("hello")
                .arg("3")
                .arg("AUTH")
                .arg("u")
                .arg("p")
                .clone(),
            redis::cmd("RESET").clone(),
            redis::cmd("reset").clone(),
            redis::cmd("GET").arg("k").clone(),
            redis::cmd("SET").arg("k").arg("v").clone(),
            redis::cmd("PING").clone(),
            redis::cmd("SELECTX").clone(),
            redis::Cmd::new(),
        ];
        for cmd in &commands {
            let by_predicates = client.is_client_set_name_command(cmd)
                || client.is_select_command(cmd)
                || client.is_auth_command(cmd)
                || client.is_hello_command(cmd)
                || client.is_reset_command(cmd);
            let name = super::CmdName::of(cmd);
            assert_eq!(
                super::needs_post_hook(super::name_bytes(&name)),
                by_predicates,
                "{cmd:?}"
            );
        }
    }

    /// The name-taking request-timeout and blocking checks `dispatch` uses must
    /// agree with the `Cmd`-taking ones (which compute the name themselves).
    #[test]
    fn named_timeout_and_blocking_checks_match_the_cmd_ones() {
        let default = Duration::from_millis(250);
        let commands = [
            redis::cmd("BLPOP").arg("k").arg("1").clone(),
            redis::cmd("blpop").arg("k").arg("0").clone(),
            redis::cmd("BLMPOP")
                .arg("2")
                .arg("1")
                .arg("k")
                .arg("LEFT")
                .clone(),
            redis::cmd("XREAD")
                .arg("BLOCK")
                .arg("100")
                .arg("STREAMS")
                .arg("s")
                .arg("0")
                .clone(),
            redis::cmd("xread").arg("STREAMS").arg("s").arg("0").clone(),
            redis::cmd("WAIT").arg("1").arg("10").clone(),
            redis::cmd("WAITAOF").arg("1").arg("0").arg("10").clone(),
            redis::cmd("BLOB.RDMA_GET").arg("k").clone(),
            redis::cmd("GET").arg("k").clone(),
            redis::Cmd::new(),
        ];
        for cmd in &commands {
            let name = super::CmdName::of(cmd);
            let name = super::name_bytes(&name);
            assert_eq!(
                super::is_blocking_cmd_named(cmd, name),
                is_blocking_command(cmd),
                "{cmd:?}"
            );
            assert_eq!(
                super::get_request_timeout_named(cmd, name, default).map_err(|e| e.to_string()),
                get_request_timeout(cmd, default).map_err(|e| e.to_string()),
                "{cmd:?}"
            );
        }
    }

    /// `track_transaction_state` must set `multi_active` on MULTI and clear it on
    /// EXEC/DISCARD — the state `prepare_for_borrow`'s defer keys on.
    #[test]
    fn track_transaction_state_tracks_multi_open_and_close() {
        use std::sync::atomic::Ordering;
        let client = create_test_client();
        // As `track_command` and the pipeline loop call it: with the command's precomputed name.
        let track = |cmd: redis::Cmd| {
            client.track_transaction_state(super::name_bytes(&super::CmdName::of(&cmd)))
        };

        track(redis::cmd("MULTI"));
        assert!(
            client.shared.multi_active.load(Ordering::Acquire),
            "MULTI must mark a transaction open"
        );
        track(redis::cmd("exec"));
        assert!(
            !client.shared.multi_active.load(Ordering::Acquire),
            "EXEC (any case) must clear the open-transaction flag"
        );

        track(redis::cmd("multi"));
        assert!(
            client.shared.multi_active.load(Ordering::Acquire),
            "MULTI (any case) must mark a transaction open"
        );
        track(redis::cmd("DISCARD"));
        assert!(
            !client.shared.multi_active.load(Ordering::Acquire),
            "DISCARD must clear the open-transaction flag"
        );
        assert!(
            client.shared.multi_seen.load(Ordering::Acquire),
            "EXEC/DISCARD must not clear multi_seen; only a successful reset does"
        );
        assert!(!client.shared.watch_seen.load(Ordering::Acquire));
        track(redis::cmd("WATCH"));
        assert!(client.shared.watch_seen.load(Ordering::Acquire));

        track(redis::cmd("MULTI"));
        track(redis::cmd("RESET"));
        assert!(
            !client.shared.multi_active.load(Ordering::Acquire),
            "RESET discards the transaction, so it must clear the open-transaction flag"
        );
    }

    /// A WATCH routed to known primaries is recorded; one that could be on any
    /// primary falls back to all; one that may be on a replica can't be undone.
    #[test]
    fn classify_watch_classifies_watch_targets() {
        use super::WatchTarget;
        use redis::cluster_routing::{Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr};
        let node = |addr| {
            Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::SpecificNode(Route::new(5, addr)),
            ))
        };
        let watch = redis::cmd("WATCH").arg("k").clone();
        let key_slot = redis::cluster_topology::get_slot(b"k");
        let cases = [
            (
                None,
                WatchTarget::Primaries(vec![Route::new(key_slot, SlotAddr::Master)]),
            ),
            (
                node(SlotAddr::Master),
                WatchTarget::Primaries(vec![Route::new(5, SlotAddr::Master)]),
            ),
            (
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::RandomPrimary,
                )),
                WatchTarget::AnyPrimary,
            ),
            (node(SlotAddr::ReplicaRequired), WatchTarget::MaybeReplica),
            (
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)),
                WatchTarget::AnyPrimary,
            ),
            (
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                    host: "h".into(),
                    port: 1,
                })),
                WatchTarget::MaybeReplica,
            ),
        ];
        for (routing, expected) in cases {
            assert_eq!(
                Client::classify_watch(&watch, routing.as_ref()),
                expected,
                "{routing:?}"
            );
        }
    }

    /// A WATCH's own route in a batch decides its target over the batch-level route (#7697).
    #[test]
    fn batch_watch_uses_the_command_route() {
        use redis::cluster_routing::{Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr};
        let watch = redis::cmd("WATCH").arg("k").clone();
        let random = SingleNodeRoutingInfo::Random;
        let by_address = SingleNodeRoutingInfo::ByAddress {
            host: "127.0.0.1".to_string(),
            port: 6379,
        };
        let primary = SingleNodeRoutingInfo::SpecificNode(Route::new(1, SlotAddr::Master));
        let batch_random = RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random);

        // No routes: the WATCH's key decides, and a key goes to its primary
        assert!(!Client::batch_watch_maybe_replica(&watch, None, None));
        // A Random or ByAddress command route may reach a replica
        assert!(Client::batch_watch_maybe_replica(
            &watch,
            Some(&random),
            None
        ));
        assert!(Client::batch_watch_maybe_replica(
            &watch,
            Some(&by_address),
            None
        ));
        // A primary slot route is a primary, even when the batch-level route is Random
        assert!(!Client::batch_watch_maybe_replica(
            &watch,
            Some(&primary),
            Some(&batch_random)
        ));
        // Without a command route, the batch-level route applies
        assert!(Client::batch_watch_maybe_replica(
            &watch,
            None,
            Some(&batch_random)
        ));
    }

    /// Repeated WATCHes on a slot keep one entry; a slot seen under a new owner, or
    /// an unknown target, falls back to every primary.
    #[test]
    fn watched_primaries_keeps_one_entry_per_slot() {
        use super::WatchedPrimaries;
        let mut watched = WatchedPrimaries::default();
        for _ in 0..1000 {
            watched.record(4, "n1:1".to_string());
            watched.record(9, "n2:1".to_string());
        }
        assert!(
            matches!(&watched, WatchedPrimaries::Known(m) if m.len() == 2),
            "a WATCH loop must not grow it: {watched:?}"
        );

        watched.record(4, "n3:1".to_string());
        assert_eq!(
            watched,
            WatchedPrimaries::Any,
            "a slot seen under a new owner falls back"
        );
        watched.record(5, "n1:1".to_string());
        assert_eq!(
            watched,
            WatchedPrimaries::Any,
            "the fallback sticks until release"
        );

        let mut watched = WatchedPrimaries::default();
        watched.mark_any();
        assert_eq!(
            watched,
            WatchedPrimaries::Any,
            "an unknown target falls back"
        );
    }

    /// Release targets one UNWATCH per primary only while every watched slot still
    /// has its WATCH-time owner; a moved slot or an unknown owner falls back to
    /// every primary, since the WATCH may be on the old owner.
    #[test]
    fn unwatch_targets_falls_back_when_a_slot_moved() {
        use super::{UnwatchTargets, WatchedPrimaries};
        let recorded = WatchedPrimaries::Known(
            [(1, "n1:1"), (2, "n1:1"), (3, "n2:1")]
                .into_iter()
                .map(|(slot, owner)| (slot, owner.to_string()))
                .collect(),
        );
        let owner = |moved: Option<u16>| {
            move |slot: u16| match slot {
                s if Some(s) == moved => Some("n3:1".to_string()),
                3 => Some("n2:1".to_string()),
                _ => Some("n1:1".to_string()),
            }
        };

        let UnwatchTargets::Primaries(targets) = recorded.unwatch_targets(owner(None)) else {
            panic!("unchanged owners target the primaries");
        };
        assert_eq!(targets.len(), 2, "one UNWATCH per primary: {targets:?}");
        assert_eq!(
            recorded.unwatch_targets(owner(Some(2))),
            UnwatchTargets::AllPrimaries
        );
        assert_eq!(
            recorded.unwatch_targets(|_| None),
            UnwatchTargets::AllPrimaries
        );
        assert_eq!(
            WatchedPrimaries::default().unwatch_targets(owner(None)),
            UnwatchTargets::AllPrimaries,
            "nothing recorded"
        );
        assert_eq!(
            WatchedPrimaries::Any.unwatch_targets(owner(None)),
            UnwatchTargets::AllPrimaries
        );
    }

    #[test]
    fn track_unresettable_flags_only_poisoning_commands() {
        use std::sync::atomic::Ordering;
        let clean: [&[&str]; 7] = [
            &["UNSUBSCRIBE"],
            &["UNSUBSCRIBE_BLOCKING"],
            &["PUBLISH"],
            &["GET"],
            &["CLIENT", "REPLY", "ON"],
            &["CLIENT", "SETNAME", "OFF"],
            &["CLIENT"],
        ];
        let dirty: [&[&str]; 10] = [
            &["monitor"],
            &["reset"],
            &["subscribe"],
            &["PSUBSCRIBE"],
            &["SSUBSCRIBE"],
            &["SUBSCRIBE_BLOCKING"],
            &["PSUBSCRIBE_BLOCKING"],
            &["SSUBSCRIBE_BLOCKING"],
            &["client", "reply", "off"],
            &["CLIENT", "REPLY", "SKIP"],
        ];
        for (args, expected) in clean
            .iter()
            .map(|a| (a, false))
            .chain(dirty.iter().map(|a| (a, true)))
        {
            let client = create_test_client();
            let mut cmd = redis::cmd(args[0]);
            for arg in &args[1..] {
                cmd.arg(*arg);
            }
            client.track_unresettable(&cmd);
            assert_eq!(
                client.shared.unresettable.load(Ordering::Acquire),
                expected,
                "{args:?}"
            );
        }
    }

    /// `batch_db_changes` lists each `SELECT` in a batch with its command index, as
    /// a pure read — it must never touch `current_database` (authoritative for
    /// scope connections, so it must not move for a SELECT the server never
    /// applied). The index lets the caller validate each SELECT's reply.
    #[test]
    fn batch_db_changes_lists_each_select() {
        use std::sync::atomic::Ordering;
        let client = create_test_client();

        let mut no_select = redis::pipe();
        no_select.cmd("SET").arg("k").arg("v").cmd("GET").arg("k");
        assert_eq!(
            client.batch_db_changes(&no_select),
            vec![],
            "a batch with no SELECT must report no drift"
        );

        let mut with_select = redis::pipe();
        with_select
            .cmd("SELECT")
            .arg("3")
            .cmd("SET")
            .arg("k")
            .arg("v")
            .cmd("SELECT")
            .arg("7");
        assert_eq!(client.batch_db_changes(&with_select), vec![(0, 3), (2, 7)]);
        assert_eq!(
            client.shared.current_database.load(Ordering::Acquire),
            0,
            "batch_db_changes must not mutate current_database"
        );
    }

    /// A batch `RESET`, in any case, returns the connection to db 0, so it is a
    /// database change like `SELECT`.
    #[test]
    fn batch_db_changes_treats_reset_as_database_zero() {
        let client = create_test_client();

        let mut pipeline = redis::pipe();
        pipeline
            .cmd("SELECT")
            .arg("3")
            .cmd("GET")
            .arg("k")
            .cmd("reset")
            .cmd("SELECT")
            .arg("5");
        assert_eq!(
            client.batch_db_changes(&pipeline),
            vec![(0, 3), (2, 0), (3, 5)]
        );
    }

    #[test]
    fn batch_reset_and_hello_checks_require_success_replies() {
        use redis::Value;

        assert!(Client::batch_reset_reply_applied(&Value::SimpleString(
            "RESET".to_string()
        )));
        assert!(!Client::batch_reset_reply_applied(&Value::Okay));
        assert!(!Client::batch_reset_reply_applied(&Value::SimpleString(
            "QUEUED".to_string()
        )));
        assert!(Client::batch_hello_reply_applied(&Value::Map(vec![])));
        assert!(Client::batch_hello_reply_applied(&Value::Array(vec![])));
        assert!(!Client::batch_hello_reply_applied(&Value::SimpleString(
            "QUEUED".to_string()
        )));
        assert!(!Client::batch_hello_reply_applied(
            &redis::parse_redis_value(b"-ERR invalid protocol\r\n").unwrap()
        ));
    }

    /// A batch SELECT that fails to dispatch must NOT move `current_database` --
    /// pins the store-on-`Ok` wiring, since a poisoned flag breaks every later
    /// scope acquire. A non-IAM lazy client reconciles Ok then fails to connect,
    /// so dispatch returns Err and the tracked db must stay put.
    #[test]
    fn failed_batch_select_does_not_move_current_database() {
        use std::sync::atomic::Ordering;
        let mut client = create_test_client(); // non-IAM, lazy (no network)
        let rt = borrow_test_runtime();
        let strategy = redis::PipelineRetryStrategy::default();

        let mut pipe = redis::pipe();
        pipe.cmd("SELECT").arg("7").cmd("GET").arg("k");
        let res = rt.block_on(client.send_pipeline(&pipe, None, false, None, strategy));
        assert!(
            res.is_err(),
            "lazy client has no connection; dispatch fails"
        );
        assert_eq!(
            client.shared.current_database.load(Ordering::Acquire),
            0,
            "a SELECT that never dispatched must not poison current_database"
        );

        let mut txn = redis::pipe();
        txn.cmd("SELECT").arg("7").cmd("GET").arg("k");
        let res = rt.block_on(client.send_transaction(&txn, None, None, false));
        assert!(
            res.is_err(),
            "lazy client has no connection; dispatch fails"
        );
        assert_eq!(
            client.shared.current_database.load(Ordering::Acquire),
            0,
            "a transaction SELECT that never dispatched must not poison current_database"
        );
    }

    #[test]
    fn transaction_reset_is_rejected_before_dispatch() {
        use std::sync::atomic::Ordering;

        let mut client = create_test_client(); // non-IAM, lazy (no network)
        let rt = borrow_test_runtime();
        let mut transaction = redis::pipe();
        transaction.atomic().cmd("RESET");

        let result = rt.block_on(client.send_transaction(&transaction, None, None, true));

        let error = result.expect_err("RESET must be rejected before the lazy client connects");
        assert!(format!("{error:?}").contains("RESET is not permitted in a transaction"));
        assert_eq!(client.shared.current_database.load(Ordering::Acquire), 0);
        assert!(!client.shared.db_maybe_dirty.load(Ordering::Acquire));
    }

    /// A MULTI that fails to connect never reached the server, so `send_command` must
    /// not track it. Tracking of a sent MULTI is pinned against a live server by the
    /// pool release tests (`release_discards_a_client_whose_discard_was_denied`).
    #[test]
    fn send_command_does_not_track_a_multi_that_never_dispatched() {
        use std::sync::atomic::Ordering;
        let mut client = create_test_client(); // non-IAM, lazy (no network)
        let rt = borrow_test_runtime();
        let res = rt.block_on(client.send_command(&mut redis::cmd("MULTI"), None));
        assert!(res.is_err(), "the lazy client can't connect");
        assert!(!client.shared.multi_active.load(Ordering::Acquire));
        assert!(!client.shared.multi_seen.load(Ordering::Acquire));
    }

    #[test]
    fn send_pipeline_tracks_multi_across_pipeline() {
        use std::sync::atomic::Ordering;
        let mut client = create_test_client();
        let rt = borrow_test_runtime();
        let strategy = redis::PipelineRetryStrategy::default();

        let mut open = redis::pipe();
        open.cmd("multi").ignore().cmd("SET").arg("k").arg("v");
        let _ = rt.block_on(client.send_pipeline(&open, None, false, None, strategy));
        assert!(client.shared.multi_active.load(Ordering::Acquire));

        let mut close = redis::pipe();
        close.cmd("INCR").arg("a").cmd("EXEC");
        let _ = rt.block_on(client.send_pipeline(&close, None, false, None, strategy));
        assert!(!client.shared.multi_active.load(Ordering::Acquire));

        let mut bracketed = redis::pipe();
        bracketed.cmd("MULTI").cmd("INCR").arg("a").cmd("EXEC");
        let _ = rt.block_on(client.send_pipeline(&bracketed, None, false, None, strategy));
        assert!(!client.shared.multi_active.load(Ordering::Acquire));
    }

    /// A read-only standalone client on its own server (the server stops on drop).
    fn start_read_only_client() -> (
        crate::pool::scope_pool_tests::TestServer,
        tokio::runtime::Runtime,
        Client,
    ) {
        use crate::pool::scope_pool_tests::TestServer;
        let rt = borrow_test_runtime();
        let server = rt.block_on(TestServer::start());
        let request = ConnectionRequest {
            read_only: true,
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: server.port,
                unix_socket_path: None,
            }],
            ..Default::default()
        };
        let client = rt.block_on(Client::new(request, None)).unwrap();
        (server, rt, client)
    }

    /// Pool-manage `client` after an IAM token rotation and run the borrow-time
    /// re-AUTH. `Ok` means it was deferred; the test server has no password, so an
    /// attempted AUTH errors.
    fn borrow_after_iam_rotation(
        rt: &tokio::runtime::Runtime,
        client: Client,
    ) -> redis::RedisResult<()> {
        let mut client = rt.block_on(async move {
            let manager = test_iam_manager().await;
            let client = attach_iam(client, manager.clone(), manager.token_generation());
            manager.refresh_token().await.unwrap();
            client
        });
        client.mark_pool_managed();
        rt.block_on(client.prepare_for_borrow())
    }

    /// A rejected read-only `[MULTI, SET]` pipeline never opened a transaction, so
    /// it must not defer the pooled client's re-AUTH.
    #[test]
    fn rejected_read_only_multi_pipeline_does_not_defer_reauth() {
        let (_server, rt, mut client) = start_read_only_client();
        let mut pipeline = redis::pipe();
        pipeline.cmd("MULTI").cmd("SET").arg("k").arg("v");
        rt.block_on(client.send_pipeline(&pipeline, None, true, None, Default::default()))
            .expect_err("read-only mode rejects the batch");
        assert!(borrow_after_iam_rotation(&rt, client).is_err());
    }

    /// A rejected read-only `[SUBSCRIBE, SET]` batch never subscribed, so the
    /// pool's release reset must succeed instead of discarding the connection.
    #[rstest::rstest]
    fn rejected_read_only_subscribe_batch_keeps_connection_resettable(
        #[values(false, true)] atomic: bool,
    ) {
        let (_server, rt, mut client) = start_read_only_client();
        let mut batch = redis::pipe();
        batch
            .cmd("SUBSCRIBE")
            .arg("ch")
            .cmd("SET")
            .arg("k")
            .arg("v");
        let result = if atomic {
            rt.block_on(client.send_transaction(&batch, None, None, true))
        } else {
            rt.block_on(client.send_pipeline(&batch, None, true, None, Default::default()))
        };
        result.expect_err("read-only mode rejects the batch");
        rt.block_on(client.reset_connection_state(0)).unwrap();
    }

    /// A rejected read-only `MONITOR` never started monitoring, so the pool's
    /// release reset must succeed instead of discarding the connection.
    #[test]
    fn rejected_read_only_monitor_keeps_connection_resettable() {
        let (_server, rt, mut client) = start_read_only_client();
        rt.block_on(client.send_command(&mut redis::cmd("MONITOR"), None))
            .expect_err("read-only mode rejects MONITOR");
        rt.block_on(client.reset_connection_state(0)).unwrap();
    }

    #[test]
    fn kill_prevents_lazy_client_from_connecting() {
        // A command queued before close() must not open the lazy connection after kill().
        // Without the killed flag this would try to connect to the test client's dead port
        // and fail with a connection error, never with ClientClosed.
        let mut client = create_test_client();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            client.kill().await;
            let mut cmd = redis::cmd("PING");
            let err = client.send_command(&mut cmd, None).await.unwrap_err();
            assert!(
                matches!(err.kind(), redis::ErrorKind::ClientClosed),
                "expected ClientClosed, got {err}"
            );
        });
    }

    #[test]
    fn test_is_client_set_name_command() {
        // Create a mock client for testing
        let client = create_test_client();

        // Test valid CLIENT SETNAME command
        let mut cmd = Cmd::new();
        cmd.arg("CLIENT").arg("SETNAME").arg("test_client");
        assert!(client.is_client_set_name_command(&cmd));

        // Test CLIENT SETNAME with different case (should work due to case-insensitive comparison)
        let mut cmd = Cmd::new();
        cmd.arg("client").arg("setname").arg("test_client");
        assert!(client.is_client_set_name_command(&cmd));

        // Test CLIENT command without SETNAME
        let mut cmd = Cmd::new();
        cmd.arg("CLIENT").arg("INFO");
        assert!(!client.is_client_set_name_command(&cmd));

        // Test non-CLIENT command
        let mut cmd = Cmd::new();
        cmd.arg("SET").arg("key").arg("value");
        assert!(!client.is_client_set_name_command(&cmd));

        // Test CLIENT SETNAME without client name argument
        let mut cmd = Cmd::new();
        cmd.arg("CLIENT").arg("SETNAME");
        assert!(client.is_client_set_name_command(&cmd));

        // Test CLIENT only
        let mut cmd = Cmd::new();
        cmd.arg("CLIENT");
        assert!(!client.is_client_set_name_command(&cmd));
    }

    #[test]
    fn test_extract_client_name_from_client_set_name() {
        // Test detection of valid CLIENT SETNAME commands
        let client = create_test_client();

        // Test uppercase CLIENT SETNAME command
        let mut cmd = Cmd::new();
        cmd.arg("CLIENT").arg("SETNAME").arg("test_name");
        assert_eq!(
            client.extract_client_name_from_client_set_name(&cmd),
            Some("test_name".to_string())
        );
    }

    #[test]
    fn test_is_auth_command() {
        let client = create_test_client();

        // Test valid AUTH command with password
        let mut cmd = Cmd::new();
        cmd.arg("AUTH").arg("password123");
        assert!(client.is_auth_command(&cmd));

        // Test AUTH command with username and password
        let mut cmd = Cmd::new();
        cmd.arg("AUTH").arg("myuser").arg("password123");
        assert!(client.is_auth_command(&cmd));

        // Test non-AUTH command
        let mut cmd = Cmd::new();
        cmd.arg("SET").arg("key").arg("value");
        assert!(!client.is_auth_command(&cmd));
    }

    #[test]
    fn test_extract_auth_info() {
        let client = create_test_client();

        // Test AUTH with password only
        let mut cmd = Cmd::new();
        cmd.arg("AUTH").arg("password123");
        let (username, password) = client.extract_auth_info(&cmd);
        assert_eq!(username, None);
        assert_eq!(password, Some("password123".to_string()));

        // Test AUTH with username and password
        let mut cmd = Cmd::new();
        cmd.arg("AUTH").arg("myuser").arg("password123");
        let (username, password) = client.extract_auth_info(&cmd);
        assert_eq!(username, Some("myuser".to_string()));
        assert_eq!(password, Some("password123".to_string()));

        // Test AUTH with no arguments (invalid)
        let mut cmd = Cmd::new();
        cmd.arg("AUTH");
        let (username, password) = client.extract_auth_info(&cmd);
        assert_eq!(username, None);
        assert_eq!(password, None);
    }

    #[test]
    fn test_is_hello_command() {
        let client = create_test_client();

        // Test valid HELLO command
        let mut cmd = Cmd::new();
        cmd.arg("HELLO").arg("3");
        assert!(client.is_hello_command(&cmd));

        // Test HELLO with AUTH
        let mut cmd = Cmd::new();
        cmd.arg("HELLO")
            .arg("3")
            .arg("AUTH")
            .arg("user")
            .arg("pass");
        assert!(client.is_hello_command(&cmd));

        // Test non-HELLO command
        let mut cmd = Cmd::new();
        cmd.arg("PING");
        assert!(!client.is_hello_command(&cmd));
    }

    #[test]
    fn test_extract_hello_info() {
        let client = create_test_client();

        // Test HELLO 3
        let mut cmd = Cmd::new();
        cmd.arg("HELLO").arg("3");
        let (protocol, username, password, client_name) = client.extract_hello_info(&cmd);
        assert_eq!(protocol, Some(redis::ProtocolVersion::RESP3));
        assert_eq!(username, None);
        assert_eq!(password, None);
        assert_eq!(client_name, None);

        // Test HELLO 2
        let mut cmd = Cmd::new();
        cmd.arg("HELLO").arg("2");
        let (protocol, username, password, client_name) = client.extract_hello_info(&cmd);
        assert_eq!(protocol, Some(redis::ProtocolVersion::RESP2));
        assert_eq!(username, None);
        assert_eq!(password, None);
        assert_eq!(client_name, None);

        // Test HELLO 3 AUTH username password
        let mut cmd = Cmd::new();
        cmd.arg("HELLO")
            .arg("3")
            .arg("AUTH")
            .arg("myuser")
            .arg("mypass");
        let (protocol, username, password, client_name) = client.extract_hello_info(&cmd);
        assert_eq!(protocol, Some(redis::ProtocolVersion::RESP3));
        assert_eq!(username, Some("myuser".to_string()));
        assert_eq!(password, Some("mypass".to_string()));
        assert_eq!(client_name, None);

        // Test HELLO 3 SETNAME myclient
        let mut cmd = Cmd::new();
        cmd.arg("HELLO").arg("3").arg("SETNAME").arg("myclient");
        let (protocol, username, password, client_name) = client.extract_hello_info(&cmd);
        assert_eq!(protocol, Some(redis::ProtocolVersion::RESP3));
        assert_eq!(username, None);
        assert_eq!(password, None);
        assert_eq!(client_name, Some("myclient".to_string()));

        // Test HELLO 3 AUTH user pass SETNAME myclient
        let mut cmd = Cmd::new();
        cmd.arg("HELLO")
            .arg("3")
            .arg("AUTH")
            .arg("myuser")
            .arg("mypass")
            .arg("SETNAME")
            .arg("myclient");
        let (protocol, username, password, client_name) = client.extract_hello_info(&cmd);
        assert_eq!(protocol, Some(redis::ProtocolVersion::RESP3));
        assert_eq!(username, Some("myuser".to_string()));
        assert_eq!(password, Some("mypass".to_string()));
        assert_eq!(client_name, Some("myclient".to_string()));

        // Test HELLO with invalid protocol version
        let mut cmd = Cmd::new();
        cmd.arg("HELLO").arg("99");
        let (protocol, username, password, client_name) = client.extract_hello_info(&cmd);
        assert_eq!(protocol, None);
        assert_eq!(username, None);
        assert_eq!(password, None);
        assert_eq!(client_name, None);
    }

    // ===== Edge case tests for blocking command timeout detection =====

    #[test]
    fn test_blocking_command_infinite_block_returns_none() {
        // BLPOP key 0 — infinite block → no client timeout
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key").arg("0");
        assert_eq!(
            get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap(),
            None
        );

        // XREAD BLOCK 0 — infinite block
        let mut cmd = Cmd::new();
        cmd.arg("XREAD")
            .arg("BLOCK")
            .arg("0")
            .arg("STREAMS")
            .arg("s1")
            .arg("$");
        assert_eq!(
            get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap(),
            None
        );
    }

    #[test]
    fn test_blocking_timeout_extends_beyond_block_duration() {
        // BLPOP key 5 — blocks 5s, timeout should be 5s + extension
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key").arg("5");
        let result = get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap();
        let expected = Duration::from_secs_f64(5.0 + BLOCKING_CMD_TIMEOUT_EXTENSION);
        assert_eq!(result, Some(expected));
        assert!(expected > Duration::from_secs(5));
    }

    #[test]
    fn test_non_blocking_command_uses_default_timeout() {
        for cmd_name in &["SET", "GET", "DEL", "HGET", "LPUSH", "SADD", "PING"] {
            let mut cmd = Cmd::new();
            cmd.arg(*cmd_name).arg("key");
            let result = get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap();
            assert_eq!(
                result,
                Some(Duration::from_millis(1000)),
                "{cmd_name} should use default timeout"
            );
        }
    }

    #[test]
    fn test_waitaof_detected_as_blocking() {
        let mut cmd = Cmd::new();
        cmd.arg("WAITAOF").arg(1).arg(1).arg("3000");
        let expected = Duration::from_secs_f64(3.0 + BLOCKING_CMD_TIMEOUT_EXTENSION);
        assert_eq!(
            get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn test_wait_detected_as_blocking() {
        let mut cmd = Cmd::new();
        cmd.arg("WAIT").arg(1).arg("5000");
        let expected = Duration::from_secs_f64(5.0 + BLOCKING_CMD_TIMEOUT_EXTENSION);
        assert_eq!(
            get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn test_xread_without_block_is_not_blocking() {
        let mut cmd = Cmd::new();
        cmd.arg("XREAD")
            .arg("COUNT")
            .arg("10")
            .arg("STREAMS")
            .arg("s1")
            .arg("$");
        assert_eq!(
            get_request_timeout(&cmd, Duration::from_millis(1000)).unwrap(),
            Some(Duration::from_millis(1000))
        );
    }

    #[test]
    fn test_blocking_fractional_seconds() {
        let mut cmd = Cmd::new();
        cmd.arg("BLMPOP").arg("0.857").arg("key");
        let expected = Duration::from_secs_f64(0.857 + BLOCKING_CMD_TIMEOUT_EXTENSION);
        assert_eq!(
            get_request_timeout(&cmd, Duration::from_millis(100)).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn test_all_blocking_commands_detected() {
        let blocking_cmds: Vec<(&str, Vec<&str>)> = vec![
            ("BLPOP", vec!["key", "5"]),
            ("BRPOP", vec!["key", "5"]),
            ("BLMOVE", vec!["src", "dst", "LEFT", "RIGHT", "5"]),
            ("BZPOPMAX", vec!["key", "5"]),
            ("BZPOPMIN", vec!["key", "5"]),
            ("BRPOPLPUSH", vec!["src", "dst", "5"]),
            ("BLMPOP", vec!["5", "1", "key"]),
            ("BZMPOP", vec!["5", "1", "key", "MIN"]),
            ("WAIT", vec!["1", "5000"]),
            ("WAITAOF", vec!["1", "1", "5000"]),
        ];

        for (cmd_name, args) in blocking_cmds {
            let mut cmd = Cmd::new();
            cmd.arg(cmd_name);
            for a in &args {
                cmd.arg(*a);
            }
            let result = get_request_timeout(&cmd, Duration::from_millis(100)).unwrap();
            assert!(
                result.is_some(),
                "{cmd_name} should be detected as blocking"
            );
        }
    }

    #[test]
    fn test_is_reset_command() {
        let client = create_test_client();

        let mut cmd = Cmd::new();
        cmd.arg("RESET");
        assert!(client.is_reset_command(&cmd));

        let mut cmd = Cmd::new();
        cmd.arg("reset");
        assert!(client.is_reset_command(&cmd));

        let mut cmd = Cmd::new();
        cmd.arg("PING");
        assert!(!client.is_reset_command(&cmd));
    }

    #[test]
    fn test_is_blocking_command() {
        // Always-blocking commands
        let mut cmd = Cmd::new();
        cmd.arg("BLPOP").arg("key").arg("5");
        assert!(is_blocking_command(&cmd));

        let mut cmd = Cmd::new();
        cmd.arg("BRPOP").arg("key").arg("5");
        assert!(is_blocking_command(&cmd));

        let mut cmd = Cmd::new();
        cmd.arg("WAIT").arg("1").arg("5000");
        assert!(is_blocking_command(&cmd));

        // XREAD with BLOCK is blocking
        let mut cmd = Cmd::new();
        cmd.arg("XREAD")
            .arg("BLOCK")
            .arg("5000")
            .arg("STREAMS")
            .arg("s1")
            .arg("$");
        assert!(is_blocking_command(&cmd));

        // XREAD without BLOCK is NOT blocking
        let mut cmd = Cmd::new();
        cmd.arg("XREAD")
            .arg("COUNT")
            .arg("10")
            .arg("STREAMS")
            .arg("s1")
            .arg("$");
        assert!(!is_blocking_command(&cmd));

        // XREADGROUP with BLOCK is blocking
        let mut cmd = Cmd::new();
        cmd.arg("XREADGROUP")
            .arg("GROUP")
            .arg("g1")
            .arg("c1")
            .arg("BLOCK")
            .arg("0")
            .arg("STREAMS")
            .arg("s1")
            .arg(">");
        assert!(is_blocking_command(&cmd));

        // XREADGROUP without BLOCK is NOT blocking
        let mut cmd = Cmd::new();
        cmd.arg("XREADGROUP")
            .arg("GROUP")
            .arg("g1")
            .arg("c1")
            .arg("STREAMS")
            .arg("s1")
            .arg(">");
        assert!(!is_blocking_command(&cmd));

        // Non-blocking commands
        let mut cmd = Cmd::new();
        cmd.arg("GET").arg("key");
        assert!(!is_blocking_command(&cmd));

        let mut cmd = Cmd::new();
        cmd.arg("SET").arg("key").arg("value");
        assert!(!is_blocking_command(&cmd));
    }

    #[test]
    fn test_rdma_transfers_count_as_blocking() {
        for name in ["BLOB.RDMA_GET", "BLOB.RDMA_SET"] {
            let mut cmd = Cmd::new();
            cmd.arg(name)
                .arg("key")
                .arg("439041101")
                .arg("140229324210176");
            assert!(is_blocking_command(&cmd), "{name}");
            // The FFI hot path must agree without building a Cmd.
            assert!(
                is_blocking_command_name(name.as_bytes(), &[]),
                "{name} by name"
            );
            assert!(
                is_blocking_command_name(name.to_ascii_lowercase().as_bytes(), &[]),
                "{name} lowercased"
            );
        }

        // The TCP variants are ordinary round trips with a request timeout.
        for name in ["BLOB.TCP_GET", "BLOB.TCP_SET"] {
            let mut cmd = Cmd::new();
            cmd.arg(name);
            assert!(!is_blocking_command(&cmd), "{name}");
            assert!(!is_blocking_command_name(name.as_bytes(), &[]), "{name}");
        }
    }

    #[test]
    fn test_server_flagged_graph_commands_count_as_blocking() {
        // FalkorDB 6.2 flags exactly these six graph commands `blocking`
        // (checked with COMMAND INFO on 6.2.0 and 6.2.1;
        // `test_graph_blocking_list_matches_server_flags` checks it on a server).
        for name in [
            "GRAPH.QUERY",
            "GRAPH.RO_QUERY",
            "GRAPH.EXPLAIN",
            "GRAPH.PROFILE",
            "GRAPH.MEMORY",
            "GRAPH.RECORD",
        ] {
            let mut cmd = Cmd::new();
            cmd.arg(name).arg("g").arg("RETURN 1");
            assert!(is_blocking_command(&cmd), "{name}");
            assert!(
                is_blocking_command_name(name.as_bytes(), &[]),
                "{name} by name"
            );
            assert!(
                is_blocking_command_name(name.to_ascii_lowercase().as_bytes(), &[]),
                "{name} lowercased"
            );
        }

        // The other graph commands aren't flagged `blocking` by the server.
        for name in [
            "GRAPH.COPY",
            "GRAPH.DELETE",
            "GRAPH.CONSTRAINT",
            "GRAPH.LIST",
            "GRAPH.CONFIG",
            "GRAPH.UDF",
            "GRAPH.INFO",
        ] {
            let mut cmd = Cmd::new();
            cmd.arg(name).arg("g");
            assert!(!is_blocking_command(&cmd), "{name}");
            assert!(!is_blocking_command_name(name.as_bytes(), &[]), "{name}");
        }
    }

    #[test]
    fn test_graph_query_timeout_is_unchanged_by_blocking() {
        // Being on the blocking list must not drop the request timeout: every
        // blocking graph command still gets the client's configured timeout.
        let default_timeout = Duration::from_millis(250);
        for args in [
            &["GRAPH.QUERY", "g", "RETURN 1"][..],
            &["GRAPH.RO_QUERY", "g", "RETURN 1"],
            &["GRAPH.EXPLAIN", "g", "RETURN 1"],
            &["GRAPH.PROFILE", "g", "RETURN 1"],
            &["GRAPH.MEMORY", "USAGE", "g"],
            &["GRAPH.RECORD", "g", "RETURN 1"],
        ] {
            let mut cmd = Cmd::new();
            for arg in args {
                cmd.arg(*arg);
            }
            assert_eq!(
                get_request_timeout(&cmd, default_timeout).unwrap(),
                Some(default_timeout),
                "{}",
                args[0]
            );
        }
    }

    #[test]
    fn test_is_blocking_command_name() {
        // Direct cases.
        assert!(is_blocking_command_name(b"BLPOP", &[]));
        assert!(!is_blocking_command_name(b"GET", &[]));

        // XREAD/XREADGROUP block only when a BLOCK token is present in args.
        let streams: Vec<Vec<u8>> = vec![b"STREAMS".to_vec(), b"s".to_vec(), b"$".to_vec()];
        assert!(!is_blocking_command_name(b"XREAD", &streams));
        let with_block: Vec<Vec<u8>> = vec![
            b"BLOCK".to_vec(),
            b"0".to_vec(),
            b"STREAMS".to_vec(),
            b"s".to_vec(),
            b"$".to_vec(),
        ];
        assert!(is_blocking_command_name(b"XREAD", &with_block));

        // Case-insensitive on both the command name and the BLOCK token.
        assert!(is_blocking_command_name(b"blpop", &[]));
        let with_block_lower: Vec<Vec<u8>> =
            vec![b"block".to_vec(), b"0".to_vec(), b"STREAMS".to_vec()];
        assert!(is_blocking_command_name(b"xread", &with_block_lower));

        // Behavioral parity with `is_blocking_command` over a representative table.
        // Each entry: (name, args, expected). `expected` is written out explicitly
        // (rather than comparing `via_cmd == via_name`) so that a regression in
        // either function's match arms is caught: for every non-XREAD/XREADGROUP
        // name, `is_blocking_command` just forwards to `is_blocking_command_name`,
        // so comparing the two outputs to each other can never fail if a command
        // is accidentally dropped from `is_blocking_command_name`'s match arms —
        // both sides would agree on the same (wrong) answer.
        let table: &[(&str, &[&str], bool)] = &[
            ("BLPOP", &["key", "0"], true),
            ("BRPOP", &["key", "5"], true),
            ("BLMOVE", &["src", "dst", "LEFT", "RIGHT", "0"], true),
            ("BRPOPLPUSH", &["src", "dst", "0"], true),
            ("BLMPOP", &["0", "1", "key", "LEFT"], true),
            ("BZPOPMIN", &["key", "0"], true),
            ("BZPOPMAX", &["key", "0"], true),
            ("BZMPOP", &["0", "1", "key", "MIN"], true),
            ("WAIT", &["0", "100"], true),
            ("WAITAOF", &["0", "0", "100"], true),
            ("XREAD", &["STREAMS", "s", "$"], false),
            ("XREAD", &["BLOCK", "0", "STREAMS", "s", "$"], true),
            (
                "XREADGROUP",
                &["GROUP", "g", "c", "STREAMS", "s", ">"],
                false,
            ),
            (
                "XREADGROUP",
                &["GROUP", "g", "c", "BLOCK", "0", "STREAMS", "s", ">"],
                true,
            ),
            ("GET", &["key"], false),
            ("SET", &["key", "value"], false),
            ("LPUSH", &["key", "value"], false),
        ];
        for (name, args, expected) in table {
            let mut cmd = Cmd::new();
            cmd.arg(*name);
            for a in *args {
                cmd.arg(*a);
            }
            let via_cmd = is_blocking_command(&cmd);
            let arg_vecs: Vec<Vec<u8>> = args.iter().map(|a| a.as_bytes().to_vec()).collect();
            let via_name = is_blocking_command_name(name.as_bytes(), &arg_vecs);
            assert_eq!(
                via_cmd, *expected,
                "is_blocking_command mismatch for {name} {args:?}: got {via_cmd}, expected {expected}"
            );
            assert_eq!(
                via_name, *expected,
                "is_blocking_command_name mismatch for {name} {args:?}: got {via_name}, expected {expected}"
            );
        }
    }

    /// Sets fake AWS credentials so `IAMTokenManager::new` can locally sign a SigV4
    /// token without reaching real AWS (same approach as `iam::tests::setup_test_credentials`).
    fn setup_test_credentials() {
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test_access_key");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test_secret_key");
            std::env::set_var("AWS_SESSION_TOKEN", "test_session_token");
        }
    }

    #[tokio::test]
    async fn test_iam_token_manager_username_accessor_returns_configured_username() {
        setup_test_credentials();

        let manager = crate::iam::IAMTokenManager::new(
            "test-cluster".to_string(),
            "iam-test-user".to_string(),
            "us-east-1".to_string(),
            crate::iam::ServiceType::ElastiCache,
            None,
            None,
        )
        .await
        .expect("IAMTokenManager creation should succeed with fake credentials");

        assert_eq!(manager.username(), "iam-test-user");
    }

    #[tokio::test]
    #[cfg(feature = "proto")]
    async fn test_client_iam_token_manager_accessor() {
        setup_test_credentials();

        // With IAM configured, Client::new should populate the IAM token manager,
        // and the new accessor should expose it (used by scoped connections to
        // authenticate as the IAM identity instead of running unauthenticated).
        let iam_request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            // IAM auth requires TLS (an IAM token must never traverse plaintext).
            tls_mode: Some(TlsMode::SecureTls),
            authentication_info: Some(crate::client::types::AuthenticationInfo {
                username: Some("iam-test-user".to_string()),
                password: None,
                iam_config: Some(crate::client::types::IamAuthenticationConfig {
                    cluster_name: "test-cluster".to_string(),
                    region: "us-east-1".to_string(),
                    service_type: crate::iam::ServiceType::ElastiCache,
                    refresh_interval_seconds: None,
                    credentials_provider: None,
                }),
            }),
            ..Default::default()
        };

        let client = Client::new(iam_request, None)
            .await
            .expect("lazy client creation with IAM config should succeed");

        let manager = client
            .iam_token_manager()
            .expect("iam_token_manager() should return Some when IAM is configured");
        assert_eq!(manager.username(), "iam-test-user");

        // Without IAM configured, the accessor should return None.
        let non_iam_request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            ..Default::default()
        };
        let non_iam_client = Client::new(non_iam_request, None)
            .await
            .expect("lazy client creation without IAM config should succeed");
        assert!(
            non_iam_client.iam_token_manager().is_none(),
            "iam_token_manager() should return None when IAM is not configured"
        );
    }

    /// A background-connecting request to a port nothing listens on.
    fn refused_background_request() -> ConnectionRequest {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: listener.local_addr().unwrap().port(),
                unix_socket_path: None,
            }],
            connect_in_background: true,
            ..Default::default()
        }
    }

    /// Polls until a command reports a failed background attempt.
    async fn wait_for_failed_attempt(client: &mut Client) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !client
            .send_command(&mut redis::cmd("PING"), None)
            .await
            .unwrap_err()
            .to_string()
            .contains("last attempt")
        {
            assert!(std::time::Instant::now() < deadline, "no failed attempt");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "proto")]
    async fn test_background_connect_releases_the_client_when_dropped() {
        setup_test_credentials();
        let request = ConnectionRequest {
            // 10 s before the next attempt, while the client is dropped.
            connection_retry_strategy: Some(crate::client::types::ConnectionRetryStrategy {
                exponent_base: 2,
                factor: 5_000,
                number_of_retries: 1,
                jitter_percent: Some(0),
            }),
            tls_mode: Some(TlsMode::SecureTls),
            authentication_info: Some(crate::client::types::AuthenticationInfo {
                username: Some("iam-test-user".to_string()),
                password: None,
                iam_config: Some(crate::client::types::IamAuthenticationConfig {
                    cluster_name: "test-cluster".to_string(),
                    region: "us-east-1".to_string(),
                    service_type: crate::iam::ServiceType::ElastiCache,
                    refresh_interval_seconds: None,
                    credentials_provider: None,
                }),
            }),
            ..refused_background_request()
        };
        let mut client = Client::new(request, None).await.unwrap();
        let shared = Arc::downgrade(&client.shared);
        let manager = Arc::downgrade(client.iam_token_manager().unwrap());
        wait_for_failed_attempt(&mut client).await;
        drop(client);
        // A task holding either would keep retrying or refreshing the IAM token.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while shared.strong_count() + manager.strong_count() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the task kept the client"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn test_last_attempt_error_is_one_line_without_trailing_whitespace() {
        use super::{MAX_LAST_ERROR_LEN, last_attempt_error};
        // The standalone connect error's Debug text ends each node's entry in a newline.
        assert_eq!(
            last_attempt_error("Received errors:\na: refused\nb: refused\n"),
            "Received errors: a: refused b: refused"
        );
        // The cap can also cut right after a newline.
        let long = format!(
            "{}\n{}",
            "x".repeat(MAX_LAST_ERROR_LEN - 1),
            "y".repeat(100)
        );
        assert_eq!(
            last_attempt_error(&long),
            "x".repeat(MAX_LAST_ERROR_LEN - 1)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "proto")]
    async fn test_background_connect_keeps_no_cert_material_from_a_discarded_attempt() {
        // Static discovery builds a client for the refused node, then the attempt
        // discards it for having no live node.
        let request = ConnectionRequest {
            node_discovery_mode: crate::client::NodeDiscoveryMode::Static,
            ..refused_background_request()
        };
        let mut client = Client::new(request, None).await.unwrap();
        wait_for_failed_attempt(&mut client).await;
        assert!(
            client.cert_material.get().is_none(),
            "a discarded attempt left its cert material"
        );
    }

    /// Answer every command the way a primary would, well enough for a standalone or
    /// cluster client to connect and send: `PING` gets `PONG`, `INFO` reports the
    /// master role, `CLUSTER` (SLOTS) maps every slot to this server, and anything
    /// else gets `OK`.
    async fn serve_as_a_primary(listener: tokio::net::TcpListener) {
        serve_as_a_primary_holding(listener, None).await
    }

    /// Lets a test hold one command's reply: the server signals `received` when
    /// a command named `name` arrives (`name` can also be a command and its
    /// subcommand, such as `CLIENT SETNAME`), then waits for `release` before replying.
    /// It signals `closed` if the client closes the connection meanwhile.
    struct HeldReply {
        name: &'static [u8],
        received: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
        closed: std::sync::Arc<tokio::sync::Notify>,
    }

    /// [`serve_as_a_primary`], except that the reply to `held`'s command waits
    /// until the test releases it.
    async fn serve_as_a_primary_holding(
        listener: tokio::net::TcpListener,
        held: Option<HeldReply>,
    ) {
        serve_as_a_primary_with(listener, held, None).await
    }

    /// [`serve_as_a_primary`], except that the command `queued` names gets
    /// `QUEUED`, as it would inside a transaction the server has open.
    async fn serve_as_a_primary_queuing(listener: tokio::net::TcpListener, queued: &'static [u8]) {
        serve_as_a_primary_with(listener, None, Some(queued)).await
    }

    /// [`serve_as_a_primary`], except that `INFO` reports the replica role, after
    /// `info_delay`.
    async fn serve_as_a_replica(listener: tokio::net::TcpListener, info_delay: Duration) {
        serve_as_a_node(listener, REPLICA_INFO, info_delay, None, None).await
    }

    const PRIMARY_INFO: &[u8] = b"$13\r\nrole:master\r\n\r\n";
    const REPLICA_INFO: &[u8] = b"$12\r\nrole:slave\r\n\r\n";

    /// [`serve_as_a_primary`], holding `held`'s reply and queuing `queued`.
    async fn serve_as_a_primary_with(
        listener: tokio::net::TcpListener,
        held: Option<HeldReply>,
        queued: Option<&'static [u8]>,
    ) {
        serve_as_a_node(listener, PRIMARY_INFO, Duration::ZERO, held, queued).await
    }

    /// Answer every command as a node whose `INFO` reply is `info`, sent after
    /// `info_delay`; see [`serve_as_a_primary`].
    async fn serve_as_a_node(
        listener: tokio::net::TcpListener,
        info: &'static [u8],
        info_delay: Duration,
        held: Option<HeldReply>,
        queued: Option<&'static [u8]>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let held = held.map(std::sync::Arc::new);
        let port = listener.local_addr().unwrap().port();
        let slots: std::sync::Arc<[u8]> =
            format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n")
                .into_bytes()
                .into();
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let held = held.clone();
            let slots = slots.clone();
            tokio::spawn(async move {
                let mut pending = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(read @ 1..) = socket.read(&mut chunk).await {
                    pending.extend_from_slice(&chunk[..read]);
                    while let Some((args, used)) = first_command(&pending) {
                        pending.drain(..used);
                        let upper = args[0].to_ascii_uppercase();
                        // A held name is a command, or a command and its subcommand.
                        let words = args[..args.len().min(2)].join(&b' ').to_ascii_uppercase();
                        if let Some(held) =
                            held.as_ref().filter(|h| h.name == upper || h.name == words)
                        {
                            held.received.notify_one();
                            // Keep reading while the reply is held, so a close is seen.
                            loop {
                                tokio::select! {
                                    _ = held.release.notified() => break,
                                    read = socket.read(&mut chunk) => match read {
                                        Ok(read @ 1..) => pending.extend_from_slice(&chunk[..read]),
                                        _ => {
                                            held.closed.notify_one();
                                            return;
                                        }
                                    },
                                }
                            }
                        }
                        if upper == b"INFO" {
                            tokio::time::sleep(info_delay).await;
                        }
                        let reply: &[u8] = match upper.as_slice() {
                            name if Some(name) == queued => b"+QUEUED\r\n",
                            b"PING" => b"+PONG\r\n",
                            b"INFO" => info,
                            b"CLUSTER" => &slots,
                            _ => b"+OK\r\n",
                        };
                        if socket.write_all(reply).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    }

    /// The arguments of the first whole RESP command in `bytes`, and how many bytes
    /// the command takes, or `None` until all of it has arrived.
    fn first_command(bytes: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
        fn line(bytes: &[u8], at: usize) -> Option<(&[u8], usize)> {
            let end = at + bytes.get(at..)?.windows(2).position(|w| w == b"\r\n")?;
            Some((&bytes[at..end], end + 2))
        }
        fn number(text: &[u8]) -> usize {
            std::str::from_utf8(text).unwrap().parse().unwrap()
        }
        let (header, mut at) = line(bytes, 0)?;
        let mut args = Vec::new();
        for _ in 0..number(&header[1..]) {
            let (length, start) = line(bytes, at)?;
            let end = start + number(&length[1..]);
            if bytes.len() < end + 2 {
                return None;
            }
            args.push(bytes[start..end].to_vec());
            at = end + 2;
        }
        (!args.is_empty()).then_some((args, at))
    }

    /// A standalone command's in-flight slot is owned by the request future and
    /// released when the send returns, even while the caller keeps its `Cmd`; and
    /// a reused `Cmd` starts each send with reset watchdog diagnostics (the
    /// per-command `Cmd` clone that used to reset them is gone).
    #[tokio::test]
    async fn standalone_send_releases_its_slot_and_resets_watchdog_fields() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_as_a_primary(listener));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            ..Default::default()
        };
        use std::sync::atomic::Ordering;
        let mut client = Client::new(request, None).await.expect("connects");
        let limit = client.available_inflight_count();

        let mut cmd = redis::cmd("SET");
        cmd.arg("key").arg("value");
        // Leftovers from an earlier attempt must not leak into this send: a stale
        // retry count, and a tracker holding another counter's slot.
        cmd.watchdog_retry_count.store(7, Ordering::Relaxed);
        let other = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(1));
        cmd.set_inflight_tracker(
            redis::cluster_async::InflightRequestTracker::try_new(other.clone()).unwrap(),
        );
        assert_eq!(other.load(Ordering::Relaxed), 0);
        for _ in 0..3 {
            let reply = client.send_command(&mut cmd, None).await;
            assert_eq!(reply, Ok(redis::Value::Okay));
            assert_eq!(
                client.available_inflight_count(),
                limit,
                "the slot is released when the send returns, not when the Cmd drops"
            );
            assert_eq!(cmd.watchdog_retry_count.load(Ordering::Relaxed), 0);
            assert_eq!(
                other.load(Ordering::Relaxed),
                1,
                "a stale tracker on a reused Cmd is released by the standalone send"
            );
        }
    }

    /// A lazy client's first connect is bounded like an eager creation, and the commands
    /// queued behind it share it: against a server that accepts the connection but never
    /// answers INFO REPLICATION, or a port nothing listens on, every queued command fails with
    /// the attempt's error once it gives up, instead of each running an attempt in turn. A
    /// command sent after that starts a new attempt.
    #[rstest::rstest]
    #[tokio::test]
    async fn commands_queued_on_a_lazy_connect_share_its_failure(
        #[values(true, false)] server_listens: bool,
    ) {
        use std::sync::Arc;
        use std::time::Instant;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        if server_listens {
            tokio::spawn(serve_as_a_primary_holding(
                listener,
                Some(HeldReply {
                    name: b"INFO",
                    received: Arc::new(Notify::new()),
                    release: Arc::new(Notify::new()),
                    closed: Arc::new(Notify::new()),
                }),
            ));
        } else {
            drop(listener);
        }
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            ..Default::default()
        };
        let bound = super::creation_timeout(&request);
        let client = Client::new(request, None).await.expect("a lazy client");
        let ping = |mut client: Client| async move {
            let started = Instant::now();
            let reply = client.send_command(&mut redis::cmd("PING"), None).await;
            (reply.map_err(|err| err.to_string()), started.elapsed())
        };

        let queued: Vec<_> = (0..3).map(|_| tokio::spawn(ping(client.clone()))).collect();
        let replies = tokio::time::timeout(bound * 4, futures::future::join_all(queued))
            .await
            .expect("the lazy connect gives up");
        let replies: Vec<_> = replies.into_iter().map(Result::unwrap).collect();
        let (first, first_elapsed) = &replies[0];
        assert!(first.is_err(), "PING without a connection: {first:?}");
        if server_listens {
            assert!(
                *first_elapsed >= bound,
                "gave up after {first_elapsed:?}, before the {bound:?} bound"
            );
        }
        for (reply, elapsed) in &replies {
            assert_eq!(
                reply, first,
                "every queued command fails with the attempt's error"
            );
            assert!(
                *elapsed <= bound + Duration::from_millis(500),
                "failed after {elapsed:?}, beyond one attempt's {bound:?} bound"
            );
        }

        let (reply, elapsed) = ping(client.clone()).await;
        assert!(reply.is_err(), "PING without a connection: {reply:?}");
        if server_listens {
            assert!(
                elapsed >= bound,
                "failed after {elapsed:?}: a later command makes its own attempt"
            );
        }
    }

    /// A lazy connect that gives up closes the connection it opened: a server that never
    /// answers the creation's INFO REPLICATION (standalone), or the cluster connection check's
    /// PING, READONLY (when reading from replicas), the management connection's CLIENT SETNAME
    /// or CLUSTER SLOTS, is not left holding a socket per attempt.
    #[rstest::rstest]
    #[case(false, &b"INFO"[..])]
    #[case(true, &b"PING"[..])]
    #[case(true, &b"READONLY"[..])]
    #[case(true, &b"CLIENT SETNAME"[..])]
    #[case(true, &b"CLUSTER"[..])]
    #[tokio::test]
    async fn timed_out_lazy_connect_closes_its_connection(
        #[case] cluster: bool,
        #[case] unanswered: &'static [u8],
    ) {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let closed = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: unanswered,
                received: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                closed: closed.clone(),
            }),
        ));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            cluster_mode_enabled: cluster,
            lazy_connect: true,
            // The connection check sends READONLY only when reading from replicas.
            read_from: (unanswered == b"READONLY").then_some(ReadFrom::PreferReplica),
            ..Default::default()
        };
        let bound = super::creation_timeout(&request);
        let mut client = Client::new(request, None).await.expect("a lazy client");

        let reply = tokio::time::timeout(
            bound * 2,
            client.send_command(&mut redis::cmd("PING"), None),
        )
        .await
        .expect("the lazy connect gives up");
        assert!(reply.is_err(), "PING without a connection: {reply:?}");
        tokio::time::timeout(Duration::from_secs(1), closed.notified())
            .await
            .expect("the attempt that gave up closes its connection");
    }

    /// A creation that gives up closes every node it collected, including one whose first
    /// connect failed and whose redial waits on its PING probe, so that node's socket and
    /// reconnect task do not outlive the creation. Nodes are collected in address order, so
    /// the redialling node is either collected already or still waiting behind the other one.
    #[rstest::rstest]
    #[tokio::test]
    async fn creation_that_gives_up_closes_a_redialling_node(
        #[values(false, true)] redialled_first: bool,
    ) {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::Notify;
        let address = |listener: &tokio::net::TcpListener| NodeAddress {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().unwrap().port(),
            unix_socket_path: None,
        };
        // The first node never answers INFO REPLICATION, so the creation gives up.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addresses = vec![address(&silent)];
        tokio::spawn(serve_as_a_primary_holding(
            silent,
            Some(HeldReply {
                name: b"INFO",
                received: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                closed: Arc::new(Notify::new()),
            }),
        ));
        // The second refuses its first two connections, so its first connect fails, and its
        // redial reaches the third, which never answers the PING probe.
        let redialled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut addresses = [addresses, vec![address(&redialled)]].concat();
        if redialled_first {
            addresses.reverse();
        }
        let (probed, closed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let held = HeldReply {
            name: b"PING",
            received: probed.clone(),
            release: Arc::new(Notify::new()),
            closed: closed.clone(),
        };
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = redialled.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut pending, mut chunk) = (Vec::new(), [0u8; 4096]);
                    while let Ok(read @ 1..) = socket.read(&mut chunk).await {
                        pending.extend_from_slice(&chunk[..read]);
                        while let Some((_, used)) = first_command(&pending) {
                            pending.drain(..used);
                            let refusal = b"-NOAUTH Authentication required.\r\n";
                            if socket.write_all(refusal).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
            serve_as_a_primary_holding(redialled, Some(held)).await
        });
        let request = ConnectionRequest {
            addresses,
            ..Default::default()
        };

        let creation = tokio::spawn(Client::new(request, None));
        tokio::time::timeout(Duration::from_secs(5), probed.notified())
            .await
            .expect("the redial sends its PING probe");
        let created = creation.await.expect("the creation does not panic");
        assert!(created.is_err(), "the creation gives up");
        tokio::time::timeout(Duration::from_secs(1), closed.notified())
            .await
            .expect("the redialling node is closed");
    }

    /// A request that `kill()` cuts off fails as a closed client on every send path, not
    /// as a disconnect the client would reconnect from.
    #[rstest::rstest]
    #[case(false, "command")]
    #[case(false, "pipeline")]
    #[case(false, "transaction")]
    #[case(false, "script")]
    #[case(true, "command")]
    #[case(true, "pipeline")]
    #[case(true, "transaction")]
    #[case(true, "script")]
    #[case(true, "scan")]
    #[tokio::test]
    async fn request_cut_off_by_kill_fails_as_client_closed(
        #[case] cluster: bool,
        #[case] path: &str,
    ) {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: match path {
                    "transaction" => &b"EXEC"[..],
                    "script" => &b"EVALSHA"[..],
                    "scan" => &b"SCAN"[..],
                    _ => &b"SET"[..],
                },
                received: received.clone(),
                release: Arc::new(Notify::new()),
                closed: Arc::new(Notify::new()),
            }),
        ));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            cluster_mode_enabled: cluster,
            // Far longer than the test holds the reply, so only the kill ends it.
            request_timeout: Some(30_000),
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("connects");

        let mut sender = client.clone();
        let path = path.to_string();
        let request = tokio::spawn(async move {
            let mut set = redis::cmd("SET");
            set.arg("key").arg("value");
            let mut batch = redis::pipe();
            batch.add_command(set.clone());
            match path.as_str() {
                "command" => sender.send_command(&mut set, None).await,
                // Not raising: a cluster batch then returns the cut-off command as a value.
                "pipeline" => {
                    sender
                        .send_pipeline(
                            &batch,
                            None,
                            false,
                            None,
                            redis::PipelineRetryStrategy::default(),
                        )
                        .await
                }
                "transaction" => {
                    batch.atomic();
                    sender.send_transaction(&batch, None, None, true).await
                }
                "script" => sender.invoke_script("hash", &vec![], &vec![], None).await,
                _ => {
                    sender
                        .cluster_scan(&redis::ScanStateRC::new(), Default::default())
                        .await
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(10), received.notified())
            .await
            .expect("the server receives the request");

        client.kill().await;
        let reply = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("the kill ends the request")
            .expect("the request task does not panic");
        assert_eq!(
            reply.map_err(|err| err.kind()),
            Err(redis::ErrorKind::ClientClosed)
        );
    }

    /// A request that `kill()` cuts off is logged as the close it is, not as a node failure:
    /// the user closed the client, so nothing is logged at warning level.
    #[rstest::rstest]
    #[tokio::test]
    async fn request_cut_off_by_kill_logs_no_warning(#[values(false, true)] cluster: bool) {
        use std::sync::{Arc, Mutex};
        use tokio::sync::Notify;
        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: b"BLPOP",
                received: received.clone(),
                release: Arc::new(Notify::new()),
                closed: Arc::new(Notify::new()),
            }),
        ));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            cluster_mode_enabled: cluster,
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("connects");
        let mut sender = client.clone();
        let blpop = tokio::spawn(async move {
            sender
                .send_command(redis::cmd("BLPOP").arg("key").arg(0), None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), received.notified())
            .await
            .expect("the server receives the BLPOP");

        // This test's tasks, the client's included, run on this thread.
        let capture = Capture::default();
        let writer = capture.clone();
        let _logs = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish(),
        );
        client.kill().await;
        let reply = tokio::time::timeout(Duration::from_secs(5), blpop)
            .await
            .expect("the kill ends the BLPOP")
            .expect("the BLPOP task does not panic");
        assert_eq!(
            reply.map_err(|err| err.kind()),
            Err(redis::ErrorKind::ClientClosed)
        );
        let logged = String::from_utf8_lossy(&capture.0.lock().unwrap()).into_owned();
        assert!(logged.is_empty(), "a close logged a warning: {logged}");
    }

    /// A pool owns its clients, so killing a pool-managed client, as closing a borrower's
    /// handle does, leaves the connection the pool lends on open.
    #[rstest::rstest]
    #[tokio::test]
    async fn kill_leaves_a_pool_managed_client_connected(#[values(false, true)] cluster: bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_as_a_primary(listener));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            cluster_mode_enabled: cluster,
            ..Default::default()
        };
        let mut client = Client::new(request, None).await.expect("connects");
        client.mark_pool_managed();
        client.kill().await;
        let reply = client.send_command(&mut redis::cmd("PING"), None).await;
        assert!(reply.is_ok(), "PING after a borrower's close: {reply:?}");
    }

    /// `kill()` lets a request counted with `track_request` end before it closes the
    /// connections, so the request gets its reply instead of failing as closed, also when it
    /// still has to make a lazy client's first connect.
    #[rstest::rstest]
    #[tokio::test]
    async fn kill_waits_for_a_tracked_request(#[values(false, true)] lazy_connect: bool) {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: b"SET",
                received: received.clone(),
                release: release.clone(),
                closed: Arc::new(Notify::new()),
            }),
        ));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            lazy_connect,
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("a client");
        let mut sender = client.clone();
        let tracked = client.track_request();
        let set = tokio::spawn(async move {
            let _tracked = tracked;
            sender
                .send_command(redis::cmd("SET").arg("key").arg("value"), None)
                .await
        });

        // Polled once, before the SET goes out: the kill waits for it.
        let kill = client.kill();
        tokio::pin!(kill);
        assert!(futures::poll!(&mut kill).is_pending());
        tokio::time::timeout(Duration::from_secs(10), received.notified())
            .await
            .expect("the server receives the SET");
        release.notify_one();
        let reply = tokio::time::timeout(Duration::from_secs(5), set)
            .await
            .expect("the SET gets its reply")
            .expect("the SET task does not panic");
        assert_eq!(reply, Ok(redis::Value::Okay));
        tokio::time::timeout(Duration::from_secs(1), kill)
            .await
            .expect("the kill ends once the SET has");
    }

    /// A lazy client's first command waits for its config subscriptions only as long as an
    /// eager creation would, so a subscription the server never confirms holds neither the
    /// command nor a `kill()` waiting for it forever.
    #[tokio::test]
    async fn kill_waits_for_lazy_subscriptions_only_until_the_creation_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Answers SUBSCRIBE with OK, never with a subscription confirmation.
        tokio::spawn(serve_as_a_primary(listener));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            protocol: Some(redis::ProtocolVersion::RESP3),
            pubsub_subscriptions: Some(std::collections::HashMap::from([(
                redis::PubSubSubscriptionKind::Exact,
                std::collections::HashSet::from([b"never-confirmed".to_vec()]),
            )])),
            ..Default::default()
        };
        let bound = super::creation_timeout(&request);
        let client = Client::new(request, None).await.expect("a lazy client");
        let mut sender = client.clone();
        let tracked = client.track_request();
        tokio::spawn(async move {
            let _tracked = tracked;
            sender.send_command(&mut redis::cmd("PING"), None).await
        });

        tokio::time::timeout(bound * 3, client.kill())
            .await
            .expect("the kill ends once the subscription wait gives up");
    }

    /// A command waiting on a lazy client's first connect fails as closed once `kill()` has
    /// run, not with the error of the attempt it waited through.
    #[tokio::test]
    async fn kill_during_a_lazy_connect_fails_its_command_as_closed() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        // The attempt waits on INFO REPLICATION until it gives up.
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: b"INFO",
                received: received.clone(),
                release: Arc::new(Notify::new()),
                closed: Arc::new(Notify::new()),
            }),
        ));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            ..Default::default()
        };
        let bound = super::creation_timeout(&request);
        let client = Client::new(request, None).await.expect("a lazy client");
        let mut sender = client.clone();
        let ping =
            tokio::spawn(async move { sender.send_command(&mut redis::cmd("PING"), None).await });
        tokio::time::timeout(Duration::from_secs(10), received.notified())
            .await
            .expect("the attempt sends INFO");

        // Polled once: the kill is marked, and it waits for the attempt.
        let kill = client.kill();
        tokio::pin!(kill);
        assert!(futures::poll!(&mut kill).is_pending());
        let reply = tokio::time::timeout(bound * 2, ping)
            .await
            .expect("the attempt gives up")
            .expect("the PING task does not panic");
        assert_eq!(
            reply.map_err(|err| err.kind()),
            Err(redis::ErrorKind::ClientClosed)
        );
        tokio::time::timeout(Duration::from_secs(1), kill)
            .await
            .expect("the kill ends with the attempt");
    }

    /// The standalone request future holds its in-flight slot for as long as the
    /// request is outstanding, not only up to the write: while the server holds
    /// the reply one slot is taken, and it comes back once the reply arrives.
    #[tokio::test]
    async fn standalone_send_holds_its_slot_while_the_reply_is_outstanding() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: b"SET",
                received: received.clone(),
                release: release.clone(),
                closed: Arc::new(Notify::new()),
            }),
        ));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            // Far longer than the test holds the reply, so the request cannot
            // time out and release its slot early.
            request_timeout: Some(30_000),
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("connects");
        let limit = client.available_inflight_count();

        let mut sender = client.clone();
        let request = tokio::spawn(async move {
            let mut cmd = redis::cmd("SET");
            cmd.arg("key").arg("value");
            sender.send_command(&mut cmd, None).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), received.notified())
            .await
            .expect("the server receives the SET");
        assert_eq!(
            client.available_inflight_count(),
            limit - 1,
            "the slot is held while the reply is outstanding"
        );

        release.notify_one();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(10), request)
            .await
            .expect("the reply arrives once released")
            .expect("the request task does not panic");
        assert_eq!(reply, Ok(redis::Value::Okay));
        assert_eq!(
            client.available_inflight_count(),
            limit,
            "the slot is released once the reply arrives"
        );
    }

    /// A send that failed on a connection the client already replaced reports a
    /// reconnect that must leave the replacement alone. Needs the internal API: a
    /// late report can't be ordered after the replacement from outside. A-B:
    /// without the `Arc::ptr_eq` check, the stale report replaces it.
    #[tokio::test]
    async fn stale_reconnect_keeps_replacement() {
        use super::reconnecting_connection::{ReconnectReason, ReconnectingConnection};
        use redis::aio::ConnectionLike;
        use tokio::sync::Notify;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: b"BLPOP",
                received: received.clone(),
                release: release.clone(),
                closed: Arc::new(Notify::new()),
            }),
        ));
        let address = NodeAddress {
            host: "127.0.0.1".to_string(),
            port,
            unix_socket_path: None,
        };
        let Ok(connection) = ReconnectingConnection::new(
            &address,
            redis::RetryStrategy::default(),
            redis::RedisConnectionInfo::default(),
            TlsMode::NoTls,
            None,
            false,
            Duration::from_secs(5),
            None,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        else {
            panic!("connects");
        };

        let replaced = connection.try_get_live().expect("connected");
        connection.reconnect_if_current(ReconnectReason::ConnectionDropped, &replaced);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let replacement = loop {
            if let Some(live) = connection.try_get_live() {
                break live;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the reconnect never installed a replacement"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(!Arc::ptr_eq(&replacement, &replaced));

        let in_flight = replacement.clone();
        let blpop = tokio::spawn(async move {
            in_flight
                .send_packed_command(redis::cmd("BLPOP").arg("key").arg(0))
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), received.notified())
            .await
            .expect("the server receives the BLPOP");

        connection.reconnect_if_current(ReconnectReason::ConnectionDropped, &replaced);
        release.notify_one();
        let reply = tokio::time::timeout(Duration::from_secs(10), blpop)
            .await
            .expect("the BLPOP returns")
            .expect("the BLPOP task does not panic");
        assert_eq!(reply, Ok(redis::Value::Okay));
        assert!(!replacement.is_closed());
        assert!(
            connection
                .try_get_live()
                .is_some_and(|live| Arc::ptr_eq(&live, &replacement)),
            "the replacement is still installed"
        );
    }

    /// A reconnect whose post-connect `PING` is held by the peer must time out
    /// and dial again. The second held `PING` shows the first probe timed out
    /// and the reconnect loop retried instead of waiting on the reply forever.
    #[tokio::test]
    async fn reconnect_probe_times_out_and_retries() {
        use super::reconnecting_connection::{ReconnectReason, ReconnectingConnection};
        use tokio::sync::Notify;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Notify::new());
        tokio::spawn(serve_as_a_primary_holding(
            listener,
            Some(HeldReply {
                name: b"PING",
                received: received.clone(),
                release: Arc::new(Notify::new()),
            }),
        ));
        let address = NodeAddress {
            host: "127.0.0.1".to_string(),
            port,
            unix_socket_path: None,
        };
        let Ok(connection) = ReconnectingConnection::new(
            &address,
            redis::RetryStrategy::default(),
            redis::RedisConnectionInfo::default(),
            TlsMode::NoTls,
            None,
            false,
            Duration::from_millis(300),
            None,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        else {
            panic!("connects");
        };
        let initial = connection.try_get_live().expect("connected");
        connection.reconnect_if_current(ReconnectReason::ConnectionDropped, &initial);
        for probe in ["first", "second"] {
            tokio::time::timeout(Duration::from_secs(10), received.notified())
                .await
                .unwrap_or_else(|_| panic!("the {probe} probe never arrived"));
        }
    }

    /// A permit whose slot was moved onto the command (`attach_slot_to`, the RDMA
    /// transfer path) keeps the slot held by the command after `dispatch`
    /// returns, until the command is dropped, as before the slot moved into the
    /// request future.
    #[cfg(feature = "rdma")]
    #[tokio::test]
    async fn an_attached_slot_is_held_by_the_command_past_dispatch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_as_a_primary(listener));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            ..Default::default()
        };
        let mut client = Client::new(request, None).await.expect("connects");
        let limit = client.available_inflight_count();

        let mut permit = super::DispatchPermit::take(&client)
            .await
            .expect("a slot is free");
        let mut cmd = redis::cmd("SET");
        cmd.arg("key").arg("value");
        permit.attach_slot_to(&mut cmd);
        let name = super::CmdName::of(&cmd);
        let reply = client.dispatch(permit, &mut cmd, name, None).await;
        assert_eq!(reply, Ok(redis::Value::Okay));
        assert_eq!(client.available_inflight_count(), limit - 1);
        drop(cmd);
        assert_eq!(client.available_inflight_count(), limit);
    }

    /// A send that already holds its permit must not check the circuit breaker
    /// again. An RDMA transfer takes its permit before lending its buffer, so a
    /// breaker that opens after that would otherwise refuse a command that was
    /// never sent, and the buffer would be revoked instead of handed back.
    #[tokio::test]
    async fn a_permit_still_sends_after_the_circuit_breaker_opens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_as_a_primary(listener));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            // One error opens the breaker, and it stays open for the whole test.
            client_circuit_breaker: Some(crate::client::types::ClientCircuitBreakerConfig {
                window_size_ms: 10_000,
                failure_rate_threshold: 1.0,
                min_errors: 1,
                open_timeout_ms: 60_000,
                count_timeouts: false,
                consecutive_successes: 1,
            }),
            ..Default::default()
        };
        let mut client = Client::new(request, None).await.expect("connects");

        let permit = super::DispatchPermit::take(&client)
            .await
            .expect("the breaker is closed and a slot is free");

        client
            .circuit_breaker
            .as_ref()
            .expect("configured")
            .on_result(true, Some("IoError"), 0);
        assert!(!client.is_circuit_breaker_healthy(), "the breaker is open");

        let mut refused = redis::cmd("SET");
        refused.arg("key").arg("value");
        let error = client
            .send_command(&mut refused, None)
            .await
            .expect_err("a send without a permit checks the breaker");
        assert_eq!(error.kind(), redis::ErrorKind::CircuitBreakerOpen);

        let mut sent = redis::cmd("SET");
        sent.arg("key").arg("value");
        let sent_name = super::CmdName::of(&sent);
        let reply = client.dispatch(permit, &mut sent, sent_name, None).await;
        assert_eq!(reply, Ok(redis::Value::Okay));
    }

    /// A pubsub command the synchronizer answers locally never reaches the
    /// network, so a full in-flight limit must not refuse it.
    #[tokio::test]
    async fn an_intercepted_pubsub_command_needs_no_inflight_slot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_as_a_primary(listener));
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            inflight_requests_limit: Some(1),
            ..Default::default()
        };
        let mut client = Client::new(request, None).await.expect("connects");

        let _only_slot = super::DispatchPermit::take(&client)
            .await
            .expect("the one slot is free");

        let mut refused = redis::cmd("SET");
        refused.arg("key").arg("value");
        let error = client
            .send_command(&mut refused, None)
            .await
            .expect_err("no slot is left for a command that is sent");
        assert!(
            error
                .to_string()
                .contains("Reached maximum inflight requests"),
            "{error}"
        );

        for name in ["SUBSCRIBE", "UNSUBSCRIBE"] {
            let mut intercepted = redis::cmd(name);
            intercepted.arg("channel");
            let reply = client.send_command(&mut intercepted, None).await;
            assert_eq!(reply, Ok(redis::Value::Nil), "{name}");
        }
    }

    /// `Client::new` rejects an IAM-configured request when TLS is disabled, before
    /// any token manager (and therefore any AUTH) exists, so initial AUTH, refresh
    /// and reconnect all fail closed.
    ///
    /// A-B: the same request over TLS succeeds, so the failure is the `NoTls` guard
    /// firing, not IAM config being rejected unconditionally.
    // TODO #7707: Add a test that IAM authentication with `TlsMode::InsecureTls` is rejected.
    #[tokio::test]
    #[cfg(feature = "proto")]
    async fn test_iam_without_tls_is_rejected() {
        setup_test_credentials();

        let make_request = |tls_mode: TlsMode| ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            tls_mode: Some(tls_mode),
            authentication_info: Some(crate::client::types::AuthenticationInfo {
                username: Some("iam-test-user".to_string()),
                password: None,
                iam_config: Some(crate::client::types::IamAuthenticationConfig {
                    cluster_name: "test-cluster".to_string(),
                    region: "us-east-1".to_string(),
                    service_type: crate::iam::ServiceType::ElastiCache,
                    refresh_interval_seconds: None,
                    credentials_provider: None,
                }),
            }),
            ..Default::default()
        };

        let err = match Client::new(make_request(TlsMode::NoTls), None).await {
            Err(e) => e,
            Ok(_) => panic!("IAM + NoTls must be rejected before any token is obtained"),
        };
        let msg = format!("{err:?}");
        assert!(
            msg.contains("IAM authentication requires TLS"),
            "error should name the TLS requirement, got: {msg}"
        );

        // A: the same config over TLS is accepted (lazy, so no network touched).
        if Client::new(make_request(TlsMode::SecureTls), None)
            .await
            .is_err()
        {
            panic!("IAM + TLS must still be accepted");
        }
    }

    /// A blank `cluster_name` or `region` (empty or whitespace-only) otherwise
    /// fails late and opaquely (connect timeout / server auth error); these must
    /// be rejected at creation with an error that names the missing field.
    ///
    /// A-B: the fully-populated config over the same TLS mode is accepted, so the
    /// failure is the blank-field guard firing, not IAM being rejected outright.
    #[tokio::test]
    #[cfg(feature = "proto")]
    async fn test_iam_rejects_blank_cluster_name_and_region() {
        setup_test_credentials();

        let make_request = |cluster_name: &str, region: &str| ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            lazy_connect: true,
            tls_mode: Some(TlsMode::SecureTls),
            authentication_info: Some(crate::client::types::AuthenticationInfo {
                username: Some("iam-test-user".to_string()),
                password: None,
                iam_config: Some(crate::client::types::IamAuthenticationConfig {
                    cluster_name: cluster_name.to_string(),
                    region: region.to_string(),
                    service_type: crate::iam::ServiceType::ElastiCache,
                    refresh_interval_seconds: None,
                    credentials_provider: None,
                }),
            }),
            ..Default::default()
        };

        let assert_rejected = |err: ConnectionError, expected: &str| {
            let msg = format!("{err:?}");
            assert!(
                msg.contains(expected),
                "error should name the empty field, got: {msg}"
            );
        };

        match Client::new(make_request("", "us-east-1"), None).await {
            Err(e) => assert_rejected(e, "IAM authentication requires a non-empty cluster name"),
            Ok(_) => panic!("empty cluster name must be rejected"),
        }
        match Client::new(make_request("test-cluster", ""), None).await {
            Err(e) => assert_rejected(e, "IAM authentication requires a non-empty region"),
            Ok(_) => panic!("empty region must be rejected"),
        }
        // Whitespace-only values are blank too and fail the same opaque way.
        match Client::new(make_request("   ", "us-east-1"), None).await {
            Err(e) => assert_rejected(e, "IAM authentication requires a non-empty cluster name"),
            Ok(_) => panic!("whitespace-only cluster name must be rejected"),
        }
        match Client::new(make_request("test-cluster", "\t"), None).await {
            Err(e) => assert_rejected(e, "IAM authentication requires a non-empty region"),
            Ok(_) => panic!("whitespace-only region must be rejected"),
        }

        // A: a fully-populated config over the same TLS mode is accepted.
        if Client::new(make_request("test-cluster", "us-east-1"), None)
            .await
            .is_err()
        {
            panic!("IAM with non-empty cluster name and region must be accepted");
        }
    }
}
