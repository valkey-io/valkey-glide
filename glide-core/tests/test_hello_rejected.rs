// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

/// A server with `HELLO` renamed answers the RESP3 handshake with
/// "unknown command 'HELLO', with args beginning with: '3' 'AUTH' <user> <password>".
/// Client creation must fail without that password in the error.
#[cfg(test)]
mod hello_rejected_tests {
    use super::utilities::cluster::LONG_CLUSTER_TEST_TIMEOUT;
    use super::utilities::*;
    use glide_core::client::Client;
    use redis::{ConnectionAddr, GlideConnectionOptions, RedisConnectionInfo};
    use rstest::rstest;
    use std::time::Duration;

    const USERNAME: &str = "app";
    const PASSWORD: &str = "fake-test-password-4242";

    /// Starts a server without `HELLO`. The default user stays `nopass`, so the
    /// server echoes the arguments of the unknown command on every version.
    async fn start_hello_less_server(use_cluster: bool) -> (RedisServer, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        // A cluster node also listens on port + 10000. Keep that bus port free and
        // below Linux's ephemeral range (32768+); `--cluster-port` needs Redis 7.0.
        let port = std::iter::repeat_with(get_available_port)
            .find(|&port| {
                !use_cluster
                    || (port < 22768
                        && std::net::TcpListener::bind((
                            super::constants::IP_ADDRESS_V4,
                            port + 10000,
                        ))
                        .is_ok())
            })
            .unwrap();
        let addr = ConnectionAddr::Tcp(super::constants::IP_ADDRESS_V4.to_string(), port);
        let nodes_conf = dir.path().join("nodes.conf");
        let server =
            RedisServer::new_with_addr_tls_modules_and_spawner(addr, None, &[], false, |cmd| {
                cmd.args(["--save", "", "--appendonly", "no"])
                    .args(["--rename-command", "HELLO", ""])
                    .args([
                        "--user",
                        USERNAME,
                        "on",
                        &format!(">{PASSWORD}"),
                        "~*",
                        "+@all",
                    ])
                    .arg("--dir")
                    .arg(dir.path());
                if use_cluster {
                    cmd.args(["--cluster-enabled", "yes", "--cluster-config-file"])
                        .arg(&nodes_conf);
                }
                cmd.spawn()
                    .unwrap_or_else(|err| panic!("Failed to run {cmd:?}: {err}"))
            });

        // RESP2 and no credentials: setup sends no HELLO.
        let client = redis::Client::open(redis::ConnectionInfo {
            addr: server.get_client_addr(),
            redis: RedisConnectionInfo {
                protocol: redis::ProtocolVersion::RESP2,
                ..Default::default()
            },
        })
        .unwrap();
        let mut con = retry_until_timeout(
            || async {
                client
                    .get_multiplexed_async_connection(GlideConnectionOptions::default())
                    .await
                    .ok()
            },
            Duration::from_secs(10),
        )
        .await;
        if use_cluster {
            // ADDSLOTS rather than ADDSLOTSRANGE, which needs 7.0+.
            let _: redis::Value = redis::cmd("CLUSTER")
                .arg("ADDSLOTS")
                .arg((0..16384).collect::<Vec<u16>>())
                .query_async(&mut con)
                .await
                .expect("CLUSTER ADDSLOTS");
            retry_until_timeout(
                || {
                    let mut con = con.clone();
                    async move {
                        let info: String = redis::cmd("CLUSTER")
                            .arg("INFO")
                            .query_async(&mut con)
                            .await
                            .ok()?;
                        info.contains("cluster_state:ok").then_some(())
                    }
                },
                Duration::from_secs(10),
            )
            .await;
        }
        (server, dir)
    }

    fn connection_request(
        server: &RedisServer,
        use_cluster: bool,
        bounded_retries: bool,
    ) -> glide_core::client::ConnectionRequest {
        let configuration = TestConfiguration {
            cluster_mode: if use_cluster {
                ClusterMode::Enabled
            } else {
                ClusterMode::Disabled
            },
            // Retries that end before `connection_timeout`, so that, without the fix,
            // the server error is returned (and logged) instead of a generic timeout.
            connection_retry_strategy: bounded_retries.then_some(
                glide_core::connection_request::ConnectionRetryStrategy {
                    number_of_retries: 1,
                    factor: 10,
                    exponent_base: 2,
                    ..Default::default()
                },
            ),
            connection_info: Some(RedisConnectionInfo {
                username: Some(USERNAME.to_string()),
                password: Some(PASSWORD.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        create_connection_request(&[server.get_client_addr()], &configuration).into()
    }

    async fn create_client_error(server: &RedisServer, use_cluster: bool) -> String {
        let request = connection_request(server, use_cluster, true);
        match Client::new(request, None).await {
            Ok(_) => panic!("client creation succeeded against a server without HELLO"),
            Err(err) => format!("{err} | {err:?}"),
        }
    }

    /// Every log file in `dir`, concatenated.
    fn read_logs(dir: &std::path::Path) -> String {
        std::fs::read_dir(dir)
            .expect("log dir")
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default())
            .collect()
    }

    // Serial: the log test below redirects the process-wide glide logger.
    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_hello_rejected_error_does_not_contain_password(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            let (server, _dir) = start_hello_less_server(use_cluster).await;
            let error = create_client_error(&server, use_cluster).await;
            assert!(!error.contains(PASSWORD), "password leaked: {error}");
            assert!(
                error.contains("resp3"),
                "expected the RESP3-not-supported error, got: {error}"
            );
        });
    }

    /// With the default retry strategy, the rejected HELLO is permanent: creation
    /// fails at once instead of retrying until `connection_timeout`.
    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_hello_rejected_fails_fast_with_default_retries() {
        block_on_all(async move {
            let (server, _dir) = start_hello_less_server(false).await;
            let request = connection_request(&server, false, false);
            let start = std::time::Instant::now();
            let result = Client::new(request, None).await;
            let elapsed = start.elapsed();
            let error = match result {
                Ok(_) => panic!("client creation succeeded against a server without HELLO"),
                Err(err) => err.to_string(),
            };
            assert!(error.contains("resp3"), "unexpected error: {error}");
            assert!(
                elapsed < glide_core::client::DEFAULT_CONNECTION_TIMEOUT / 2,
                "creation took {elapsed:?}, so the error was retried"
            );
        });
    }

    /// Every pool and binding log line formats the error `Client::new` returns,
    /// so a clean error is necessary; this checks the core's own connection
    /// creation WARN at the default level. Standalone only: cluster creation
    /// doesn't log the server error.
    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_hello_rejected_default_log_does_not_contain_password() {
        let log_dir = tempfile::tempdir().expect("tempdir");
        // SAFETY: the other tests in this binary are serial with this one, and no
        // other thread reads the environment while the logger is redirected.
        unsafe { std::env::set_var("GLIDE_LOG_DIR", log_dir.path()) };
        glide_logger::init(Some(glide_logger::Level::Warn), Some("hello_rejected.log"));
        block_on_all(async move {
            let (server, _dir) = start_hello_less_server(false).await;
            create_client_error(&server, false).await;
        });
        let logs = read_logs(log_dir.path());
        assert!(
            logs.contains("Failed connecting to"),
            "the connection-failure path did not log; the test proves nothing"
        );
        assert!(
            !logs.contains(PASSWORD),
            "password leaked into the log:\n{logs}"
        );
    }

    /// The same WARN carries the node address and the error kind as typed
    /// fields, which `GLIDE_LOG_FORMAT=json` writes as their own JSON values.
    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_hello_rejected_log_has_address_and_error_kind_fields() {
        let log_dir = tempfile::tempdir().expect("tempdir");
        // SAFETY: as in the test above; `init` reads both variables before the
        // format one is removed.
        unsafe {
            std::env::set_var("GLIDE_LOG_DIR", log_dir.path());
            std::env::set_var("GLIDE_LOG_FORMAT", "json");
        }
        glide_logger::init(Some(glide_logger::Level::Warn), Some("hello_rejected.log"));
        unsafe { std::env::remove_var("GLIDE_LOG_FORMAT") };
        let address = block_on_all(async move {
            let (server, _dir) = start_hello_less_server(false).await;
            create_client_error(&server, false).await;
            server.get_client_addr().to_string()
        });
        let logs = read_logs(log_dir.path());
        let fields = logs
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|line| line["fields"].clone())
            .find(|fields| {
                fields["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("Failed connecting to"))
            })
            .unwrap_or_else(|| panic!("no connection creation WARN in:\n{logs}"));
        assert_eq!(fields["address"], address);
        assert_eq!(fields["error_kind"], "RESP3NotSupported");
    }
}
