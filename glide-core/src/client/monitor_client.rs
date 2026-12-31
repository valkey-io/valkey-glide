// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use super::{
    NodeAddress, TlsMode, validate_effective_lib_name, validate_effective_lib_ver,
    validate_unix_socket_address,
};
use futures::StreamExt;
use redis::{
    ConnectionAddr, ConnectionInfo, ErrorKind, RedisConnectionInfo, RedisError, RedisResult,
};
use tokio::sync::oneshot;

#[derive(Debug)]
pub struct MonitorLine {
    pub timestamp: f64,
    pub db: i64,
    pub client_addr: String,
    pub command: String,
    pub args: Vec<String>,
}

impl MonitorLine {
    /// Parse a raw monitor line. Returns None if the format is unrecognized.
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.strip_prefix('+').unwrap_or(raw);
        let (ts_part, rest) = s.split_once(" [")?;
        let timestamp: f64 = ts_part.trim().parse().ok()?;
        let (bracket_part, args_part) = rest.split_once(']')?;
        let (db_str, client_addr) = bracket_part.split_once(' ')?;
        let db: i64 = db_str.trim().parse().ok()?;
        let client_addr = client_addr.trim().to_string();
        let tokens = parse_quoted_tokens(args_part.trim());
        let mut iter = tokens.into_iter();
        let command = iter.next()?;
        let args: Vec<String> = iter.collect();
        Some(MonitorLine {
            timestamp,
            db,
            client_addr,
            command,
            args,
        })
    }
}

fn parse_quoted_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == '"' {
            chars.next();
            let mut token = String::new();
            loop {
                match chars.next() {
                    None | Some('"') => break,
                    Some('\\') => {
                        if let Some(escaped) = chars.next() {
                            token.push(escaped);
                        }
                    }
                    Some(ch) => token.push(ch),
                }
            }
            tokens.push(token);
        } else {
            chars.next();
        }
    }
    tokens
}

pub type MonitorLineCallback = Arc<dyn Fn(MonitorLine) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorDiagnostics {
    pub received_lines: usize,
    pub parsed_lines: usize,
    pub discarded_lines: usize,
    pub stream_ended: bool,
}

#[derive(Default)]
struct MonitorDiagnosticsState {
    received_lines: AtomicUsize,
    parsed_lines: AtomicUsize,
    discarded_lines: AtomicUsize,
    stream_ended: AtomicBool,
}

pub struct MonitorClient {
    task: Option<tokio::task::JoinHandle<()>>,
    stop_tx: Option<oneshot::Sender<()>>,
    diagnostics: Arc<MonitorDiagnosticsState>,
}

impl MonitorClient {
    /// Checks the request before any connection is attempted: library name and version, and the
    /// Unix domain socket address. [`MonitorClient::new`] runs this first. Errors are
    /// [`ErrorKind::InvalidClientConfig`]; callers that need to tell request validation apart from
    /// connection setup (which can also fail with that kind, e.g. TLS) can call this on its own.
    pub fn validate(
        address: &NodeAddress,
        redis_connection_info: &RedisConnectionInfo,
        tls_mode: TlsMode,
    ) -> RedisResult<()> {
        // Validate library name and version.
        if let Some(lib_name) = redis_connection_info.lib_name.as_deref() {
            validate_effective_lib_name(lib_name).map_err(|message| {
                RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "Invalid library name",
                    message,
                ))
            })?;
        }
        if let Some(lib_ver) = redis_connection_info.lib_ver.as_deref() {
            validate_effective_lib_ver(lib_ver).map_err(|message| {
                RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "Invalid library version",
                    message,
                ))
            })?;
        }

        validate_unix_socket_address(address, tls_mode != TlsMode::NoTls).map_err(|message| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "Invalid Unix domain socket address",
                message,
            ))
        })?;
        Ok(())
    }

    /// Builds the TLS parameters for a monitor connection from the certificate material in
    /// `request`: the custom root certificates, and the mTLS client certificate and key given as
    /// bytes or as paths. Applies the same checks as the regular client, and reads path-based
    /// material once: a monitor has a single connection that is never re-established, so
    /// certificate reload does not apply. Returns `None` when the request sets no material.
    #[cfg(feature = "proto")]
    pub async fn tls_params(
        request: &crate::connection_request::ConnectionRequest,
    ) -> RedisResult<Option<redis::TlsConnParams>> {
        fn non_empty(path: &Option<protobuf::Chars>) -> Option<&std::path::Path> {
            path.as_deref()
                .filter(|path| !path.is_empty())
                .map(std::path::Path::new)
        }
        let cert_path = non_empty(&request.client_cert_path);
        let key_path = non_empty(&request.client_key_path);
        let has_client_cert = !request.client_cert.is_empty();
        let has_client_key = !request.client_key.is_empty();
        super::validate_client_cert_config(
            has_client_cert,
            has_client_key,
            cert_path.is_some(),
            key_path.is_some(),
        )?;
        let root_certs: Vec<Vec<u8>> = request.root_certs.iter().map(|c| c.to_vec()).collect();
        let root_cert = super::combine_root_certs(&root_certs)?;
        if root_cert.is_none() && !has_client_cert && cert_path.is_none() {
            return Ok(None);
        }
        if request.tls_mode.enum_value_or_default() == crate::connection_request::TlsMode::NoTls {
            return Err(RedisError::from((
                ErrorKind::InvalidClientConfig,
                "TLS certificates provided but TLS is disabled",
            )));
        }
        if let (Some(cert_path), Some(key_path)) = (cert_path, key_path) {
            let (params, _) =
                crate::tls_reload::load_and_validate(cert_path, key_path, root_cert.as_deref())
                    .await
                    .map_err(|err| {
                        RedisError::from((
                            ErrorKind::InvalidClientConfig,
                            "TLS certificate reload configuration error",
                            err.to_string(),
                        ))
                    })?;
            return Ok(Some(params));
        }
        let client_tls = has_client_cert.then(|| redis::ClientTlsConfig {
            client_cert: request.client_cert.to_vec(),
            client_key: request.client_key.to_vec(),
        });
        redis::retrieve_tls_certificates(redis::TlsCertificates {
            client_tls,
            root_cert,
        })
        .map(Some)
    }

    pub async fn new(
        address: &NodeAddress,
        redis_connection_info: RedisConnectionInfo,
        tls_mode: TlsMode,
        on_line: MonitorLineCallback,
    ) -> RedisResult<Self> {
        Self::new_with_tls_params(address, redis_connection_info, tls_mode, None, on_line).await
    }

    /// Like [`MonitorClient::new`], connecting over TLS with `tls_params` (the bindings build them
    /// with `MonitorClient::tls_params`) instead of the platform's root certificates and no
    /// client certificate.
    pub async fn new_with_tls_params(
        address: &NodeAddress,
        redis_connection_info: RedisConnectionInfo,
        tls_mode: TlsMode,
        tls_params: Option<redis::TlsConnParams>,
        on_line: MonitorLineCallback,
    ) -> RedisResult<Self> {
        Self::validate(address, &redis_connection_info, tls_mode)?;

        // MonitorClient bypasses `get_connection_info`, so trim the IPv6 host here too.
        let host = crate::scope::strip_host_brackets(&address.host).to_string();
        let conn_addr = match (&address.unix_socket_path, tls_mode) {
            (Some(path), _) => ConnectionAddr::Unix(path.clone()),
            (None, TlsMode::NoTls) => ConnectionAddr::Tcp(host, address.port),
            (None, _) => ConnectionAddr::TcpTls {
                host,
                port: address.port,
                insecure: matches!(tls_mode, TlsMode::InsecureTls),
                tls_params,
            },
        };
        let conn_info = ConnectionInfo {
            addr: conn_addr,
            redis: RedisConnectionInfo {
                protocol: redis::ProtocolVersion::RESP2,
                ..redis_connection_info
            },
        };
        let client = redis::Client::open(conn_info)?;
        // `get_async_monitor` is the only available API for a dedicated non-pooled
        // monitor connection. The deprecation warning originates from its internal
        // use of `get_async_connection`, not from the method itself being removed.
        #[allow(deprecated)]
        let mut monitor = client.get_async_monitor().await?;
        monitor.monitor().await?;

        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (ready_tx, ready_rx) = oneshot::channel::<()>();
        let diagnostics = Arc::new(MonitorDiagnosticsState::default());
        let task_diagnostics = diagnostics.clone();
        let task = tokio::spawn(async move {
            let mut stream = monitor.into_on_message::<String>();
            let _ = ready_tx.send(());
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    item = stream.next() => match item {
                        Some(line) => {
                            task_diagnostics.received_lines.fetch_add(1, Ordering::Relaxed);
                            if let Some(parsed) = MonitorLine::parse(&line) {
                                task_diagnostics.parsed_lines.fetch_add(1, Ordering::Relaxed);
                                on_line(parsed);
                            } else {
                                task_diagnostics.discarded_lines.fetch_add(1, Ordering::Relaxed);
                                glide_logger::log_warn(
                                    "MonitorClient",
                                    format!("discarded an unparseable MONITOR line (length={})", line.len()),
                                );
                            }
                        }
                        None => {
                            task_diagnostics.stream_ended.store(true, Ordering::Relaxed);
                            glide_logger::log_warn(
                                "MonitorClient",
                                "MONITOR stream ended unexpectedly",
                            );
                            break;
                        }
                    },
                }
            }
        });
        let _ = ready_rx.await;

        Ok(Self {
            task: Some(task),
            stop_tx: Some(stop_tx),
            diagnostics,
        })
    }

    pub fn diagnostics(&self) -> MonitorDiagnostics {
        MonitorDiagnostics {
            received_lines: self.diagnostics.received_lines.load(Ordering::Relaxed),
            parsed_lines: self.diagnostics.parsed_lines.load(Ordering::Relaxed),
            discarded_lines: self.diagnostics.discarded_lines.load(Ordering::Relaxed),
            stream_ended: self.diagnostics.stream_ended.load(Ordering::Relaxed),
        }
    }

    pub async fn stop_async(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for MonitorClient {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_new_rejects_invalid_lib_name_before_network_setup() {
        let address = NodeAddress {
            host: "127.0.0.1".to_string(),
            port: 1,
            unix_socket_path: None,
        };
        let redis_connection_info = RedisConnectionInfo {
            lib_name: Some("invalid name".to_string()),
            ..Default::default()
        };

        let error = match MonitorClient::new(
            &address,
            redis_connection_info,
            TlsMode::NoTls,
            Arc::new(|_| {}),
        )
        .await
        {
            Ok(_) => panic!("invalid library name should fail monitor creation"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), ErrorKind::InvalidClientConfig);
        assert!(error.to_string().contains("library name"));
    }

    #[tokio::test]
    async fn test_new_rejects_invalid_lib_ver_before_network_setup() {
        let address = NodeAddress {
            host: "127.0.0.1".to_string(),
            port: 1,
            unix_socket_path: None,
        };
        let redis_connection_info = RedisConnectionInfo {
            lib_ver: Some("invalid version".to_string()),
            ..Default::default()
        };

        let error = match MonitorClient::new(
            &address,
            redis_connection_info,
            TlsMode::NoTls,
            Arc::new(|_| {}),
        )
        .await
        {
            Ok(_) => panic!("invalid library version should fail monitor creation"),
            Err(error) => error,
        };

        assert_eq!(error.kind(), ErrorKind::InvalidClientConfig);
        assert!(error.to_string().contains("library version"));
    }

    #[cfg(feature = "proto")]
    #[tokio::test]
    async fn test_tls_params_rejects_certificates_when_tls_is_disabled() {
        let mut request = crate::connection_request::ConnectionRequest::new();
        request.tls_mode = crate::connection_request::TlsMode::NoTls.into();
        request
            .root_certs
            .push(b"not parsed before the TLS check".to_vec().into());

        let error = MonitorClient::tls_params(&request)
            .await
            .expect_err("certificates with TLS off should be rejected");
        assert_eq!(error.kind(), ErrorKind::InvalidClientConfig);
        assert!(
            error
                .to_string()
                .contains("TLS certificates provided but TLS is disabled"),
            "{error}"
        );
    }

    #[test]
    fn test_validate_accepts_valid_request_and_rejects_unix_socket_with_tls() {
        let tcp = NodeAddress {
            host: "127.0.0.1".to_string(),
            port: 1,
            unix_socket_path: None,
        };
        let redis_connection_info = RedisConnectionInfo {
            lib_name: Some("GlideTest".to_string()),
            ..Default::default()
        };
        MonitorClient::validate(&tcp, &redis_connection_info, TlsMode::SecureTls)
            .expect("a valid TCP request over TLS should pass validation");

        let unix = NodeAddress {
            unix_socket_path: Some("/tmp/glide-monitor.sock".into()),
            ..tcp
        };
        let error = MonitorClient::validate(&unix, &redis_connection_info, TlsMode::SecureTls)
            .expect_err("TLS over a Unix domain socket should fail validation");
        assert_eq!(error.kind(), ErrorKind::InvalidClientConfig);
        assert!(error.to_string().contains("Unix domain socket"), "{error}");
    }

    #[test]
    fn test_parse_basic_set() {
        let raw = "+1678886400.123456 [0 127.0.0.1:12345] \"SET\" \"key\" \"value\"";
        let line = MonitorLine::parse(raw).unwrap();
        assert!((line.timestamp - 1678886400.123456).abs() < 1e-6);
        assert_eq!(line.db, 0);
        assert_eq!(line.client_addr, "127.0.0.1:12345");
        assert_eq!(line.command, "SET");
        assert_eq!(line.args, vec!["key", "value"]);
    }

    #[test]
    fn test_parse_no_args_ping() {
        let raw = "+1678886400.000000 [0 127.0.0.1:12345] \"PING\"";
        let line = MonitorLine::parse(raw).unwrap();
        assert_eq!(line.command, "PING");
        assert!(line.args.is_empty());
    }

    #[test]
    fn test_parse_without_plus_prefix() {
        let raw = "1678886400.000000 [0 127.0.0.1:12345] \"GET\" \"mykey\"";
        let line = MonitorLine::parse(raw).unwrap();
        assert_eq!(line.command, "GET");
        assert_eq!(line.args, vec!["mykey"]);
    }

    #[test]
    fn test_parse_escaped_chars() {
        let raw = "+1678886400.000000 [0 127.0.0.1:12345] \"SET\" \"key\" \"val\\\"quoted\\\"\"";
        let line = MonitorLine::parse(raw).unwrap();
        assert_eq!(line.args, vec!["key", "val\"quoted\""]);
    }

    #[test]
    fn test_parse_malformed_returns_none() {
        assert!(MonitorLine::parse("").is_none());
        assert!(MonitorLine::parse("not a monitor line").is_none());
        assert!(MonitorLine::parse("+notanumber [0 addr] \"CMD\"").is_none());
    }

    #[test]
    fn test_parse_quoted_tokens_basic() {
        let tokens = parse_quoted_tokens("\"SET\" \"key\" \"value\"");
        assert_eq!(tokens, vec!["SET", "key", "value"]);
    }

    #[test]
    fn test_parse_quoted_tokens_empty() {
        let tokens = parse_quoted_tokens("");
        assert!(tokens.is_empty());
    }
}
