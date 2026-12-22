// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! Error types for the GLIDE Rust client.
//!
//! Mirrors the Python exception hierarchy (`glide_shared.exceptions`):
//! `GlideError` is the base; specific kinds map 1:1 to the Python subclasses.

use redis::{ErrorKind, RedisError};
use thiserror::Error;

/// Base error type for the GLIDE client.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GlideError {
    /// The client is closed and can no longer be used. Unrecoverable.
    #[error("ClosingError: {0}")]
    Closing(String),

    /// The client was misconfigured.
    #[error("ConfigurationError: {0}")]
    Configuration(String),

    /// A connection could not be established or was lost.
    #[error("ConnectionError: {0}")]
    Connection(String),

    /// A transaction (MULTI/EXEC) was aborted.
    #[error("ExecAbortError: {0}")]
    ExecAbort(String),

    /// The server returned an error in response to a command.
    #[error("RequestError: {0}")]
    Request(String),

    /// A request timed out.
    #[error("TimeoutError: {0}")]
    Timeout(String),

    /// The client-side circuit breaker is open.
    #[error("CircuitBreakerError: {0}")]
    CircuitBreaker(String),
}

impl GlideError {
    /// Short human-readable name of the error class (matches the Python class name).
    pub fn class_name(&self) -> &'static str {
        match self {
            GlideError::Closing(_) => "ClosingError",
            GlideError::Configuration(_) => "ConfigurationError",
            GlideError::Connection(_) => "ConnectionError",
            GlideError::ExecAbort(_) => "ExecAbortError",
            GlideError::Request(_) => "RequestError",
            GlideError::Timeout(_) => "TimeoutError",
            GlideError::CircuitBreaker(_) => "CircuitBreakerError",
        }
    }

    /// The message payload of the error.
    pub fn message(&self) -> &str {
        match self {
            GlideError::Closing(m)
            | GlideError::Configuration(m)
            | GlideError::Connection(m)
            | GlideError::ExecAbort(m)
            | GlideError::Request(m)
            | GlideError::Timeout(m)
            | GlideError::CircuitBreaker(m) => m,
        }
    }

    pub(crate) fn from_redis_error(err: RedisError) -> Self {
        let msg = glide_core::errors::error_text(&err);
        // Mirror glide-core's `error_type` classifier (glide-core/src/errors.rs).
        if err.is_timeout() {
            GlideError::Timeout(msg)
        } else if err.is_unrecoverable_error() {
            GlideError::Connection(msg)
        } else {
            match err.kind() {
                ErrorKind::ExecAbortError => GlideError::ExecAbort(msg),
                ErrorKind::CircuitBreakerOpen => GlideError::CircuitBreaker(msg),
                ErrorKind::ClientClosed => GlideError::Closing(msg),
                ErrorKind::InvalidClientConfig => GlideError::Configuration(msg),
                _ => GlideError::Request(msg),
            }
        }
    }

    pub(crate) fn from_connection_error(err: glide_core::client::ConnectionError) -> Self {
        use glide_core::client::ConnectionError as CE;
        use glide_core::client::StandaloneClientConnectionError as SCE;
        match err {
            CE::Timeout => GlideError::Timeout("connection attempt timed out".to_string()),
            CE::Configuration(msg) | CE::CompressionConfiguration(msg) => {
                GlideError::Configuration(msg)
            }
            CE::Cluster(ref redis_err) if redis_err.kind() == ErrorKind::InvalidClientConfig => {
                GlideError::Configuration(redis_err.to_string())
            }
            CE::Standalone(SCE::FailedConnection(ref errs))
                if errs
                    .iter()
                    .any(|(_, e)| e.kind() == ErrorKind::InvalidClientConfig) =>
            {
                GlideError::Configuration(err.to_string())
            }
            CE::Standalone(SCE::NoAddressesProvided) => GlideError::Configuration(err.to_string()),
            other => GlideError::Connection(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Pure-logic error tests: [`GlideError::from_redis_error`] and
    //! [`GlideError::from_connection_error`] mapping into [`GlideError`], plus
    //! `class_name()`/`message()` for every variant.
    use super::*;
    use glide_core::client::ConnectionError as CE;

    // ---- From<RedisError> ------------------------------------------------

    #[test]
    fn redis_exec_abort_maps_to_exec_abort() {
        let err = RedisError::from((ErrorKind::ExecAbortError, "aborted"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::ExecAbort(_)));
        assert_eq!(g.class_name(), "ExecAbortError");
    }

    #[test]
    fn redis_circuit_breaker_maps_to_circuit_breaker() {
        let err = RedisError::from((ErrorKind::CircuitBreakerOpen, "open"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::CircuitBreaker(_)));
        assert_eq!(g.class_name(), "CircuitBreakerError");
    }

    #[test]
    fn redis_client_closed_maps_to_closing() {
        let err = RedisError::from((ErrorKind::ClientClosed, "reclaimed"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::Closing(_)));
    }

    #[test]
    fn redis_noscript_reply_keeps_the_server_text() {
        for (wire, expected) in [
            (
                &b"-NOSCRIPT No matching script.\r\n"[..],
                "NOSCRIPT No matching script.",
            ),
            (b"-NOSCRIPT\r\n", "NOSCRIPT"),
        ] {
            let err = redis::parse_redis_value(wire)
                .and_then(|reply| reply.extract_error())
                .expect_err("an error reply is an error");
            let g = GlideError::from_redis_error(err);
            assert!(matches!(g, GlideError::Request(_)));
            assert_eq!(g.message(), expected);
        }
    }

    #[test]
    fn redis_invalid_client_config_maps_to_configuration() {
        let err = RedisError::from((ErrorKind::InvalidClientConfig, "bad config"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::Configuration(_)));
        assert_eq!(g.class_name(), "ConfigurationError");
    }

    #[test]
    fn redis_response_error_maps_to_request() {
        let err = RedisError::from((ErrorKind::ResponseError, "wrong type"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::Request(_)));
        assert_eq!(g.class_name(), "RequestError");
    }

    #[test]
    fn redis_unknown_kind_maps_to_request() {
        // A kind we do not special-case falls through to Request.
        let err = RedisError::from((ErrorKind::TypeError, "type mismatch"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::Request(_)));
    }

    #[test]
    fn redis_io_error_maps_to_connection() {
        let io_err = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let err: RedisError = io_err.into();
        assert!(err.is_unrecoverable_error());
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::Connection(_)));
        assert_eq!(g.class_name(), "ConnectionError");
    }

    #[test]
    fn redis_client_error_maps_to_request() {
        let err = RedisError::from((ErrorKind::ClientError, "inflight limit reached"));
        let g = GlideError::from_redis_error(err);
        assert!(matches!(g, GlideError::Request(_)));
        assert_eq!(g.class_name(), "RequestError");
    }

    #[test]
    fn redis_real_io_timeout_maps_to_timeout() {
        let io_err = std::io::Error::new(std::io::ErrorKind::TimedOut, "slow");
        let err: RedisError = io_err.into();
        assert!(err.is_timeout());
        assert!(matches!(
            GlideError::from_redis_error(err),
            GlideError::Timeout(_)
        ));
    }

    #[test]
    fn redis_error_preserves_message() {
        let err = RedisError::from((ErrorKind::ResponseError, "custom detail"));
        let g = GlideError::from_redis_error(err);
        assert!(g.message().contains("custom detail"));
    }

    // ---- From<ConnectionError> ------------------------------------------

    #[test]
    fn connection_timeout_maps_to_timeout() {
        let g = GlideError::from_connection_error(CE::Timeout);
        assert!(matches!(g, GlideError::Timeout(_)));
        assert_eq!(g.class_name(), "TimeoutError");
    }

    #[test]
    fn connection_configuration_maps_to_configuration() {
        let g = GlideError::from_connection_error(CE::Configuration("nope".to_string()));
        assert!(matches!(g, GlideError::Configuration(_)));
        assert_eq!(g.message(), "nope");
    }

    #[test]
    fn connection_compression_configuration_maps_to_configuration() {
        let g = GlideError::from_connection_error(CE::CompressionConfiguration("nope".to_string()));
        assert!(matches!(g, GlideError::Configuration(_)));
        assert_eq!(g.message(), "nope");
    }

    #[test]
    fn connection_io_error_maps_to_connection() {
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let g = GlideError::from_connection_error(CE::IoError(io_err));
        assert!(matches!(g, GlideError::Connection(_)));
        assert_eq!(g.class_name(), "ConnectionError");
    }

    #[test]
    fn connection_cluster_error_maps_to_connection() {
        let redis_err = RedisError::from((ErrorKind::ResponseError, "cluster boom"));
        let g = GlideError::from_connection_error(CE::Cluster(redis_err));
        assert!(matches!(g, GlideError::Connection(_)));
    }

    #[test]
    fn connection_cluster_invalid_config_maps_to_configuration() {
        let redis_err = RedisError::from((ErrorKind::InvalidClientConfig, "mixed passwords"));
        let g = GlideError::from_connection_error(CE::Cluster(redis_err));
        assert!(matches!(g, GlideError::Configuration(_)));
    }

    #[test]
    fn connection_standalone_failed_connection_maps_to_connection() {
        use glide_core::client::StandaloneClientConnectionError as SCE;
        let redis_err = RedisError::from((ErrorKind::IoError, "refused"));
        let g = GlideError::from_connection_error(CE::Standalone(SCE::FailedConnection(vec![(
            None, redis_err,
        )])));
        assert!(matches!(g, GlideError::Connection(_)));
    }

    #[test]
    fn connection_standalone_with_one_invalid_config_node_maps_to_configuration() {
        use glide_core::client::StandaloneClientConnectionError as SCE;
        let g = GlideError::from_connection_error(CE::Standalone(SCE::FailedConnection(vec![
            (
                Some("a:6379".to_string()),
                RedisError::from((ErrorKind::IoError, "refused")),
            ),
            (
                Some("b:6379".to_string()),
                RedisError::from((ErrorKind::InvalidClientConfig, "no CA")),
            ),
            (
                Some("c:6379".to_string()),
                RedisError::from((ErrorKind::IoError, "refused")),
            ),
        ])));
        assert!(matches!(g, GlideError::Configuration(_)));
    }

    #[test]
    fn connection_standalone_no_addresses_maps_to_configuration() {
        use glide_core::client::StandaloneClientConnectionError as SCE;
        let g = GlideError::from_connection_error(CE::Standalone(SCE::NoAddressesProvided));
        assert!(matches!(g, GlideError::Configuration(_)));
        assert_eq!(g.class_name(), "ConfigurationError");
    }

    // ---- class_name() / message() for every variant --------------------

    #[test]
    fn class_names_for_all_variants() {
        assert_eq!(GlideError::Closing("x".into()).class_name(), "ClosingError");
        assert_eq!(
            GlideError::Configuration("x".into()).class_name(),
            "ConfigurationError"
        );
        assert_eq!(
            GlideError::Connection("x".into()).class_name(),
            "ConnectionError"
        );
        assert_eq!(
            GlideError::ExecAbort("x".into()).class_name(),
            "ExecAbortError"
        );
        assert_eq!(GlideError::Request("x".into()).class_name(), "RequestError");
        assert_eq!(GlideError::Timeout("x".into()).class_name(), "TimeoutError");
        assert_eq!(
            GlideError::CircuitBreaker("x".into()).class_name(),
            "CircuitBreakerError"
        );
    }

    #[test]
    fn message_for_all_variants() {
        assert_eq!(GlideError::Closing("a".into()).message(), "a");
        assert_eq!(GlideError::Configuration("b".into()).message(), "b");
        assert_eq!(GlideError::Connection("c".into()).message(), "c");
        assert_eq!(GlideError::ExecAbort("d".into()).message(), "d");
        assert_eq!(GlideError::Request("e".into()).message(), "e");
        assert_eq!(GlideError::Timeout("f".into()).message(), "f");
        assert_eq!(GlideError::CircuitBreaker("g".into()).message(), "g");
    }

    #[test]
    fn display_includes_class_and_message() {
        let e = GlideError::Timeout("slow".into());
        assert_eq!(e.to_string(), "TimeoutError: slow");
    }

    #[test]
    fn variants_are_clonable_and_comparable() {
        let a = GlideError::Request("same".into());
        let b = a.clone();
        assert_eq!(a, b);
        assert_ne!(a, GlideError::Request("different".into()));
    }
}
