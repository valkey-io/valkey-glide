//! Adds async IO support to redis.
use crate::cmd::{cmd, Cmd};
use crate::connection::{get_resp3_hello_command_error, RedisConnectionInfo};
use crate::pipeline::PipelineRetryStrategy;
use crate::types::{
    ErrorKind, FromRedisValue, InfoDict, ProtocolVersion, RedisError, RedisFuture, RedisResult,
    Value,
};
use ::tokio::io::{AsyncRead, AsyncWrite};
use async_trait::async_trait;
use futures_util::Future;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use crate::tls::TlsConnParams;

/// Enables the tokio compatibility
#[cfg(feature = "tokio-comp")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio-comp")))]
pub mod tokio;

/// Represents the ability of connecting via TCP or via Unix socket
#[async_trait]
pub(crate) trait RedisRuntime: AsyncStream + Send + Sync + Sized + 'static {
    /// Performs a TCP connection
    async fn connect_tcp(socket_addr: SocketAddr, tcp_nodelay: bool) -> RedisResult<Self>;

    // Performs a TCP TLS connection
    async fn connect_tcp_tls(
        hostname: &str,
        socket_addr: SocketAddr,
        insecure: bool,
        tls_params: &Option<TlsConnParams>,
        tcp_nodelay: bool,
    ) -> RedisResult<Self>;

    /// Performs a UNIX connection
    #[cfg(unix)]
    async fn connect_unix(path: &Path) -> RedisResult<Self>;

    fn spawn(f: impl Future<Output = ()> + Send + 'static);

    fn boxed(self) -> Pin<Box<dyn AsyncStream + Send + Sync>> {
        Box::pin(self)
    }
}

/// Trait for objects that implements `AsyncRead` and `AsyncWrite`
pub trait AsyncStream: AsyncRead + AsyncWrite {}
impl<S> AsyncStream for S where S: AsyncRead + AsyncWrite {}

/// An async abstraction over connections.
pub trait ConnectionLike {
    /// Sends an already encoded (packed) command into the TCP socket and
    /// reads the single response from it.
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value>;

    /// Sends multiple already encoded (packed) command into the TCP socket
    /// and reads `count` responses from it.  This is used to implement
    /// pipelining.
    /// Important - this function is meant for internal usage, since it's
    /// easy to pass incorrect `offset` & `count` parameters, which might
    /// cause the connection to enter an erroneous state. Users shouldn't
    /// call it, instead using the Pipeline::query_async function.
    #[doc(hidden)]
    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a crate::Pipeline,
        offset: usize,
        count: usize,
        pipeline_retry_strategy: Option<PipelineRetryStrategy>,
    ) -> RedisFuture<'a, Vec<Value>>;

    /// Returns the database this connection is bound to.  Note that this
    /// information might be unreliable because it's initially cached and
    /// also might be incorrect if the connection like object is not
    /// actually connected.
    fn get_db(&self) -> i64;

    /// Returns the state of the connection
    fn is_closed(&self) -> bool;

    /// Get the connection availibility zone
    fn get_az(&self) -> Option<String> {
        None
    }

    /// Set the connection availibility zone
    fn set_az(&mut self, _az: Option<String>) {}

    /// Update the node address used for PubSub tracking.
    /// Default implementation does nothing - only MultiplexedConnection implements this.
    fn update_push_manager_node_address(&mut self, _address: String) {
        // Default: no-op
    }
}

/// Implements ability to notify about disconnection events
#[async_trait]
pub trait DisconnectNotifier: Send + Sync {
    /// Notify about disconnect event
    fn notify_disconnect(&mut self);

    /// Wait for disconnect event with timeout
    async fn wait_for_disconnect_with_timeout(&self, max_wait: &Duration);

    /// Intended to be used with Box
    fn clone_box(&self) -> Box<dyn DisconnectNotifier>;
}

impl Clone for Box<dyn DisconnectNotifier> {
    fn clone(&self) -> Box<dyn DisconnectNotifier> {
        self.clone_box()
    }
}

// Helper function to extract and update availability zone from INFO command
async fn update_az_from_info<C>(con: &mut C) -> RedisResult<()>
where
    C: ConnectionLike,
{
    let info_res = con.req_packed_command(&cmd("INFO")).await;

    match info_res {
        Ok(value) => {
            let info_dict: InfoDict = FromRedisValue::from_redis_value(&value)?;
            if let Some(node_az) = info_dict.get::<String>("availability_zone") {
                con.set_az(Some(node_az));
            }
            Ok(())
        }
        Err(e) => {
            // Handle the error case for the INFO command
            Err(RedisError::from((
                ErrorKind::ResponseError,
                "Failed to execute INFO command. ",
                format!("{e:?}"),
            )))
        }
    }
}

/// Wraps a rejected RESP2 `AUTH`, keeping the server's reply, such as WRONGPASS.
///
/// A server without `AUTH` (or with it renamed) replies "unknown command" and echoes the
/// arguments, which include the password, so that reply is dropped, as
/// [`crate::connection::get_resp3_hello_command_error`] does for `HELLO`.
fn auth_error(e: RedisError) -> RedisError {
    if e.detail()
        .is_some_and(|detail| detail.starts_with("unknown command"))
    {
        return (
            ErrorKind::AuthenticationFailed,
            "Password authentication failed",
        )
            .into();
    }
    (
        ErrorKind::AuthenticationFailed,
        "Password authentication failed",
        e.to_string(),
    )
        .into()
}

// Initial setup for every connection.
async fn setup_connection<C>(
    connection_info: &RedisConnectionInfo,
    con: &mut C,
    // This parameter is set to 'true' if ReadFromReplica strategy is set to AZAffinity, AZAffinityReplicasAndPrimary, or AZAffinityAllNodes.
    // An INFO command will be triggered in the connection's setup to update the 'availability_zone' property.
    discover_az: bool,
) -> RedisResult<()>
where
    C: ConnectionLike,
{
    if connection_info.protocol != ProtocolVersion::RESP2 {
        let hello_cmd = resp3_hello(connection_info);
        let val: RedisResult<Value> = hello_cmd.query_async(con).await;
        if let Err(err) = val {
            return Err(get_resp3_hello_command_error(err));
        }
    } else if let Some(password) = &connection_info.password {
        let mut command = cmd("AUTH");
        if let Some(username) = &connection_info.username {
            command.arg(username);
        }
        match command.arg(password).query_async(con).await {
            Ok(Value::Okay) => (),
            Err(e) => {
                let err_msg = e.detail().ok_or((
                    ErrorKind::AuthenticationFailed,
                    "Password authentication failed",
                ))?;

                if !err_msg.contains("wrong number of arguments for 'auth' command") {
                    return Err(auth_error(e));
                }

                let mut command = cmd("AUTH");
                match command.arg(password).query_async(con).await {
                    Ok(Value::Okay) => (),
                    _ => {
                        fail!((
                            ErrorKind::AuthenticationFailed,
                            "Password authentication failed"
                        ));
                    }
                }
            }
            _ => {
                fail!((
                    ErrorKind::AuthenticationFailed,
                    "Password authentication failed"
                ));
            }
        }
    }

    if connection_info.db != 0 {
        match cmd("SELECT").arg(connection_info.db).query_async(con).await {
            Ok(Value::Okay) => (),
            // Keep the server's reply, such as NOAUTH.
            Err(e) => fail!((
                ErrorKind::ResponseError,
                "Redis server refused to switch database",
                e.to_string(),
            )),
            _ => fail!((
                ErrorKind::ResponseError,
                "Redis server refused to switch database"
            )),
        }
    }

    if let Some(client_name) = &connection_info.client_name {
        match cmd("CLIENT")
            .arg("SETNAME")
            .arg(client_name)
            .query_async(con)
            .await
        {
            Ok(Value::Okay) => {}
            Err(e) => fail!((
                ErrorKind::ResponseError,
                "Redis server refused to set client name",
                e.to_string(),
            )),
            _ => fail!((
                ErrorKind::ResponseError,
                "Redis server refused to set client name"
            )),
        }
    }

    if connection_info.server_assisted_cache {
        if connection_info.protocol == ProtocolVersion::RESP2 {
            return Err(RedisError::from((
                ErrorKind::InvalidClientConfig,
                "server_assisted_cache requires RESP3 protocol",
            )));
        }
        match cmd("CLIENT")
            .arg("TRACKING")
            .arg("ON")
            .arg("BCAST")
            .query_async(con)
            .await
        {
            Ok(Value::Okay) => {}
            Err(e) => return Err(tracking_error(e)),
            _ => {
                return Err(RedisError::from((
                    ErrorKind::ClientError,
                    "Unexpected response from CLIENT TRACKING ON BCAST",
                )));
            }
        }
    }

    if discover_az {
        update_az_from_info(con).await?;
    }

    // result is ignored, as per the command's instructions.
    // https://redis.io/commands/client-setinfo/
    let _: RedisResult<()> = crate::connection::client_set_info_pipeline(
        connection_info.lib_name.as_deref(),
        connection_info.lib_ver.as_deref(),
    )
    .query_async(con)
    .await;
    Ok(())
}

/// Wraps a failed `CLIENT TRACKING ON BCAST`.
///
/// A `NOPERM` or `ERR` reply from the server gets
/// [`ErrorKind::InvalidClientConfig`], so client creation fails at once.
/// A generic `ERR` is safe to treat as permanent because the server reports
/// states that clear with their own codes, such as `LOADING`, `BUSY` or
/// `TRYAGAIN`. Those, and failures that are not server replies, keep
/// [`ErrorKind::ClientError`] and are retried. The detail keeps the server's
/// error code and message.
fn tracking_error(e: RedisError) -> RedisError {
    let server_reply = e.is_server_reply();
    let permanent = server_reply
        && matches!(
            e.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ResponseError
        );
    let kind = if permanent {
        ErrorKind::InvalidClientConfig
    } else {
        ErrorKind::ClientError
    };
    let detail = match (server_reply, e.code(), e.detail()) {
        (true, Some(code), Some(detail)) => format!("{code} {detail}"),
        (true, Some(code), None) => code.to_string(),
        _ => e.to_string(),
    };
    RedisError::from((
        kind,
        "Failed to enable server-assisted client tracking",
        detail,
    ))
}

mod connection;
pub use connection::*;
mod multiplexed_connection;
pub use multiplexed_connection::*;
#[cfg(feature = "connection-manager")]
mod connection_manager;
#[cfg(feature = "connection-manager")]
#[cfg_attr(docsrs, doc(cfg(feature = "connection-manager")))]
pub use connection_manager::*;
mod runtime;
use crate::commands::resp3_hello;
pub(super) use runtime::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ServerError, ServerErrorKind};

    /// Parses a RESP error reply the way it arrives from the server.
    fn parsed_error(reply: &[u8]) -> RedisError {
        match crate::parse_redis_value(reply) {
            Ok(Value::ServerError(e)) => e.into(),
            other => panic!("expected a server error, got {other:?}"),
        }
    }

    #[test]
    fn auth_error_hides_an_echoed_password() {
        for reply in [
            // Redis 7.0+ and Valkey
            &b"-ERR unknown command 'AUTH', with args beginning with: 'app' 's3cretPW' \r\n"[..],
            // Redis before 7.0
            &b"-ERR unknown command `AUTH`, with args beginning with: `app`, `s3cretPW`, \r\n"[..],
        ] {
            let err = auth_error(parsed_error(reply));
            assert_eq!(err.kind(), ErrorKind::AuthenticationFailed);
            assert!(!format!("{err} {err:?}").contains("s3cretPW"), "{err:?}");
        }
    }

    #[test]
    fn tracking_error_noperm_is_permanent_and_keeps_reply() {
        let reply =
            b"-NOPERM User notrack has no permissions to run the 'client|tracking' command\r\n";
        let err = tracking_error(parsed_error(reply));
        assert_eq!(err.kind(), ErrorKind::InvalidClientConfig);
        assert_eq!(
            err.detail(),
            Some("NOPERM User notrack has no permissions to run the 'client|tracking' command")
        );
        assert!(err
            .to_string()
            .contains("Failed to enable server-assisted client tracking"));
    }

    #[test]
    fn tracking_error_err_reply_is_permanent() {
        let err = tracking_error(parsed_error(b"-ERR unknown subcommand 'TRACKING'\r\n"));
        assert_eq!(err.kind(), ErrorKind::InvalidClientConfig);
        assert_eq!(err.detail(), Some("ERR unknown subcommand 'TRACKING'"));
    }

    #[test]
    fn tracking_error_reply_without_message_keeps_code() {
        let err = tracking_error(
            ServerError::KnownError {
                kind: ServerErrorKind::PermissionDenied,
                detail: None,
            }
            .into(),
        );
        assert_eq!(err.kind(), ErrorKind::InvalidClientConfig);
        assert_eq!(err.detail(), Some("NOPERM"));
    }

    #[test]
    fn tracking_error_busy_is_transient() {
        let reply = b"-BUSY Valkey is busy running a script. You can only call FUNCTION KILL or SCRIPT KILL.\r\n";
        let err = tracking_error(parsed_error(reply));
        assert_eq!(err.kind(), ErrorKind::ClientError);
        assert_eq!(
            err.detail(),
            Some("BUSY Valkey is busy running a script. You can only call FUNCTION KILL or SCRIPT KILL.")
        );
    }

    #[test]
    fn tracking_error_local_response_error_is_transient() {
        let err = tracking_error(RedisError::from((
            ErrorKind::ResponseError,
            "raised by the client",
        )));
        assert_eq!(err.kind(), ErrorKind::ClientError);
        assert!(err.detail().unwrap().contains("raised by the client"));
    }

    #[test]
    fn tracking_error_io_error_is_transient() {
        let err = tracking_error(
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "connection closed").into(),
        );
        assert_eq!(err.kind(), ErrorKind::ClientError);
        assert!(err.detail().unwrap().contains("connection closed"));
    }
}
