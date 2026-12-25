// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use redis::{ErrorCategory, ErrorKind, RedisError};

#[repr(C)]
#[derive(Debug, Clone, PartialEq)]
pub enum RequestErrorType {
    Unspecified = 0,
    ExecAbort = 1,
    Timeout = 2,
    Disconnect = 3,
    CircuitBreakerOpen = 4,
    Closing = 5,
    Configuration = 6,
}

/// The wire code of `error`, one per [`ErrorCategory`].
pub fn error_type(error: &RedisError) -> RequestErrorType {
    match error.error_category() {
        ErrorCategory::Request => RequestErrorType::Unspecified,
        ErrorCategory::ExecAbort => RequestErrorType::ExecAbort,
        ErrorCategory::Timeout => RequestErrorType::Timeout,
        ErrorCategory::Connection => RequestErrorType::Disconnect,
        ErrorCategory::CircuitBreaker => RequestErrorType::CircuitBreakerOpen,
        ErrorCategory::Closing => RequestErrorType::Closing,
        ErrorCategory::Configuration => RequestErrorType::Configuration,
    }
}

/// The text of `error`. A server NOSCRIPT reply keeps the server's own text
/// (`NOSCRIPT detail`, or `NOSCRIPT` when the reply has no detail); any other error is
/// its `Display` text. Unlike [`error_message`], disconnect errors are not wrapped.
pub fn error_text(error: &RedisError) -> String {
    if error.kind() != ErrorKind::NoScriptError || !error.is_server_reply() {
        return error.to_string();
    }
    match error.detail().filter(|detail| !detail.is_empty()) {
        Some(detail) => format!("NOSCRIPT {detail}"),
        None => "NOSCRIPT".to_owned(),
    }
}

/// The message bindings report for `error`: [`error_text`], with disconnect errors
/// wrapped in a reconnect notice.
pub fn error_message(error: &RedisError) -> String {
    let error_message = error_text(error);
    if matches!(error_type(error), RequestErrorType::Disconnect) {
        format!("Received connection error `{error_message}`. Will attempt to reconnect")
    } else {
        error_message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_kind_keeps_its_wire_code() {
        use RequestErrorType::*;
        for (kind, code) in [
            (ErrorKind::ResponseError, Unspecified),
            (ErrorKind::ParseError, Disconnect),
            (ErrorKind::AuthenticationFailed, Disconnect),
            (ErrorKind::PermissionDenied, Unspecified),
            (ErrorKind::TypeError, Unspecified),
            (ErrorKind::ExecAbortError, ExecAbort),
            (ErrorKind::BusyLoadingError, Unspecified),
            (ErrorKind::NoScriptError, Unspecified),
            (ErrorKind::InvalidClientConfig, Configuration),
            (ErrorKind::Moved, Unspecified),
            (ErrorKind::Ask, Unspecified),
            (ErrorKind::TryAgain, Unspecified),
            (ErrorKind::ClusterDown, Unspecified),
            (ErrorKind::CrossSlot, Unspecified),
            (ErrorKind::MasterDown, Unspecified),
            // An io error kind without an io error inside, such as a TLS error.
            (ErrorKind::IoError, Unspecified),
            (ErrorKind::FatalSendError, Disconnect),
            (ErrorKind::FatalReceiveError, Disconnect),
            (ErrorKind::ClientError, Unspecified),
            (ErrorKind::CircuitBreakerOpen, CircuitBreakerOpen),
            (ErrorKind::ClientClosed, Closing),
            (ErrorKind::ExtensionError, Unspecified),
            (ErrorKind::ReadOnly, Unspecified),
            (ErrorKind::MasterNameNotFoundBySentinel, Unspecified),
            (ErrorKind::NoValidReplicasFoundBySentinel, Unspecified),
            (ErrorKind::EmptySentinelList, Unspecified),
            (ErrorKind::NotBusy, Unspecified),
            (ErrorKind::AllConnectionsUnavailable, Disconnect),
            (ErrorKind::ConnectionNotFoundForRoute, Disconnect),
            (ErrorKind::RESP3NotSupported, Unspecified),
            (ErrorKind::NotAllSlotsCovered, Unspecified),
            (ErrorKind::UserOperationError, Unspecified),
            (ErrorKind::ProtocolDesync, Unspecified),
        ] {
            let error = RedisError::from((kind, "an error"));
            assert_eq!(error_type(&error), code, "{kind:?}");
        }
    }

    #[test]
    fn every_io_error_keeps_its_wire_code() {
        use RequestErrorType::*;
        use std::io::ErrorKind as Io;
        for (kind, code) in [
            (Io::TimedOut, Timeout),
            (Io::WouldBlock, Timeout),
            (Io::ConnectionRefused, Disconnect),
            (Io::NotFound, Disconnect),
            (Io::ConnectionReset, Disconnect),
            (Io::ConnectionAborted, Disconnect),
            (Io::NotConnected, Disconnect),
            (Io::BrokenPipe, Disconnect),
            (Io::UnexpectedEof, Disconnect),
            (Io::PermissionDenied, Unspecified),
            (Io::Unsupported, Unspecified),
            (Io::Other, Unspecified),
        ] {
            let error = RedisError::from(std::io::Error::from(kind));
            assert_eq!(error_type(&error), code, "{kind:?}");
        }
    }

    /// An error reply exactly as the parser builds it from the wire.
    fn server_reply(wire: &[u8]) -> RedisError {
        redis::parse_redis_value(wire)
            .and_then(|reply| reply.extract_error())
            .expect_err("an error reply is an error")
    }

    #[test]
    fn noscript_reply_keeps_the_server_text() {
        for (wire, expected) in [
            (
                &b"-NOSCRIPT No matching script.\r\n"[..],
                "NOSCRIPT No matching script.",
            ),
            (
                b"-NOSCRIPT No matching script. Please use EVAL.\r\n",
                "NOSCRIPT No matching script. Please use EVAL.",
            ),
            (
                b"!28\r\nNOSCRIPT No matching script.\r\n",
                "NOSCRIPT No matching script.",
            ),
        ] {
            let error = server_reply(wire);
            assert_eq!(error_text(&error), expected);
            assert_eq!(error_message(&error), expected);
        }
    }

    #[test]
    fn noscript_reply_without_detail_is_the_code_alone() {
        for wire in [&b"-NOSCRIPT\r\n"[..], b"!8\r\nNOSCRIPT\r\n"] {
            let error = server_reply(wire);
            assert_eq!(error_message(&error), "NOSCRIPT");
        }
    }

    #[test]
    fn other_errors_keep_their_display_text() {
        for error in [
            server_reply(b"-ERR unknown command 'FOO'\r\n"),
            server_reply(b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"),
            server_reply(b"-NOTBUSY No scripts in execution right now.\r\n"),
            redis::RedisError::from((ErrorKind::NoScriptError, "built by the client")),
            redis::RedisError::from((
                redis::ErrorKind::ClientError,
                "Script execution failed",
                "NOSCRIPT No matching script.".to_string(),
            )),
        ] {
            assert_eq!(error_message(&error), error.to_string());
        }
    }

    #[test]
    fn disconnect_errors_keep_their_wrapper() {
        let error =
            redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert_eq!(error_type(&error), RequestErrorType::Disconnect);
        assert_eq!(
            error_message(&error),
            format!("Received connection error `{error}`. Will attempt to reconnect")
        );
    }
}
