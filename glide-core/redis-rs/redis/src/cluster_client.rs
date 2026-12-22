use crate::cache::glide_cache::GlideCache;
use crate::cluster_slotmap::ReadFromReplicaStrategy;
#[cfg(feature = "cluster-async")]
use crate::cluster_topology::{
    DEFAULT_SLOTS_REFRESH_MAX_JITTER_MILLI, DEFAULT_SLOTS_REFRESH_WAIT_DURATION,
};
use crate::connection::{ConnectionAddr, ConnectionInfo, IntoConnectionInfo};
use crate::types::{AddressResolver, ErrorKind, ProtocolVersion, RedisError, RedisResult};
use crate::{cluster, cluster::TlsMode};
use crate::{PushInfo, RetryStrategy};
use rand::Rng;
#[cfg(feature = "cluster-async")]
use std::ops::Add;
use std::sync::Arc;
use std::time::Duration;

use crate::tls::TlsConnParams;

#[cfg(feature = "cluster-async")]
use crate::cluster_async;

use crate::tls::{retrieve_tls_certificates, TlsCertificates};

use tokio::sync::mpsc;

/// Parameters specific to builder, so that
/// builder parameters may have different types
/// than final ClusterParams
#[derive(Default)]
struct BuilderParams {
    password: Option<String>,
    username: Option<String>,
    read_from_replicas: ReadFromReplicaStrategy,
    tls: Option<TlsMode>,
    certs: Option<TlsCertificates>,
    tls_params: Option<TlsConnParams>,
    retries_configuration: RetryParams,
    connection_timeout: Option<Duration>,
    #[cfg(feature = "cluster-async")]
    topology_checks_interval: Option<Duration>,
    #[cfg(feature = "cluster-async")]
    connections_validation_interval: Option<Duration>,
    #[cfg(feature = "cluster-async")]
    slots_refresh_rate_limit: SlotsRefreshRateLimit,
    client_name: Option<String>,
    lib_name: Option<String>,
    lib_ver: Option<String>,
    response_timeout: Option<Duration>,
    protocol: ProtocolVersion,
    reconnect_retry_strategy: Option<RetryStrategy>,
    refresh_topology_from_initial_nodes: bool,
    database_id: i64,
    tcp_nodelay: bool,
    cache: Option<Arc<dyn GlideCache>>,
    server_assisted_cache: bool,
    search_coordinator: bool,
    disable_management_connections: bool,
    #[cfg(feature = "rdma")]
    rdma_fabric: Option<glide_rdma::RdmaFabric>,
    address_resolver: Option<Arc<dyn AddressResolver>>,
    recovery_requests_queue_size: Option<u32>,
}

#[derive(Clone)]
pub(crate) struct RetryParams {
    pub(crate) number_of_retries: u32,
    max_wait_time: u64,
    min_wait_time: u64,
    exponent_base: u64,
    factor: u64,
}

impl Default for RetryParams {
    fn default() -> Self {
        const DEFAULT_RETRIES: u32 = 16;
        const DEFAULT_MAX_RETRY_WAIT_TIME: u64 = 655360;
        const DEFAULT_MIN_RETRY_WAIT_TIME: u64 = 1280;
        const DEFAULT_EXPONENT_BASE: u64 = 2;
        const DEFAULT_FACTOR: u64 = 10;
        Self {
            number_of_retries: DEFAULT_RETRIES,
            max_wait_time: DEFAULT_MAX_RETRY_WAIT_TIME,
            min_wait_time: DEFAULT_MIN_RETRY_WAIT_TIME,
            exponent_base: DEFAULT_EXPONENT_BASE,
            factor: DEFAULT_FACTOR,
        }
    }
}

impl RetryParams {
    pub(crate) fn wait_time_for_retry(&self, retry: u32) -> Duration {
        let base_wait = self.exponent_base.pow(retry) * self.factor;
        let clamped_wait = base_wait
            .min(self.max_wait_time)
            .max(self.min_wait_time + 1);
        let jittered_wait = rand::rng().random_range(self.min_wait_time..clamped_wait);
        Duration::from_millis(jittered_wait)
    }
}

/// Configuration for rate limiting slot refresh operations in a Redis cluster.
///
/// This struct defines the interval duration between consecutive slot refresh
/// operations and an additional jitter to introduce randomness in the refresh intervals.
///
/// # Fields
///
/// * `interval_duration`: The minimum duration to wait between consecutive slot refresh operations.
/// * `max_jitter_milli`: The maximum jitter in milliseconds to add to the interval duration.
#[cfg(feature = "cluster-async")]
#[derive(Clone, Copy)]
pub(crate) struct SlotsRefreshRateLimit {
    pub(crate) interval_duration: Duration,
    pub(crate) max_jitter_milli: u64,
}

#[cfg(feature = "cluster-async")]
impl Default for SlotsRefreshRateLimit {
    fn default() -> Self {
        Self {
            interval_duration: DEFAULT_SLOTS_REFRESH_WAIT_DURATION,
            max_jitter_milli: DEFAULT_SLOTS_REFRESH_MAX_JITTER_MILLI,
        }
    }
}

#[cfg(feature = "cluster-async")]
impl SlotsRefreshRateLimit {
    pub(crate) fn wait_duration(&self) -> Duration {
        let duration_jitter = match self.max_jitter_milli {
            0 => Duration::from_millis(0),
            _ => Duration::from_millis(rand::rng().random_range(0..self.max_jitter_milli)),
        };
        self.interval_duration.add(duration_jitter)
    }
}
/// Redis cluster specific parameters.
#[derive(Default, Clone)]
#[doc(hidden)]
pub struct ClusterParams {
    pub(crate) password: Option<String>,
    pub(crate) username: Option<String>,
    pub(crate) read_from_replicas: ReadFromReplicaStrategy,
    /// tls indicates tls behavior of connections.
    /// When Some(TlsMode), connections use tls and verify certification depends on TlsMode.
    /// When None, connections do not use tls.
    pub(crate) tls: Option<TlsMode>,
    pub(crate) retry_params: RetryParams,
    #[cfg(feature = "cluster-async")]
    pub(crate) topology_checks_interval: Option<Duration>,
    #[cfg(feature = "cluster-async")]
    pub(crate) slots_refresh_rate_limit: SlotsRefreshRateLimit,
    #[cfg(feature = "cluster-async")]
    pub(crate) connections_validation_interval: Option<Duration>,
    pub(crate) tls_params: Option<TlsConnParams>,
    pub(crate) client_name: Option<String>,
    pub(crate) lib_name: Option<String>,
    pub(crate) lib_ver: Option<String>,
    pub(crate) connection_timeout: Duration,
    pub(crate) response_timeout: Duration,
    pub(crate) protocol: ProtocolVersion,
    pub(crate) reconnect_retry_strategy: Option<RetryStrategy>,
    pub(crate) refresh_topology_from_initial_nodes: bool,
    pub(crate) database_id: i64,
    pub(crate) tcp_nodelay: bool,
    pub(crate) cache: Option<Arc<dyn GlideCache>>,
    pub(crate) server_assisted_cache: bool,
    pub(crate) search_coordinator: bool,
    pub(crate) disable_management_connections: bool,
    #[cfg(feature = "rdma")]
    pub(crate) rdma_fabric: Option<glide_rdma::RdmaFabric>,
    /// Optional callback for resolving addresses before connection.
    pub(crate) address_resolver: Option<Arc<dyn AddressResolver>>,
    pub(crate) recovery_requests_queue_size: Option<u32>,
}

impl ClusterParams {
    fn from(value: BuilderParams) -> RedisResult<Self> {
        // Prefer pre-validated params (e.g. from the mTLS cert-reload manager, which
        // already parsed the material and verified the key matches the certificate)
        // over re-parsing raw `certs` bytes, which skips the key-match check and can
        // observe a torn certificate rotation on disk.
        let tls_params = match value.tls_params {
            Some(params) => Some(params),
            None => {
                let retrieved_tls_params = value.certs.clone().map(retrieve_tls_certificates);

                retrieved_tls_params.transpose()?
            }
        };

        Ok(Self {
            password: value.password,
            username: value.username,
            read_from_replicas: value.read_from_replicas,
            tls: value.tls,
            retry_params: value.retries_configuration,
            connection_timeout: value.connection_timeout.unwrap_or(Duration::MAX),
            #[cfg(feature = "cluster-async")]
            topology_checks_interval: value.topology_checks_interval,
            #[cfg(feature = "cluster-async")]
            slots_refresh_rate_limit: value.slots_refresh_rate_limit,
            #[cfg(feature = "cluster-async")]
            connections_validation_interval: value.connections_validation_interval,
            tls_params,
            client_name: value.client_name,
            lib_name: value.lib_name,
            lib_ver: value.lib_ver,
            response_timeout: value.response_timeout.unwrap_or(Duration::MAX),
            protocol: value.protocol,
            reconnect_retry_strategy: value.reconnect_retry_strategy,
            refresh_topology_from_initial_nodes: value.refresh_topology_from_initial_nodes,
            database_id: value.database_id,
            tcp_nodelay: value.tcp_nodelay,
            cache: value.cache,
            server_assisted_cache: value.server_assisted_cache,
            search_coordinator: value.search_coordinator,
            disable_management_connections: value.disable_management_connections,
            #[cfg(feature = "rdma")]
            rdma_fabric: value.rdma_fabric,
            address_resolver: value.address_resolver,
            recovery_requests_queue_size: value.recovery_requests_queue_size,
        })
    }
}

impl ClusterParams {
    /// Create a `ClusterParams` with sensible defaults for unit tests.
    #[cfg(test)]
    pub(crate) fn default_for_test(password: Option<String>) -> Self {
        Self {
            password,
            username: None,
            read_from_replicas: ReadFromReplicaStrategy::AlwaysFromPrimary,
            tls: None,
            retry_params: Default::default(),
            connection_timeout: Duration::from_secs(1),
            #[cfg(feature = "cluster-async")]
            topology_checks_interval: None,
            #[cfg(feature = "cluster-async")]
            slots_refresh_rate_limit: Default::default(),
            #[cfg(feature = "cluster-async")]
            connections_validation_interval: None,
            tls_params: None,
            client_name: None,
            lib_name: None,
            lib_ver: None,
            response_timeout: Duration::from_secs(1),
            protocol: ProtocolVersion::RESP2,
            reconnect_retry_strategy: None,
            refresh_topology_from_initial_nodes: false,
            database_id: 0,
            tcp_nodelay: false,
            cache: None,
            server_assisted_cache: false,
            search_coordinator: false,
            disable_management_connections: false,
            #[cfg(feature = "rdma")]
            rdma_fabric: None,
            address_resolver: None,
            recovery_requests_queue_size: None, // will use default of 1000 in buffer_pending_requests
        }
    }
}

/// Used to configure and build a [`ClusterClient`].
pub struct ClusterClientBuilder {
    initial_nodes: RedisResult<Vec<ConnectionInfo>>,
    builder_params: BuilderParams,
}

impl ClusterClientBuilder {
    /// Creates a new `ClusterClientBuilder` with the provided initial_nodes.
    ///
    /// This is the same as `ClusterClient::builder(initial_nodes)`.
    pub fn new<T: IntoConnectionInfo>(
        initial_nodes: impl IntoIterator<Item = T>,
    ) -> ClusterClientBuilder {
        ClusterClientBuilder {
            initial_nodes: initial_nodes
                .into_iter()
                .map(|x| x.into_connection_info())
                .collect(),
            builder_params: Default::default(),
        }
    }

    /// Creates a new [`ClusterClient`] from the parameters.
    ///
    /// This does not create connections to the Redis Cluster, but only performs some basic checks
    /// on the initial nodes' URLs and passwords/usernames.
    ///
    /// When the `tls-rustls` feature is enabled and TLS credentials are provided, they are set for
    /// each cluster connection.
    ///
    /// # Errors
    ///
    /// Upon failure to parse initial nodes or if the initial nodes have different passwords or
    /// usernames, an error is returned.
    pub fn build(self) -> RedisResult<ClusterClient> {
        let initial_nodes = self.initial_nodes?;

        let first_node = match initial_nodes.first() {
            Some(node) => node,
            None => {
                return Err(RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "Initial nodes can't be empty.",
                )))
            }
        };

        let mut cluster_params = ClusterParams::from(self.builder_params)?;
        let password = if cluster_params.password.is_none() {
            cluster_params
                .password
                .clone_from(&first_node.redis.password);
            &cluster_params.password
        } else {
            &None
        };
        let username = if cluster_params.username.is_none() {
            cluster_params
                .username
                .clone_from(&first_node.redis.username);
            &cluster_params.username
        } else {
            &None
        };
        if cluster_params.tls.is_none() {
            cluster_params.tls = match first_node.addr {
                ConnectionAddr::TcpTls {
                    host: _,
                    port: _,
                    insecure,
                    tls_params: _,
                } => Some(match insecure {
                    false => TlsMode::Secure,
                    true => TlsMode::Insecure,
                }),
                _ => None,
            };
        }

        let mut nodes = Vec::with_capacity(initial_nodes.len());
        for mut node in initial_nodes {
            if let ConnectionAddr::Unix(_) = node.addr {
                return Err(RedisError::from((ErrorKind::InvalidClientConfig,
                                             "This library cannot use unix socket because Redis's cluster command returns only cluster's IP and port.")));
            }

            if password.is_some() && node.redis.password != *password {
                return Err(RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "Cannot use different password among initial nodes.",
                )));
            }

            if username.is_some() && node.redis.username != *username {
                return Err(RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "Cannot use different username among initial nodes.",
                )));
            }

            if node.redis.client_name.is_some()
                && node.redis.client_name != cluster_params.client_name
            {
                return Err(RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "Cannot use different client_name among initial nodes.",
                )));
            }

            node.redis.protocol = cluster_params.protocol;
            nodes.push(node);
        }

        Ok(ClusterClient {
            initial_nodes: nodes,
            cluster_params,
        })
    }

    /// Sets client name for the new ClusterClient.
    pub fn client_name(mut self, client_name: String) -> ClusterClientBuilder {
        self.builder_params.client_name = Some(client_name);
        self
    }

    /// Sets library name for the new ClusterClient.
    pub fn lib_name(mut self, lib_name: String) -> ClusterClientBuilder {
        self.builder_params.lib_name = Some(lib_name);
        self
    }

    /// Sets library version for the new ClusterClient.
    pub fn lib_ver(mut self, lib_ver: String) -> ClusterClientBuilder {
        self.builder_params.lib_ver = Some(lib_ver);
        self
    }

    /// Sets password for the new ClusterClient.
    pub fn password(mut self, password: String) -> ClusterClientBuilder {
        self.builder_params.password = Some(password);
        self
    }

    /// Sets username for the new ClusterClient.
    pub fn username(mut self, username: String) -> ClusterClientBuilder {
        self.builder_params.username = Some(username);
        self
    }

    /// Sets number of retries for the new ClusterClient.
    pub fn retries(mut self, retries: u32) -> ClusterClientBuilder {
        self.builder_params.retries_configuration.number_of_retries = retries;
        self
    }

    /// Sets maximal wait time in milliseconds between retries for the new ClusterClient.
    pub fn max_retry_wait(mut self, max_wait: u64) -> ClusterClientBuilder {
        self.builder_params.retries_configuration.max_wait_time = max_wait;
        self
    }

    /// Sets minimal wait time in milliseconds between retries for the new ClusterClient.
    pub fn min_retry_wait(mut self, min_wait: u64) -> ClusterClientBuilder {
        self.builder_params.retries_configuration.min_wait_time = min_wait;
        self
    }

    /// Sets the factor and exponent base for the retry wait time.
    /// The formula for the wait is rand(min_wait_retry .. min(max_retry_wait , factor * exponent_base ^ retry))ms.
    pub fn retry_wait_formula(mut self, factor: u64, exponent_base: u64) -> ClusterClientBuilder {
        self.builder_params.retries_configuration.factor = factor;
        self.builder_params.retries_configuration.exponent_base = exponent_base;
        self
    }

    /// Sets TLS mode for the new ClusterClient.
    ///
    /// It is extracted from the first node of initial_nodes if not set.
    pub fn tls(mut self, tls: TlsMode) -> ClusterClientBuilder {
        self.builder_params.tls = Some(tls);
        self
    }

    /// Sets raw TLS certificates for the new ClusterClient.
    ///
    /// When set, enforces the connection must be TLS secured.
    ///
    /// All certificates must be provided as byte streams loaded from PEM files their consistency is
    /// checked during `build()` call.
    ///
    /// - `certificates` - `TlsCertificates` structure containing:
    ///   -- `client_tls` - Optional `ClientTlsConfig` containing byte streams for
    ///   --- `client_cert` - client's byte stream containing client certificate in PEM format
    ///   --- `client_key` - client's byte stream containing private key in PEM format
    ///   -- `root_cert` - Optional byte stream yielding PEM formatted file for root certificates.
    ///
    /// If `ClientTlsConfig` ( cert+key pair ) is not provided, then client-side authentication is not enabled.
    /// If `root_cert` is not provided, then system root certificates are used instead.
    pub fn certs(mut self, certificates: TlsCertificates) -> ClusterClientBuilder {
        self.builder_params.tls = Some(TlsMode::Secure);
        self.builder_params.certs = Some(certificates);
        self
    }

    /// Sets pre-parsed and pre-validated TLS connection parameters for the new
    /// `ClusterClient`.
    ///
    /// Unlike [`ClusterClientBuilder::certs`], this accepts already-parsed
    /// [`TlsConnParams`] and uses them verbatim rather than re-parsing raw
    /// certificate bytes at `build()` time. Callers that have already validated the
    /// material (for example the mTLS certificate-reload manager, which verifies the
    /// private key matches the certificate) should use this to avoid a second read
    /// from disk that could observe a torn rotation and to preserve the key-match
    /// guarantee.
    ///
    /// Does not enforce a TLS mode on its own; pair with [`ClusterClientBuilder::tls`].
    pub fn tls_params(mut self, tls_params: TlsConnParams) -> ClusterClientBuilder {
        self.builder_params.tls_params = Some(tls_params);
        self
    }

    /// Enables reading from replicas for all new connections (default is disabled).
    ///
    /// If enabled, then read queries will go to the replica nodes & write queries will go to the
    /// primary nodes. If there are no replica nodes, then all queries will go to the primary nodes.
    pub fn read_from_replicas(mut self) -> ClusterClientBuilder {
        self.builder_params.read_from_replicas = ReadFromReplicaStrategy::RoundRobin;
        self
    }

    /// Set the read strategy for this client.
    ///
    /// The parameter `read_strategy` can be one of:
    /// `ReadFromReplicaStrategy::AZAffinity(availability_zone)` - attempt to access replicas in the same availability zone.
    /// If no suitable replica is found (i.e. no replica could be found in the requested availability zone), choose any replica. Falling back to primary if needed.
    /// `ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(availability_zone)` - attempt to access nodes in the same availability zone.
    ///  prioritizing local replicas, then the local primary, and falling back to any replica or the primary if needed.
    /// `ReadFromReplicaStrategy::AZAffinityAllNodes(availability_zone)` - spread read requests equally among all nodes (primary and replicas)
    ///  in the same availability zone, falling back to a round robin across all nodes if no node is available in that zone.
    /// `ReadFromReplicaStrategy::RoundRobin` - reads are distributed across replicas for load balancing using round-robin algorithm. Falling back to primary if needed.
    /// `ReadFromReplicaStrategy::AlwaysFromPrimary` ensures all read and write queries are directed to the primary node.
    ///
    /// # Parameters
    /// - `read_strategy`: defines the replica routing strategy.
    pub fn read_from(mut self, read_strategy: ReadFromReplicaStrategy) -> ClusterClientBuilder {
        self.builder_params.read_from_replicas = read_strategy;
        self
    }

    /// Set reconnect retry strategy configuration for this client
    ///
    /// # Parameters
    /// - `reconnect_retry_strategy`: Use the `reconnect_retry_strategy` to set the reconnect backoff with jitter params.
    pub fn reconnect_retry_strategy(
        mut self,
        reconnect_retry_strategy: RetryStrategy,
    ) -> ClusterClientBuilder {
        self.builder_params.reconnect_retry_strategy = Some(reconnect_retry_strategy);
        self
    }

    /// Enables periodic topology checks for this client.
    ///
    /// If enabled, periodic topology checks will be executed at the configured intervals to examine whether there
    /// have been any changes in the cluster's topology. If a change is detected, it will trigger a slot refresh.
    /// Unlike slot refreshments, the periodic topology checks only examine a limited number of nodes to query their
    /// topology, ensuring that the check remains quick and efficient.
    #[cfg(feature = "cluster-async")]
    pub fn periodic_topology_checks(mut self, interval: Duration) -> ClusterClientBuilder {
        self.builder_params.topology_checks_interval = Some(interval);
        self
    }

    /// Enables periodic connections checks for this client.
    /// If enabled, the connections to the cluster nodes will be validated periodically, per configured interval.
    /// In addition, for tokio runtime, passive disconnections could be detected instantly,
    /// triggering reestablishment, w/o waiting for the next periodic check.
    #[cfg(feature = "cluster-async")]
    pub fn periodic_connections_checks(
        mut self,
        interval: Option<Duration>,
    ) -> ClusterClientBuilder {
        self.builder_params.connections_validation_interval = interval;
        self
    }

    /// Sets the rate limit for slot refresh operations in the cluster.
    ///
    /// This method configures the interval duration between consecutive slot
    /// refresh operations and an additional jitter to introduce randomness
    /// in the refresh intervals.
    ///
    /// # Parameters
    ///
    /// * `interval_duration`: The minimum duration to wait between consecutive slot refresh operations.
    /// * `max_jitter_milli`: The maximum jitter in milliseconds to add to the interval duration.
    ///
    /// # Defaults
    ///
    /// If not set, the slots refresh rate limit configurations will be set with the default values:
    /// ```
    /// #[cfg(feature = "cluster-async")]
    /// use redis::cluster_topology::{DEFAULT_SLOTS_REFRESH_MAX_JITTER_MILLI, DEFAULT_SLOTS_REFRESH_WAIT_DURATION};
    /// ```
    ///
    /// - `interval_duration`: `DEFAULT_SLOTS_REFRESH_WAIT_DURATION`
    /// - `max_jitter_milli`: `DEFAULT_SLOTS_REFRESH_MAX_JITTER_MILLI`
    ///
    #[cfg(feature = "cluster-async")]
    pub fn slots_refresh_rate_limit(
        mut self,
        interval_duration: Duration,
        max_jitter_milli: u64,
    ) -> ClusterClientBuilder {
        self.builder_params.slots_refresh_rate_limit = SlotsRefreshRateLimit {
            interval_duration,
            max_jitter_milli,
        };
        self
    }

    /// Enables refreshing the cluster topology from seed nodes.
    ///
    /// When enabled, the client will periodically query the seed nodes (the nodes provided when
    /// creating the client) to update its internal view of the cluster topology.
    pub fn refresh_topology_from_initial_nodes(
        mut self,
        refresh_topology_from_initial_nodes: bool,
    ) -> ClusterClientBuilder {
        self.builder_params.refresh_topology_from_initial_nodes =
            refresh_topology_from_initial_nodes;
        self
    }

    /// Sets the TCP_NODELAY socket option.
    ///
    /// When true, disables Nagle's algorithm for lower latency.
    /// When false, enables Nagle's algorithm to reduce network overhead.
    /// Defaults to true if not set.
    pub fn tcp_nodelay(mut self, tcp_nodelay: bool) -> ClusterClientBuilder {
        self.builder_params.tcp_nodelay = tcp_nodelay;
        self
    }

    /// Sets an address resolver callback for resolving node addresses.
    ///
    /// When set, the resolver will be called to resolve host:port pairs
    /// before establishing connections to cluster nodes. This allows custom
    /// DNS resolution or address translation logic.
    pub fn address_resolver(mut self, resolver: Arc<dyn AddressResolver>) -> ClusterClientBuilder {
        self.builder_params.address_resolver = Some(resolver);
        self
    }

    /// Enables timing out on slow connection time.
    ///
    /// If enabled, the cluster will only wait the given time on each connection attempt to each node.
    pub fn connection_timeout(mut self, connection_timeout: Duration) -> ClusterClientBuilder {
        self.builder_params.connection_timeout = Some(connection_timeout);
        self
    }

    /// Enables timing out on slow responses.
    ///
    /// If enabled, the cluster will only wait the given time to each response from each node.
    pub fn response_timeout(mut self, response_timeout: Duration) -> ClusterClientBuilder {
        self.builder_params.response_timeout = Some(response_timeout);
        self
    }

    /// Sets the protocol with which the client should communicate with the server.
    pub fn use_protocol(mut self, protocol: ProtocolVersion) -> ClusterClientBuilder {
        self.builder_params.protocol = protocol;
        self
    }

    /// Sets the database ID for the new ClusterClient.
    ///
    /// Note: Database selection in cluster mode requires server support for multiple databases.
    /// Most cluster configurations only support database 0.
    pub fn database_id(mut self, database_id: i64) -> ClusterClientBuilder {
        self.builder_params.database_id = database_id;
        self
    }

    /// Sets the cache for the new ClusterClient.
    pub fn cache(mut self, cache: Option<Arc<dyn GlideCache>>) -> ClusterClientBuilder {
        self.builder_params.cache = cache;
        self
    }

    /// Sets the fabric a connection advertises when it handshakes for RDMA.
    #[cfg(feature = "rdma")]
    pub fn rdma_fabric(
        mut self,
        rdma_fabric: Option<glide_rdma::RdmaFabric>,
    ) -> ClusterClientBuilder {
        self.builder_params.rdma_fabric = rdma_fabric;
        self
    }

    /// Declares that the search module on every shard runs with its coordinator, so any
    /// shard can serve `FT.SEARCH`, `FT.AGGREGATE` and `FT.PROFILE`. When true, those
    /// queries are routed to a random shard instead of the shard owning the index name.
    pub fn search_coordinator(mut self, present: bool) -> ClusterClientBuilder {
        self.builder_params.search_coordinator = present;
        self
    }

    /// Keeps one connection per node: no separate management connection is opened, and
    /// topology queries use the node's user connection, bounded by the connection timeout, or by
    /// the response timeout if no connection timeout is set. With neither set, a topology query
    /// on a connection a blocking command holds waits until that command returns.
    ///
    /// A topology query sent while a `MULTI` is open on the node's connection, across separate
    /// requests, is queued in that transaction, and `EXEC` returns one more result than the
    /// caller queued. Send transactions as atomic pipelines, which carry `MULTI` through `EXEC`
    /// as one request; GLIDE refuses a raw `MULTI` on such a client.
    ///
    /// Applies to async cluster connections only. A synchronous connection
    /// ([`ClusterClient::get_connection`]) has one connection per node without this option, and
    /// its topology queries wait for the socket read timeout
    /// ([`ClusterConnection::set_read_timeout`](crate::cluster::ClusterConnection::set_read_timeout)),
    /// not the connection timeout, which bounds only its dials.
    pub fn disable_management_connections(mut self, disabled: bool) -> ClusterClientBuilder {
        self.builder_params.disable_management_connections = disabled;
        self
    }

    /// Sets whether server-assisted client-side caching (CLIENT TRACKING) is enabled.
    pub fn server_assisted_cache(mut self, enabled: bool) -> ClusterClientBuilder {
        self.builder_params.server_assisted_cache = enabled;
        self
    }

    /// Sets the maximum number of requests to buffer in the recovery queue when a cluster
    /// reconnect is in progress. Buffered requests are retried transparently after
    /// reconnection. Requests beyond this limit are failed immediately to provide bounded
    /// memory usage. Defaults to 1000 if not set.
    pub fn recovery_requests_queue_size(mut self, size: u32) -> ClusterClientBuilder {
        self.builder_params.recovery_requests_queue_size = Some(size);
        self
    }

    /// Use `build()`.
    #[deprecated(since = "0.22.0", note = "Use build()")]
    pub fn open(self) -> RedisResult<ClusterClient> {
        self.build()
    }

    /// Use `read_from_replicas()`.
    #[deprecated(since = "0.22.0", note = "Use read_from_replicas()")]
    pub fn readonly(mut self, read_from_replicas: bool) -> ClusterClientBuilder {
        self.builder_params.read_from_replicas = if read_from_replicas {
            ReadFromReplicaStrategy::RoundRobin
        } else {
            ReadFromReplicaStrategy::AlwaysFromPrimary
        };
        self
    }
}

/// This is a Redis Cluster client.
#[derive(Clone)]
pub struct ClusterClient {
    initial_nodes: Vec<ConnectionInfo>,
    cluster_params: ClusterParams,
}

impl ClusterClient {
    /// Creates a `ClusterClient` with the default parameters.
    ///
    /// This does not create connections to the Redis Cluster, but only performs some basic checks
    /// on the initial nodes' URLs and passwords/usernames.
    ///
    /// # Errors
    ///
    /// Upon failure to parse initial nodes or if the initial nodes have different passwords or
    /// usernames, an error is returned.
    pub fn new<T: IntoConnectionInfo>(
        initial_nodes: impl IntoIterator<Item = T>,
    ) -> RedisResult<ClusterClient> {
        Self::builder(initial_nodes).build()
    }

    /// Creates a [`ClusterClientBuilder`] with the provided initial_nodes.
    pub fn builder<T: IntoConnectionInfo>(
        initial_nodes: impl IntoIterator<Item = T>,
    ) -> ClusterClientBuilder {
        ClusterClientBuilder::new(initial_nodes)
    }

    /// Creates new connections to Redis Cluster nodes and returns a
    /// [`cluster::ClusterConnection`].
    ///
    /// # Errors
    ///
    /// An error is returned if there is a failure while creating connections or slots.
    pub fn get_connection(
        &self,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    ) -> RedisResult<cluster::ClusterConnection> {
        cluster::ClusterConnection::new(
            self.cluster_params.clone(),
            self.initial_nodes.clone(),
            push_sender,
        )
    }

    /// Creates new connections to Redis Cluster nodes and returns a
    /// [`cluster_async::ClusterConnection`].
    ///
    /// # Errors
    ///
    /// An error is returned if there is a failure while creating connections or slots.
    #[cfg(feature = "cluster-async")]
    pub async fn get_async_connection(
        &self,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
        pubsub_synchronizer: Option<Arc<dyn crate::pubsub_synchronizer::PubSubSynchronizer>>,
        iam_token_provider: Option<Arc<dyn crate::client::IAMTokenProvider>>,
        cert_params_provider: Option<Arc<dyn crate::client::CertParamsProvider>>,
    ) -> RedisResult<cluster_async::ClusterConnection> {
        self.get_generic_async_connection(
            push_sender,
            pubsub_synchronizer,
            iam_token_provider,
            cert_params_provider,
        )
        .await
    }

    /// Basically [`Self::get_async_connection`] over a connection type of the caller's
    /// choosing. Allows for pairing an RDMA session with a cluster connection.
    #[cfg(feature = "cluster-async")]
    pub async fn get_generic_async_connection<C>(
        &self,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
        pubsub_synchronizer: Option<Arc<dyn crate::pubsub_synchronizer::PubSubSynchronizer>>,
        iam_token_provider: Option<Arc<dyn crate::client::IAMTokenProvider>>,
        cert_params_provider: Option<Arc<dyn crate::client::CertParamsProvider>>,
    ) -> RedisResult<cluster_async::ClusterConnection<C>>
    where
        C: cluster_async::Connect
            + crate::aio::ConnectionLike
            + Clone
            + Send
            + Sync
            + Unpin
            + 'static,
    {
        cluster_async::ClusterConnection::new(
            &self.initial_nodes,
            self.cluster_params.clone(),
            push_sender,
            pubsub_synchronizer,
            iam_token_provider,
            cert_params_provider,
        )
        .await
    }

    #[doc(hidden)]
    pub fn get_generic_connection<C>(
        &self,
        push_sender: Option<mpsc::UnboundedSender<PushInfo>>,
    ) -> RedisResult<cluster::ClusterConnection<C>>
    where
        C: crate::ConnectionLike + crate::cluster::Connect + Send,
    {
        cluster::ClusterConnection::new(
            self.cluster_params.clone(),
            self.initial_nodes.clone(),
            push_sender,
        )
    }

    #[doc(hidden)]
    #[cfg(feature = "cluster-async")]
    pub async fn get_async_generic_connection<C>(
        &self,
    ) -> RedisResult<cluster_async::ClusterConnection<C>>
    where
        C: crate::aio::ConnectionLike
            + cluster_async::Connect
            + Clone
            + Send
            + Sync
            + Unpin
            + 'static,
    {
        cluster_async::ClusterConnection::new(
            &self.initial_nodes,
            self.cluster_params.clone(),
            None,
            None,
            None,
            None,
        )
        .await
    }

    /// Use `new()`.
    #[deprecated(since = "0.22.0", note = "Use new()")]
    pub fn open<T: IntoConnectionInfo>(initial_nodes: Vec<T>) -> RedisResult<ClusterClient> {
        Self::new(initial_nodes)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "cluster-async")]
    use crate::cluster_topology::{
        DEFAULT_SLOTS_REFRESH_MAX_JITTER_MILLI, DEFAULT_SLOTS_REFRESH_WAIT_DURATION,
    };

    use super::{
        ClusterClient, ClusterClientBuilder, ConnectionInfo, IntoConnectionInfo, TlsConnParams,
    };
    use crate::tls::{ClientTlsConfig, TlsCertificates};

    fn get_connection_data() -> Vec<ConnectionInfo> {
        vec![
            "redis://127.0.0.1:6379".into_connection_info().unwrap(),
            "redis://127.0.0.1:6378".into_connection_info().unwrap(),
            "redis://127.0.0.1:6377".into_connection_info().unwrap(),
        ]
    }

    fn get_connection_data_with_password() -> Vec<ConnectionInfo> {
        vec![
            "redis://:password@127.0.0.1:6379"
                .into_connection_info()
                .unwrap(),
            "redis://:password@127.0.0.1:6378"
                .into_connection_info()
                .unwrap(),
            "redis://:password@127.0.0.1:6377"
                .into_connection_info()
                .unwrap(),
        ]
    }

    fn get_connection_data_with_username_and_password() -> Vec<ConnectionInfo> {
        vec![
            "redis://user1:password@127.0.0.1:6379"
                .into_connection_info()
                .unwrap(),
            "redis://user1:password@127.0.0.1:6378"
                .into_connection_info()
                .unwrap(),
            "redis://user1:password@127.0.0.1:6377"
                .into_connection_info()
                .unwrap(),
        ]
    }

    #[test]
    fn give_no_password() {
        let client = ClusterClient::new(get_connection_data()).unwrap();
        assert_eq!(client.cluster_params.password, None);
    }

    #[test]
    fn tls_params_are_used_verbatim_when_provided() {
        // Params with no client material stand in for pre-validated params.
        let params = TlsConnParams {
            client_tls_params: None,
            root_cert_store: None,
        };
        let client = ClusterClientBuilder::new(get_connection_data())
            .tls(crate::cluster::TlsMode::Secure)
            .tls_params(params)
            .build()
            .unwrap();
        assert!(client.cluster_params.tls_params.is_some());
    }

    #[test]
    fn tls_params_take_precedence_over_certs() {
        // `certs` bytes that would fail to parse if `retrieve_tls_certificates` ran.
        // Because pre-validated `tls_params` are provided, the builder must use those
        // verbatim and never re-parse the raw bytes, so `build()` succeeds.
        let bad_certs = TlsCertificates {
            client_tls: Some(ClientTlsConfig {
                client_cert: b"not a valid pem certificate".to_vec(),
                client_key: b"not a valid pem key".to_vec(),
            }),
            root_cert: None,
        };
        let params = TlsConnParams {
            client_tls_params: None,
            root_cert_store: None,
        };
        let client = ClusterClientBuilder::new(get_connection_data())
            .certs(bad_certs)
            .tls_params(params)
            .build()
            .expect("pre-validated tls_params must bypass re-parsing the raw certs bytes");
        assert!(client.cluster_params.tls_params.is_some());
    }

    #[test]
    fn invalid_certs_without_tls_params_fail_to_build() {
        // Guards the precedence test above: without `tls_params`, the same garbage
        // `certs` bytes must fail during `build()` via `retrieve_tls_certificates`.
        let bad_certs = TlsCertificates {
            client_tls: Some(ClientTlsConfig {
                client_cert: b"not a valid pem certificate".to_vec(),
                client_key: b"not a valid pem key".to_vec(),
            }),
            root_cert: None,
        };
        let result = ClusterClientBuilder::new(get_connection_data())
            .certs(bad_certs)
            .build();
        assert!(result.is_err());
    }

    #[test]
    fn give_password_by_initial_nodes() {
        let client = ClusterClient::new(get_connection_data_with_password()).unwrap();
        assert_eq!(client.cluster_params.password, Some("password".to_string()));
    }

    #[test]
    fn give_username_and_password_by_initial_nodes() {
        let client = ClusterClient::new(get_connection_data_with_username_and_password()).unwrap();
        assert_eq!(client.cluster_params.password, Some("password".to_string()));
        assert_eq!(client.cluster_params.username, Some("user1".to_string()));
    }

    #[test]
    fn give_different_password_by_initial_nodes() {
        let result = ClusterClient::new(vec![
            "redis://:password1@127.0.0.1:6379",
            "redis://:password2@127.0.0.1:6378",
            "redis://:password3@127.0.0.1:6377",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn give_different_username_by_initial_nodes() {
        let result = ClusterClient::new(vec![
            "redis://user1:password@127.0.0.1:6379",
            "redis://user2:password@127.0.0.1:6378",
            "redis://user1:password@127.0.0.1:6377",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn give_username_password_by_method() {
        let client = ClusterClientBuilder::new(get_connection_data_with_password())
            .password("pass".to_string())
            .username("user1".to_string())
            .build()
            .unwrap();
        assert_eq!(client.cluster_params.password, Some("pass".to_string()));
        assert_eq!(client.cluster_params.username, Some("user1".to_string()));
    }

    #[test]
    fn give_empty_initial_nodes() {
        let client = ClusterClient::new(Vec::<String>::new());
        assert!(client.is_err())
    }

    #[cfg(feature = "cluster-async")]
    #[test]
    fn give_slots_refresh_rate_limit_configurations() {
        let interval_dur = std::time::Duration::from_secs(20);
        let client = ClusterClientBuilder::new(get_connection_data())
            .slots_refresh_rate_limit(interval_dur, 500)
            .build()
            .unwrap();
        assert_eq!(
            client
                .cluster_params
                .slots_refresh_rate_limit
                .interval_duration,
            interval_dur
        );
        assert_eq!(
            client
                .cluster_params
                .slots_refresh_rate_limit
                .max_jitter_milli,
            500
        );
    }

    #[cfg(feature = "cluster-async")]
    #[test]
    fn dont_give_slots_refresh_rate_limit_configurations_uses_defaults() {
        let client = ClusterClientBuilder::new(get_connection_data())
            .build()
            .unwrap();
        assert_eq!(
            client
                .cluster_params
                .slots_refresh_rate_limit
                .interval_duration,
            DEFAULT_SLOTS_REFRESH_WAIT_DURATION
        );
        assert_eq!(
            client
                .cluster_params
                .slots_refresh_rate_limit
                .max_jitter_milli,
            DEFAULT_SLOTS_REFRESH_MAX_JITTER_MILLI
        );
    }
}
