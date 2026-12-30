// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

#[cfg(test)]
mod test_monitor {
    use super::utilities;
    use super::utilities::get_shared_server_address;
    use glide_core::client::{
        MonitorClient, MonitorLine, MonitorLineCallback, NodeAddress, TlsMode,
    };
    use redis::{ConnectionInfo, GlideConnectionOptions, RedisConnectionInfo};
    use std::sync::{Arc, Mutex};

    fn monitor_conn_info() -> RedisConnectionInfo {
        RedisConnectionInfo {
            db: 0,
            username: None,
            password: None,
            protocol: redis::ProtocolVersion::RESP2,
            client_name: None,
            lib_name: None,
            lib_ver: None,
            cache: None,
            server_assisted_cache: false,
        }
    }

    fn make_collector() -> (MonitorLineCallback, Arc<Mutex<Vec<MonitorLine>>>) {
        let lines: Arc<Mutex<Vec<MonitorLine>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_clone = lines.clone();
        let cb: MonitorLineCallback = Arc::new(move |line| {
            lines_clone.lock().unwrap().push(line);
        });
        (cb, lines)
    }

    fn node_addr(server_addr: &redis::ConnectionAddr) -> NodeAddress {
        match server_addr {
            redis::ConnectionAddr::Tcp(host, port)
            | redis::ConnectionAddr::TcpTls { host, port, .. } => NodeAddress {
                host: host.clone(),
                port: *port,
                unix_socket_path: None,
            },
            redis::ConnectionAddr::Unix(path) => NodeAddress {
                host: String::new(),
                port: 0,
                unix_socket_path: Some(path.clone()),
            },
        }
    }

    #[tokio::test]
    async fn test_monitor_start_and_receive_line() {
        let server_addr = get_shared_server_address(false);
        utilities::wait_for_server_to_become_ready(&server_addr).await;
        let node_addr = node_addr(&server_addr);

        let (on_line, lines) = make_collector();
        let monitor = MonitorClient::new(&node_addr, monitor_conn_info(), TlsMode::NoTls, on_line)
            .await
            .expect("MonitorClient::new failed");

        let client = redis::Client::open(ConnectionInfo {
            addr: server_addr.clone(),
            redis: monitor_conn_info(),
        })
        .unwrap();
        let mut conn = client
            .get_multiplexed_async_connection(GlideConnectionOptions::default())
            .await
            .unwrap();
        let _: () = redis::cmd("SET")
            .arg("monitor_test_key")
            .arg("monitor_test_val")
            .query_async(&mut conn)
            .await
            .unwrap();

        // Generous deadline to tolerate slow/loaded CI; not a behavioral change.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if lines.lock().unwrap().iter().any(|l| {
                l.command == "SET" && l.args.first().map(|s| s.as_str()) == Some("monitor_test_key")
            }) {
                break;
            }
            let diagnostics = monitor.diagnostics();
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for SET line; monitor diagnostics: {diagnostics:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let (args, db, client_addr, timestamp) = {
            let found = lines.lock().unwrap();
            let set_line = found
                .iter()
                .find(|l| {
                    l.command == "SET"
                        && l.args.first().map(|s| s.as_str()) == Some("monitor_test_key")
                })
                .unwrap();
            (
                set_line.args.clone(),
                set_line.db,
                set_line.client_addr.clone(),
                set_line.timestamp,
            )
        };
        assert_eq!(args, vec!["monitor_test_key", "monitor_test_val"]);
        assert!(db >= 0);
        assert!(!client_addr.is_empty());
        assert!(timestamp > 0.0);

        monitor.stop_async().await;
    }

    #[tokio::test]
    async fn test_monitor_stop_no_lines_after_stop() {
        let server_addr = get_shared_server_address(false);
        utilities::wait_for_server_to_become_ready(&server_addr).await;
        let node_addr = node_addr(&server_addr);

        let (on_line, lines) = make_collector();
        let monitor = MonitorClient::new(&node_addr, monitor_conn_info(), TlsMode::NoTls, on_line)
            .await
            .expect("MonitorClient::new failed");

        monitor.stop_async().await;
        let count_after_stop = lines.lock().unwrap().len();

        // Issue a command after stop. It must not appear in the collected lines.
        let client = redis::Client::open(ConnectionInfo {
            addr: server_addr.clone(),
            redis: monitor_conn_info(),
        })
        .unwrap();
        let mut conn = client
            .get_multiplexed_async_connection(GlideConnectionOptions::default())
            .await
            .unwrap();
        let _: () = redis::cmd("SET")
            .arg("monitor_after_stop_key")
            .arg("val")
            .query_async(&mut conn)
            .await
            .unwrap();

        // The awaited write above is the proof the server was reached, and `stop_async`
        // joined the reader task, so no further line can reach the collector.
        let count_final = lines.lock().unwrap().len();
        assert_eq!(count_after_stop, count_final, "lines received after stop");
    }

    #[tokio::test]
    async fn test_monitor_stop_idempotent() {
        let server_addr = get_shared_server_address(false);
        utilities::wait_for_server_to_become_ready(&server_addr).await;
        let node_addr = node_addr(&server_addr);

        let (on_line, _lines) = make_collector();
        let mut monitor =
            MonitorClient::new(&node_addr, monitor_conn_info(), TlsMode::NoTls, on_line)
                .await
                .expect("MonitorClient::new failed");

        monitor.stop();
        monitor.stop(); // must not panic
    }

    /// A monitor on a server that requires client certificates connects with the request's
    /// root certificate and client certificate, whether the certificate is given as bytes or
    /// as paths.
    #[rstest::rstest]
    #[tokio::test]
    async fn test_monitor_connects_to_mtls_server_with_request_certificates(
        #[values(false, true)] path_based: bool,
    ) {
        let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
        let tls_paths = utilities::build_tls_file_paths(&tempdir);
        let client_crt = tempdir.path().join("client.crt");
        let client_key = tempdir.path().join("client.key");
        utilities::rotate_client_cert_and_key(&tls_paths, &client_crt, &client_key);
        let server = utilities::RedisServer::new_with_addr_tls_modules_and_spawner(
            redis::ConnectionAddr::TcpTls {
                host: "127.0.0.1".to_string(),
                port: utilities::get_available_port(),
                insecure: false,
                tls_params: None,
            },
            Some(tls_paths.clone()),
            &[],
            true,
            |cmd| cmd.spawn().expect("Failed to spawn server"),
        );
        let server_addr = server.get_client_addr();

        let (ca, cert, key) = (
            tls_paths.read_ca_cert_as_bytes(),
            std::fs::read(&client_crt).unwrap(),
            std::fs::read(&client_key).unwrap(),
        );
        let mut configuration = utilities::TestConfiguration {
            use_tls: true,
            root_certs: vec![ca.clone()],
            ..Default::default()
        };
        if path_based {
            configuration.client_cert_path = Some(client_crt.to_string_lossy().into_owned());
            configuration.client_key_path = Some(client_key.to_string_lossy().into_owned());
        } else {
            configuration.client_cert = Some(cert.clone());
            configuration.client_key = Some(key.clone());
        }
        let request = utilities::create_connection_request(
            std::slice::from_ref(&server_addr),
            &configuration,
        );

        // The server requires a client certificate, which `wait_for_server_to_become_ready`
        // doesn't send, so poll a connection that presents one.
        let node_addr = node_addr(&server_addr);
        let client = redis::Client::open(ConnectionInfo {
            addr: redis::ConnectionAddr::TcpTls {
                host: node_addr.host.clone(),
                port: node_addr.port,
                insecure: false,
                tls_params: Some(
                    redis::retrieve_tls_certificates(redis::TlsCertificates {
                        client_tls: Some(redis::ClientTlsConfig {
                            client_cert: cert,
                            client_key: key,
                        }),
                        root_cert: Some(ca),
                    })
                    .unwrap(),
                ),
            },
            redis: monitor_conn_info(),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut conn = loop {
            match client
                .get_multiplexed_async_connection(GlideConnectionOptions::default())
                .await
            {
                Ok(conn) => break conn,
                Err(err) => assert!(
                    std::time::Instant::now() < deadline,
                    "mTLS server did not become ready: {err}"
                ),
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };

        let tls_params = MonitorClient::tls_params(&request)
            .await
            .expect("the request's certificates should load");
        let (on_line, lines) = make_collector();
        let monitor = MonitorClient::new_with_tls_params(
            &node_addr,
            monitor_conn_info(),
            TlsMode::SecureTls,
            tls_params,
            on_line,
        )
        .await
        .expect("the monitor should present the request's certificates");

        let _: () = redis::cmd("SET")
            .arg("monitor_mtls_key")
            .arg("value")
            .query_async(&mut conn)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !lines.lock().unwrap().iter().any(|l| {
            l.command == "SET" && l.args.first().map(String::as_str) == Some("monitor_mtls_key")
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for SET line; monitor diagnostics: {:?}",
                monitor.diagnostics()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        monitor.stop_async().await;
    }
}
