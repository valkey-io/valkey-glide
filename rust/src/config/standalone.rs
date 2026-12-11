// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! Configuration for the **standalone** (non-cluster) client.

use super::common::{
    BackoffStrategy, ClientIdentity, NodeAddress, NodeDiscoveryMode, ProtocolVersion,
    PubSubSubscriptions, ReadFrom, ServerCredentials, TlsConfig, credentials_from_info,
    duration_as_millis_u32, from_redis_protocol, impl_common_config_builders,
    split_connection_addr, to_redis_connection_info,
};
use glide_core::client::ConnectionRequest;
use glide_core::client::NodeAddress as CoreNodeAddress;
use std::path::PathBuf;
use std::time::Duration;

/// Configuration for a **standalone** (non-cluster) GLIDE client.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GlideClientConfiguration {
    /// Seed node addresses.
    pub addresses: Vec<NodeAddress>,
    /// Absolute path of the server's Unix domain socket, to connect through it instead of TCP
    /// (Unix platforms only). Set via [`Self::with_unix_socket`]; `addresses` must then be
    /// empty. Not supported with TLS or `DiscoverAll`.
    pub unix_socket_path: Option<PathBuf>,
    /// TLS mode.
    pub tls: TlsConfig,
    /// Optional credentials.
    pub credentials: Option<ServerCredentials>,
    /// Read strategy.
    pub read_from: ReadFrom,
    /// How the client discovers node roles and topology.
    pub node_discovery_mode: NodeDiscoveryMode,
    /// Overall request timeout.
    pub request_timeout: Option<Duration>,
    /// Connection establishment timeout.
    pub connection_timeout: Option<Duration>,
    /// Reconnection backoff strategy.
    pub reconnect_strategy: Option<BackoffStrategy>,
    /// Logical database index to SELECT on connect.
    pub database_id: i64,
    /// Client name reported to the server (`CLIENT SETNAME`).
    pub client_name: Option<String>,
    /// RESP protocol version.
    pub protocol: ProtocolVersion,
    /// Maximum number of concurrent in-flight requests.
    pub inflight_requests_limit: Option<u32>,
    /// Defer connecting until the first command is issued.
    pub lazy_connect: bool,
    /// Pub/Sub subscriptions to establish on connect.
    pub pubsub_subscriptions: Option<PubSubSubscriptions>,
    /// Force creation of the Pub/Sub push channel even when no subscriptions are
    /// configured, so runtime `subscribe`/`unsubscribe` can receive messages.
    /// See [`crate::commands::pubsub::PubSubCommands`].
    pub force_pubsub_channel: bool,
    /// Custom CA certificate(s) (PEM bytes) to trust when verifying the server
    /// under [`TlsConfig::SecureTls`]. Lowered into
    /// `ConnectionRequest::root_certs`. Empty = use the system trust store.
    pub root_certs: Vec<Vec<u8>>,
    /// Client certificate + private key for **mutual TLS**. Set via
    /// [`Self::client_identity`]. Only meaningful together with
    /// [`TlsConfig::SecureTls`].
    pub client_identity: Option<ClientIdentity>,
}

impl_common_config_builders!(GlideClientConfiguration);

impl GlideClientConfiguration {
    /// Create a standalone configuration for the given addresses.
    pub fn new(addresses: Vec<NodeAddress>) -> Self {
        GlideClientConfiguration {
            addresses,
            unix_socket_path: None,
            tls: TlsConfig::NoTls,
            credentials: None,
            read_from: ReadFrom::Primary,
            node_discovery_mode: NodeDiscoveryMode::Standard,
            request_timeout: None,
            connection_timeout: None,
            reconnect_strategy: None,
            database_id: 0,
            client_name: None,
            protocol: ProtocolVersion::default(),
            inflight_requests_limit: None,
            lazy_connect: false,
            pubsub_subscriptions: None,
            force_pubsub_channel: false,
            root_certs: Vec::new(),
            client_identity: None,
        }
    }

    /// Create a standalone configuration that connects through the server's Unix domain
    /// socket at the absolute `path` (Unix platforms only).
    pub fn with_unix_socket(path: impl Into<PathBuf>) -> Self {
        let mut cfg = Self::new(Vec::new());
        cfg.unix_socket_path = Some(path.into());
        cfg
    }

    /// Build a configuration from a connection URL.
    ///
    /// Supports Redis URLs:
    ///
    /// ```
    /// use glide::GlideClientConfiguration;
    /// let url = "redis://user:pass@localhost:6379/2";
    /// let cfg = GlideClientConfiguration::from_url(url).unwrap();
    /// assert_eq!(cfg.database_id, 2);
    /// ```
    ///
    /// `rediss://` enables TLS with full verification;
    /// `rediss://…/#insecure` disables certificate verification.
    ///
    /// `unix:///path/to/valkey.sock` (or `redis+unix://`) connects through a Unix domain socket;
    /// pass `db`, `user`, `pass` and `resp3=true` as query parameters.
    ///
    /// Does not support Valkey URLs (`valkey://`, `valkeys://` or `valkey+unix://`).
    // TODO #7031: Accept `valkey://` and `valkeys://` schemes.
    pub fn from_url(url: impl AsRef<str>) -> crate::ValkeyResult<Self> {
        // Parse once: the Unix socket checks and the connection info share the parsed URL.
        let info = match redis::parse_redis_url(url.as_ref()) {
            Some(parsed) => {
                redis::IntoConnectionInfo::into_connection_info(check_unix_socket_url(parsed)?)
                    .map_err(|e| crate::error::GlideError::Configuration(e.to_string()))?
            }
            None => to_redis_connection_info(url)?,
        };
        let mut cfg = match info.addr {
            redis::ConnectionAddr::Unix(path) => Self::with_unix_socket(path),
            addr => {
                let (address, tls) = split_connection_addr(addr)?;
                Self::new(vec![address]).tls(tls)
            }
        };
        cfg.database_id = info.redis.db;
        cfg.protocol = from_redis_protocol(info.redis.protocol);
        cfg.client_name = info.redis.client_name;
        cfg.credentials = credentials_from_info(info.redis.username, info.redis.password);

        Ok(cfg)
    }

    /// Set database id.
    pub fn database_id(mut self, db: i64) -> Self {
        self.database_id = db;
        self
    }

    /// Set how the client discovers node roles and topology.
    pub fn node_discovery_mode(mut self, mode: NodeDiscoveryMode) -> Self {
        self.node_discovery_mode = mode;
        self
    }

    pub(crate) fn to_request(&self) -> ConnectionRequest {
        let mut req = self.common_request();
        // Kept next to `addresses`, so the core rejects a socket combined with TCP addresses.
        req.addresses
            .extend(self.unix_socket_path.iter().map(|path| CoreNodeAddress {
                host: String::new(),
                port: 0,
                unix_socket_path: Some(path.clone()),
            }));
        req.cluster_mode_enabled = false;
        req.database_id = self.database_id;
        req.node_discovery_mode = self.node_discovery_mode.to_core();
        req
    }
}

/// redis-rs ignores a Unix socket URL's userinfo, a `localhost` host, the fragment and unknown
/// query keys, so reject the forms it would silently misread. It also form-decodes the query,
/// turning `+` into a space, so return the URL with `+` percent-encoded to keep it literal.
fn check_unix_socket_url(mut parsed: url::Url) -> crate::ValkeyResult<url::Url> {
    if !matches!(parsed.scheme(), "unix" | "redis+unix") {
        return Ok(parsed);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(crate::error::GlideError::Configuration(
            "Unix socket URL must pass credentials as `user` and `pass` query parameters".into(),
        ));
    }
    if parsed.host_str().is_some_and(|host| !host.is_empty()) {
        return Err(crate::error::GlideError::Configuration(
            "Unix socket URL must not contain a host".into(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(crate::error::GlideError::Configuration(
            "Unix socket URL must not contain a fragment; encode `#` as `%23`".into(),
        ));
    }
    // Errors never echo a key or value: a mistyped separator can put a password inside one.
    if parsed
        .query_pairs()
        .any(|(key, _)| !matches!(key.as_ref(), "db" | "user" | "pass" | "resp3"))
    {
        return Err(crate::error::GlideError::Configuration(
            "Unsupported query parameter in Unix socket URL; use `db`, `user`, `pass` or `resp3`"
                .into(),
        ));
    }
    if let Some(query) = parsed
        .query()
        .filter(|query| query.contains('+'))
        .map(|query| query.replace('+', "%2B"))
    {
        parsed.set_query(Some(&query));
    }
    Ok(parsed)
}
