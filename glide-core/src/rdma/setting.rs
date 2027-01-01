// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! What a connection request asked of RDMA, and why it may not be honored.
//!
//! Present in every build, so a request for RDMA can be refused with a reason
//! when the `rdma` feature is off.

#[cfg(feature = "rdma")]
use glide_rdma::FabricConfig;

/// What a connection request asked of RDMA and whether it can be honored.
#[derive(Debug, Clone, Default)]
pub enum RdmaSetting {
    /// No RDMA was requested. The zero-cost default.
    #[default]
    Absent,
    /// RDMA was requested but cannot be honored, for this reason.
    Rejected(RdmaUnavailable),
    /// RDMA was requested and the configuration is usable.
    #[cfg(feature = "rdma")]
    Configured(FabricConfig),
    /// As [`Self::Configured`], sharing one fabric with the process's other
    /// clients of `group`. See [`crate::client::Client::rdma_parked_bytes`] for
    /// the lifetime of memory parked on that fabric.
    #[cfg(feature = "rdma")]
    Shared { group: String, config: FabricConfig },
}

/// The reason a requested RDMA configuration cannot be honored.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RdmaUnavailable {
    /// No RDMA support compiled in but the configuration is valid.
    #[error(
        "this build of GLIDE has no RDMA support compiled in; \
         it was built from source without the `rdma` feature."
    )]
    NotCompiledIn,

    /// No provider was named.
    #[error("an RDMA configuration requires a provider; none was set")]
    NoProviderConfigured,

    /// The `tcp` provider was asked for, but this build has only `efa-direct`.
    #[error(
        "this build of GLIDE has no `tcp` RDMA provider; it is for development and \
         tests only, in a build with the `rdma-tcp-dev` feature."
    )]
    TcpProviderNotBuilt,

    /// A node did not recognise the RDMA commands, so whatever module serves them
    /// is not loaded there.
    #[error("node {node} has no RDMA module loaded")]
    ServerModuleMissing {
        /// The node that answered without the module.
        node: String,
    },

    /// A node answered the handshake with an error of its own, for example a
    /// `READONLY` from a node that will not take writes. The current module
    /// accepts the handshake on replicas, but transfers are only routed to
    /// primaries because the module does not replicate its objects yet.
    #[error("node {node} refused the RDMA handshake: {reason}")]
    HandshakeRefused {
        /// The node that refused.
        node: String,
        /// What it said.
        reason: String,
    },

    /// The handshake reply could not be read.
    #[error("node {node} returned a malformed BLOB.RDMA_HELLO reply: {reason}")]
    MalformedHandshake {
        /// The node that answered.
        node: String,
        /// What was wrong with the reply.
        reason: String,
    },

    /// The node accepted the handshake, but this client could not open its side
    /// of the session.
    #[error("could not open the RDMA session with node {node}: {reason}")]
    SessionNotOpened {
        /// The node that accepted the handshake.
        node: String,
        /// Why the session could not be opened.
        reason: String,
    },

    /// An earlier handshake on the same connection ended without this client
    /// learning whether the node opened a session, for example because it was
    /// cancelled. The node refuses a second handshake on that connection.
    #[error(
        "an earlier RDMA handshake with node {node} on this connection did not finish; \
         the connection is being replaced"
    )]
    HandshakeUnsettled {
        /// The node the handshake was sent to.
        node: String,
    },

    /// Another setting of the same request cannot be used together with RDMA.
    #[error("RDMA cannot be combined with {0}")]
    IncompatibleSetting(IncompatibleSetting),

    /// The requested group name or configuration was rejected.
    #[cfg(feature = "rdma")]
    #[error("fabric configuration error: {0}")]
    GroupConfiguration(String),

    /// The fabric refused the configuration.
    #[cfg(feature = "rdma")]
    #[error("{0}")]
    Fabric(#[from] glide_rdma::RdmaError),
}

/// A connection setting that cannot be used on the same client as RDMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompatibleSetting {
    /// Compression is enabled.
    Compression,
    /// `lazy_connect` or `connect_in_background` is set.
    LazyConnect,
    /// The client is in read-only mode.
    ReadOnly,
    /// Nodes are found by static discovery.
    StaticDiscovery,
    /// The client is created for a connection pool.
    ConnectionPool,
}

impl std::fmt::Display for IncompatibleSetting {
    /// Names the setting and says why it conflicts, to follow
    /// "RDMA cannot be combined with ".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Compression => {
                "compression: an RDMA read transfers stored bytes directly and does \
                 not decompress them. Use separate clients, one per feature."
            }
            Self::LazyConnect => "lazy_connect or connect_in_background yet.",
            Self::ReadOnly => {
                "read-only mode: the transfer commands are not recognised as readonly \
                 commands, so a read-only client rejects them. RDMA transfers run \
                 against the primary."
            }
            Self::StaticDiscovery => "static node discovery, which is meant for proxies.",
            Self::ConnectionPool => "connection pooling yet.",
        })
    }
}

impl RdmaSetting {
    /// Whether the request asked for RDMA at all
    pub fn is_requested(&self) -> bool {
        !matches!(self, RdmaSetting::Absent)
    }

    /// A fragment for the connection log, empty when RDMA was not requested.
    pub fn log_summary(&self) -> String {
        match self {
            RdmaSetting::Absent => String::new(),
            RdmaSetting::Rejected(reason) => format!("\nRDMA: unavailable ({reason})"),
            #[cfg(feature = "rdma")]
            RdmaSetting::Configured(config) => {
                let interface = config
                    .interface()
                    .map(|interface| format!(", interface: {interface}"))
                    .unwrap_or_default();
                let bind = config
                    .bind()
                    .map(|bind| format!(", bind: {bind}"))
                    .unwrap_or_default();
                let device_memory = if config.device_memory() {
                    ", device memory"
                } else {
                    ""
                };
                format!(
                    "\nRDMA: {:?}{interface}{bind}{device_memory}",
                    config.provider()
                )
            }
            #[cfg(feature = "rdma")]
            RdmaSetting::Shared { group, config } => format!(
                "{}, fabric group: {group}",
                RdmaSetting::Configured(config.clone()).log_summary()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_setting_logs_nothing() {
        assert_eq!(RdmaSetting::Absent.log_summary(), "");
    }

    #[cfg(feature = "rdma")]
    #[test]
    fn a_setting_with_device_memory_says_so_in_the_log() {
        let config = glide_rdma::FabricConfig::new(glide_rdma::Provider::EfaDirect);
        assert_eq!(
            RdmaSetting::Configured(config.clone()).log_summary(),
            "\nRDMA: EfaDirect"
        );
        assert_eq!(
            RdmaSetting::Configured(config.with_device_memory()).log_summary(),
            "\nRDMA: EfaDirect, device memory"
        );
    }

    #[cfg(feature = "rdma")]
    #[test]
    fn a_configured_setting_logs_its_fabric_and_any_group() {
        use glide_rdma::Provider;
        // efa-direct, as `rdma` alone has no tcp provider; nothing is opened here.
        let config = || {
            FabricConfig::new(Provider::EfaDirect)
                .with_interface("lo")
                .with_bind("127.0.0.1")
        };
        assert_eq!(
            RdmaSetting::Configured(config()).log_summary(),
            "\nRDMA: EfaDirect, interface: lo, bind: 127.0.0.1"
        );
        let shared = RdmaSetting::Shared {
            group: "workers".to_string(),
            config: config(),
        };
        assert_eq!(
            shared.log_summary(),
            "\nRDMA: EfaDirect, interface: lo, bind: 127.0.0.1, fabric group: workers"
        );
    }

    #[test]
    fn each_incompatible_setting_is_named_in_its_error() {
        for (setting, name) in [
            (IncompatibleSetting::Compression, "compression"),
            (IncompatibleSetting::LazyConnect, "lazy_connect"),
            (IncompatibleSetting::ReadOnly, "read-only"),
            (
                IncompatibleSetting::StaticDiscovery,
                "static node discovery",
            ),
            (IncompatibleSetting::ConnectionPool, "connection pooling"),
        ] {
            let message = RdmaUnavailable::IncompatibleSetting(setting).to_string();
            assert!(
                message.starts_with(&format!("RDMA cannot be combined with {name}")),
                "{message}"
            );
        }
    }
}
