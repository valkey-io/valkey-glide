// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

#[cfg(test)]
mod standalone_client_tests {
    use super::*;
    use crate::constants::{IP_ADDRESS_V4, IP_ADDRESS_V6};
    use crate::utilities::mocks::{Mock, ServerMock, SetInfoResponse};
    use glide_core::{
        client::{Client as GlideClient, ConnectionError, StandaloneClient},
        connection_request::{ProtocolVersion, ReadFrom},
    };
    use redis::{FromRedisValue, Value};
    use rstest::rstest;
    use std::collections::HashMap;
    use utilities::*;

    async fn get_connected_clients(client: &mut StandaloneClient) -> usize {
        let mut cmd = redis::Cmd::new();
        cmd.arg("CLIENT").arg("LIST");
        let result: Value = client.send_command(&cmd).await.expect("CLIENT LIST failed");
        match result {
            Value::BulkString(bytes) => {
                // Handles RESP2
                let s = String::from_utf8_lossy(&bytes);
                s.lines().count()
            }
            Value::VerbatimString { format: _, text } => {
                // Handles RESP3
                text.lines().count()
            }
            _ => {
                panic!("CLIENT LIST did not return a BulkString or VerbatimString, got: {result:?}")
            }
        }
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_STANDALONE_TEST_TIMEOUT)]
    #[cfg(feature = "standalone_heartbeat")]
    fn test_detect_disconnect_and_reconnect_using_heartbeat(#[values(false, true)] use_tls: bool) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        block_on_all(async move {
            let mut test_basics = setup_test_basics_tls(use_tls).await;
            let server = test_basics.server.expect("Server shouldn't be None");
            let address = server.get_client_addr();
            drop(server);

            // we use another thread, so that the creation of the server won't block the client work.
            std::thread::spawn(move || {
                block_on_all(async move {
                    let new_server = RedisServer::new_with_addr_and_modules(address.clone(), &[]);
                    wait_for_server_to_become_ready(&address).await;
                    let _ = sender.send(new_server);
                })
            });

            let _new_server = receiver.await;
            tokio::time::sleep(
                glide_core::client::HEARTBEAT_SLEEP_DURATION + std::time::Duration::from_secs(1),
            )
            .await;

            let mut get_command = redis::Cmd::new();
            get_command
                .arg("GET")
                .arg("test_detect_disconnect_and_reconnect_using_heartbeat");
            let get_result = test_basics.client.send_command(&get_command).await.unwrap();
            assert_eq!(get_result, Value::Nil);
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_automatic_reconnect(#[values(false, true)] use_tls: bool) {
        block_on_all(async move {
            let shared_config = TestConfiguration {
                use_tls,
                cluster_mode: ClusterMode::Disabled,
                shared_server: true,
                ..Default::default()
            };

            let mut validation_client = setup_test_basics_internal(&shared_config).await;

            let mut monitoring_client = setup_test_basics_internal(&shared_config).await;

            let mut info_clients_cmd = redis::Cmd::new();
            info_clients_cmd.arg("INFO").arg("CLIENTS");

            // validate 2 connected clients
            let info_clients: String = redis::from_owned_redis_value(
                monitoring_client
                    .client
                    .send_command(&info_clients_cmd)
                    .await
                    .unwrap(),
            )
            .unwrap();

            assert!(info_clients.contains("connected_clients:2"));

            kill_connection(&mut validation_client.client).await;

            // short sleep to allow the connections checker task to reconnect - 1s is enough since the detection should happen immediately
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            // validate 2 connected clients
            let info_clients: String = redis::from_owned_redis_value(
                monitoring_client
                    .client
                    .send_command(&info_clients_cmd)
                    .await
                    .unwrap(),
            )
            .unwrap();

            assert!(info_clients.contains("connected_clients:2"));

            assert_connected(&mut validation_client.client).await;
        });
    }

    #[derive(Clone, Copy, PartialEq)]
    enum CountOut {
        NodeNeverConnected,
        CreationCancelled,
        DroppedWhileReconnecting,
        Reconnected,
    }

    /// A connection leaves the telemetry count once, and only if it was counted:
    /// a node that never connected, a creation cancelled after one node connected,
    /// a client dropped after its reconnect counted the connection out, and a
    /// connection that reconnected each end where they started.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_connection_leaves_the_telemetry_count_once(
        #[values(
            CountOut::NodeNeverConnected,
            CountOut::CreationCancelled,
            CountOut::DroppedWhileReconnecting,
            CountOut::Reconnected
        )]
        case: CountOut,
    ) {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            wait_for_server_to_become_ready(&server.get_client_addr()).await;
            let mut addresses = vec![server.get_client_addr()];
            if matches!(
                case,
                CountOut::NodeNeverConnected | CountOut::CreationCancelled
            ) {
                // Accepts and never answers, so its node never connects and holds
                // creation open until the connection timeout.
                let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = silent.local_addr().unwrap().port();
                addresses.push(redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), port));
                tokio::spawn(async move {
                    let mut held = Vec::new();
                    while let Ok((stream, _)) = silent.accept().await {
                        held.push(stream);
                    }
                });
            }
            // Headroom: other tests leave the global count low, and a decrement
            // past zero saturates, which would hide a double count-out.
            glide_core::Telemetry::incr_total_connections(10);
            let before = glide_core::Telemetry::total_connections();
            let count_reaches = |n| {
                retry_until_timeout(
                    move || async move {
                        (glide_core::Telemetry::total_connections() == n).then_some(())
                    },
                    std::time::Duration::from_secs(5),
                )
            };

            let request = create_connection_request(&addresses, &Default::default());
            let create = tokio::spawn(StandaloneClient::create_client(
                request.into(),
                None,
                None,
                None,
            ));
            match case {
                CountOut::NodeNeverConnected => drop(create.await.unwrap().unwrap()),
                CountOut::CreationCancelled => {
                    count_reaches(before + 1).await;
                    create.abort();
                    let _ = create.await;
                }
                CountOut::DroppedWhileReconnecting => {
                    let client = create.await.unwrap().unwrap();
                    drop(server);
                    // The reconnect counts the dropped connection out.
                    count_reaches(before).await;
                    drop(client);
                }
                CountOut::Reconnected => {
                    let mut client = create.await.unwrap().unwrap();
                    let mut client_id = redis::Cmd::new();
                    client_id.arg("CLIENT").arg("ID");
                    let first: i64 = redis::from_owned_redis_value(
                        client.send_command(&client_id).await.unwrap(),
                    )
                    .unwrap();
                    kill_connection_via_addr(&server.get_client_addr(), None).await;
                    // A send on the killed connection fails and reconnects.
                    retry_until_timeout(
                        || {
                            let mut client = client.clone();
                            let client_id = client_id.clone();
                            async move {
                                let id = client.send_command(&client_id).await.ok()?;
                                (redis::from_owned_redis_value::<i64>(id).ok()? != first)
                                    .then_some(())
                            }
                        },
                        std::time::Duration::from_secs(5),
                    )
                    .await;
                    // The reconnect counted the connection out and in again.
                    count_reaches(before + 1).await;
                    drop(client);
                }
            }

            let after = glide_core::Telemetry::total_connections();
            glide_core::Telemetry::decr_total_connections(10);
            assert_eq!(after, before, "the count moved by the client's connections");
        });
    }

    /// A killed node doesn't reconnect, and its connection leaves the telemetry
    /// count once across the kill, a failed send and the client's drop.
    /// A-B: drops by 2 only without both the `counted` flag and the `was_dropped`
    /// check in `mark_as_dropped`.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_killed_standalone_node_does_not_reconnect() {
        block_on_all(async move {
            let mut test_basics = setup_test_basics_internal(&TestConfiguration {
                cluster_mode: ClusterMode::Disabled,
                shared_server: true,
                ..Default::default()
            })
            .await;
            // Headroom: other tests leave the global count low, and a decrement
            // past zero saturates, which would hide a double count-out.
            glide_core::Telemetry::incr_total_connections(10);
            let before = glide_core::Telemetry::total_connections();

            test_basics.client.kill();
            let mut ping = redis::Cmd::new();
            ping.arg("PING");
            test_basics
                .client
                .send_command(&ping)
                .await
                .expect_err("a send on a killed node fails");
            drop(test_basics.client);

            let counted_out = before - glide_core::Telemetry::total_connections();
            glide_core::Telemetry::decr_total_connections(10);
            assert_eq!(
                counted_out, 1,
                "a killed connection is counted out exactly once"
            );
        });
    }

    /// A send waiting for a reconnect fails once the client is killed. A-B: hangs
    /// without the kill's signal, spins without `get_connection`'s dropped check.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_killed_standalone_node_wakes_waiting_sends() {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            wait_for_server_to_become_ready(&server.get_client_addr()).await;
            let configuration = TestConfiguration {
                // A reconnect backoff longer than the wait below, so only the kill
                // can wake the waiting send.
                connection_retry_strategy: Some(
                    glide_core::connection_request::ConnectionRetryStrategy {
                        number_of_retries: 1,
                        factor: 5_000,
                        exponent_base: 2,
                        ..Default::default()
                    },
                ),
                ..Default::default()
            };
            let connection_request =
                create_connection_request(&[server.get_client_addr()], &configuration);
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            drop(server);

            // A send on the dead socket starts the reconnect.
            let mut ping = redis::Cmd::new();
            ping.arg("PING");
            while let Ok(Ok(_)) = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client.send_command(&ping),
            )
            .await
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }

            let mut waiting_client = client.clone();
            let waiter = tokio::spawn(async move {
                let mut ping = redis::Cmd::new();
                ping.arg("PING");
                waiting_client.send_command(&ping).await
            });
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(!waiter.is_finished(), "the send waits for the reconnect");

            client.kill();

            let result = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("the waiting send fails promptly after kill()")
                .expect("waiter task panicked");
            assert_eq!(
                result.map_err(|err| err.kind()),
                Err(redis::ErrorKind::ClientClosed)
            );
        });
    }

    /// A cached read fails after the kill. A-B: the cache hit succeeds while `kill`
    /// leaves the lock-free connection handle set.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_killed_standalone_node_rejects_cache_hits() {
        block_on_all(async move {
            let mut test_basics = setup_test_basics_internal(&TestConfiguration {
                cluster_mode: ClusterMode::Disabled,
                shared_server: true,
                client_side_cache: Some(glide_core::connection_request::ClientSideCache {
                    cache_id: "test_killed_standalone_cache".into(),
                    max_cache_kb: 1,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await;
            let mut set = redis::Cmd::new();
            set.arg("SET").arg("killed_cache_key").arg("value");
            test_basics.client.send_command(&set).await.unwrap();
            let mut get = redis::Cmd::new();
            get.arg("GET").arg("killed_cache_key");
            for _ in 0..2 {
                assert_eq!(
                    test_basics.client.send_command(&get).await.unwrap(),
                    Value::BulkString(b"value".to_vec().into())
                );
            }

            test_basics.client.kill();

            assert_eq!(
                test_basics
                    .client
                    .send_command(&get)
                    .await
                    .map_err(|err| err.kind()),
                Err(redis::ErrorKind::ClientClosed)
            );
        });
    }

    /// A reconnect whose dial completes after the kill installs nothing and sends no
    /// probe, so nothing reaches the new socket. A-B: without the dropped check before
    /// the install, the send after the kill succeeds on the new connection; without the
    /// one before the probe, the server sees its PING.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_killed_standalone_node_mid_reconnect_installs_nothing() {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let server_addr = match server.get_client_addr() {
                redis::ConnectionAddr::Tcp(host, port) => format!("{host}:{port}"),
                other => panic!("unexpected server address {other:?}"),
            };
            wait_for_server_to_become_ready(&server.get_client_addr()).await;

            // A proxy that holds the second connection (the reconnect's dial) until
            // `release` is notified.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_port = listener.local_addr().unwrap().port();
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::unbounded_channel();
            let proxy = tokio::spawn({
                let release = release.clone();
                async move {
                    for n in 0..u32::MAX {
                        let (mut inbound, _) = listener.accept().await.unwrap();
                        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
                        let release = release.clone();
                        let server_addr = server_addr.clone();
                        let task = tokio::spawn(async move {
                            if n == 1 {
                                release.notified().await;
                            }
                            let mut outbound =
                                tokio::net::TcpStream::connect(server_addr).await.unwrap();
                            let _ =
                                tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                            let _ = done_tx.send(());
                        });
                        accepted_tx.send((task, done_rx)).unwrap();
                    }
                }
            });

            let connection_request = create_connection_request(
                &[redis::ConnectionAddr::Tcp(
                    "127.0.0.1".to_string(),
                    proxy_port,
                )],
                &Default::default(),
            );
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            let (first, _) = accepted_rx.recv().await.expect("the initial connection");

            // Cut the initial connection; the client's next send reconnects.
            first.abort();
            let mut ping = redis::Cmd::new();
            ping.arg("PING");
            let _ = client.send_command(&ping).await;
            let (_second, second_done) =
                tokio::time::timeout(std::time::Duration::from_secs(5), accepted_rx.recv())
                    .await
                    .expect("the client reconnects")
                    .expect("the reconnect's dial");

            client.kill();
            let mut admin = redis::Client::open(redis::ConnectionInfo {
                addr: server.get_client_addr(),
                redis: Default::default(),
            })
            .unwrap()
            .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
            .await
            .unwrap();
            let _: () = redis::cmd("CONFIG")
                .arg("RESETSTAT")
                .query_async(&mut admin)
                .await
                .unwrap();
            release.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(2), second_done)
                .await
                .expect("the candidate connection closes")
                .expect("the proxy reports the close");
            let stats: String = redis::cmd("INFO")
                .arg("commandstats")
                .query_async(&mut admin)
                .await
                .unwrap();
            assert!(
                !stats.contains("cmdstat_ping"),
                "the killed reconnect sent its probe: {stats}"
            );

            let result = client.send_command(&ping).await;
            assert!(
                result.is_err(),
                "a send after the kill must not reach the new connection: {result:?}"
            );
            proxy.abort();
        });
    }

    /// A reconnect leaves the connection it replaces open, so requests in flight on
    /// it finish, and `kill` still closes it. The proxy stops forwarding the first
    /// connection's requests, which fills its send channel until a send fails and
    /// reconnects with the socket still open. A-B: with a kill in `reconnect`, the
    /// first `BLPOP` fails; without `kill` closing replaced connections, the second stays.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_reconnect_lets_outgoing_requests_finish() {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let server_addr = match server.get_client_addr() {
                redis::ConnectionAddr::Tcp(host, port) => format!("{host}:{port}"),
                other => panic!("unexpected server address {other:?}"),
            };
            wait_for_server_to_become_ready(&server.get_client_addr()).await;

            // Forwards every connection; the first one's client-to-server direction
            // pauses while `stalled` is true.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_port = listener.local_addr().unwrap().port();
            let (stall_tx, stall_rx) = tokio::sync::watch::channel(false);
            let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::unbounded_channel();
            let forwarded = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let proxy_forwarded = forwarded.clone();
            let proxy = tokio::spawn(async move {
                for n in 0..u32::MAX {
                    let (mut inbound, _) = listener.accept().await.unwrap();
                    let mut outbound = tokio::net::TcpStream::connect(server_addr.clone())
                        .await
                        .unwrap();
                    let mut stall_rx = stall_rx.clone();
                    let forwarded = proxy_forwarded.clone();
                    accepted_tx.send(()).unwrap();
                    tokio::spawn(async move {
                        if n > 0 {
                            let _ =
                                tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                            return;
                        }
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let (mut in_read, mut in_write) = inbound.into_split();
                        let (mut out_read, mut out_write) = outbound.into_split();
                        let replies = tokio::spawn(async move {
                            let _ = tokio::io::copy(&mut out_read, &mut in_write).await;
                        });
                        let mut buf = vec![0u8; 64 * 1024];
                        loop {
                            while *stall_rx.borrow_and_update() {
                                if stall_rx.changed().await.is_err() {
                                    break;
                                }
                            }
                            match in_read.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(read) => {
                                    if out_write.write_all(&buf[..read]).await.is_err() {
                                        break;
                                    }
                                    forwarded.fetch_add(read, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                        }
                        // Dropping the write half sends FIN, so the server closes its side.
                        drop(out_write);
                        replies.abort();
                    });
                }
            });

            let connection_request = create_connection_request(
                &[redis::ConnectionAddr::Tcp(
                    "127.0.0.1".to_string(),
                    proxy_port,
                )],
                &TestConfiguration {
                    request_timeout: Some(10_000),
                    ..Default::default()
                },
            );
            let client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            accepted_rx.recv().await.expect("the initial connection");
            let mut admin = redis::Client::open(redis::ConnectionInfo {
                addr: server.get_client_addr(),
                redis: Default::default(),
            })
            .unwrap()
            .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
            .await
            .unwrap();
            let blpop_count = |list: &str| list.lines().filter(|l| l.contains("cmd=blpop")).count();

            let blpop = |key: &'static str| {
                let mut client = client.clone();
                tokio::spawn(async move {
                    let mut blpop = redis::Cmd::new();
                    blpop.arg("BLPOP").arg(key).arg(0);
                    client.send_command(&blpop).await
                })
            };
            let first = blpop("reconnect_outgoing_a");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let list: String = redis::cmd("CLIENT")
                    .arg("LIST")
                    .query_async(&mut admin)
                    .await
                    .unwrap();
                if blpop_count(&list) == 1 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the BLPOP never blocked: {list}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // The server runs it once the first is served, so CLIENT LIST can't show it
            // yet; wait for the proxy to forward it instead.
            let before = forwarded.load(std::sync::atomic::Ordering::SeqCst);
            let second = blpop("reconnect_outgoing_b");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while forwarded.load(std::sync::atomic::Ordering::SeqCst) == before {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the second BLPOP never reached the server"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }

            // Fill the socket and the send channel until a send fails and reconnects.
            stall_tx.send(true).unwrap();
            let value = vec![b'x'; 256 * 1024];
            let senders: Vec<_> = (0..200)
                .map(|_| {
                    let mut client = client.clone();
                    let mut set = redis::Cmd::new();
                    set.arg("SET").arg("reconnect_outgoing_filler").arg(&value);
                    tokio::spawn(async move { client.send_command(&set).await })
                })
                .collect();
            tokio::time::timeout(std::time::Duration::from_secs(10), accepted_rx.recv())
                .await
                .expect("the client reconnects")
                .expect("the reconnect's dial");
            stall_tx.send(false).unwrap();

            let _: i64 = redis::cmd("LPUSH")
                .arg("reconnect_outgoing_a")
                .arg("job")
                .query_async(&mut admin)
                .await
                .unwrap();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(5), first)
                .await
                .expect("the first BLPOP returns")
                .expect("the first BLPOP task does not panic");
            assert_eq!(
                reply,
                Ok(Value::Array(vec![
                    Value::BulkString(b"reconnect_outgoing_a".to_vec().into()),
                    Value::BulkString(b"job".to_vec().into()),
                ]))
            );

            client.kill();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let list: String = redis::cmd("CLIENT")
                    .arg("LIST")
                    .query_async(&mut admin)
                    .await
                    .unwrap();
                if blpop_count(&list) == 0 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the killed client's replaced connection still blocks on BLPOP: {list}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let reply = tokio::time::timeout(std::time::Duration::from_secs(5), second)
                .await
                .expect("the second BLPOP returns")
                .expect("the second BLPOP task does not panic");
            assert!(reply.is_err(), "the killed BLPOP returned {reply:?}");
            for sender in senders {
                sender.abort();
            }
            proxy.abort();
        });
    }

    fn get_mock_addresses(mocks: &[ServerMock]) -> Vec<redis::ConnectionAddr> {
        mocks.iter().flat_map(|mock| mock.get_addresses()).collect()
    }

    fn create_primary_responses() -> HashMap<String, Value> {
        let mut primary_responses = std::collections::HashMap::new();
        primary_responses.insert(
            "*1\r\n$4\r\nPING\r\n".to_string(),
            Value::BulkString(b"PONG".to_vec().into()),
        );
        primary_responses.insert(
            "*2\r\n$4\r\nINFO\r\n$11\r\nREPLICATION\r\n".to_string(),
            Value::BulkString(b"role:master\r\nconnected_slaves:3\r\n".to_vec().into()),
        );
        primary_responses.insert(
            "*2\r\n$5\r\nHELLO\r\n$1\r\n3\r\n".to_string(),
            Value::Map(vec![
                (Value::BulkString(b"proto".to_vec().into()), Value::Int(3)),
                (
                    Value::BulkString(b"role".to_vec().into()),
                    Value::BulkString(b"master".to_vec().into()),
                ),
            ]),
        );
        primary_responses
    }

    fn create_replica_response() -> HashMap<String, Value> {
        let mut replica_responses = std::collections::HashMap::new();
        replica_responses.insert(
            "*1\r\n$4\r\nPING\r\n".to_string(),
            Value::BulkString(b"PONG".to_vec().into()),
        );
        replica_responses.insert(
            "*2\r\n$4\r\nINFO\r\n$11\r\nREPLICATION\r\n".to_string(),
            Value::BulkString(b"role:slave\r\n".to_vec().into()),
        );
        replica_responses.insert(
            "*2\r\n$5\r\nHELLO\r\n$1\r\n3\r\n".to_string(),
            Value::Map(vec![
                (Value::BulkString(b"proto".to_vec().into()), Value::Int(3)),
                (
                    Value::BulkString(b"role".to_vec().into()),
                    Value::BulkString(b"replica".to_vec().into()),
                ),
            ]),
        );
        replica_responses
    }
    fn create_primary_conflict_mock_two_primaries_one_replica() -> Vec<ServerMock> {
        let mut listeners: Vec<std::net::TcpListener> =
            (0..3).map(|_| get_listener_on_available_port()).collect();
        let primary_1 =
            ServerMock::new_with_listener(create_primary_responses(), listeners.pop().unwrap());
        let primary_2 =
            ServerMock::new_with_listener(create_primary_responses(), listeners.pop().unwrap());
        let replica =
            ServerMock::new_with_listener(create_replica_response(), listeners.pop().unwrap());
        vec![primary_1, primary_2, replica]
    }

    fn create_response_with_az(base: HashMap<String, Value>, az: &str) -> HashMap<String, Value> {
        let mut responses = base;
        responses.insert(
            "*1\r\n$4\r\nINFO\r\n".to_string(),
            Value::BulkString(format!("availability_zone:{az}\r\n").into_bytes().into()),
        );
        responses
    }

    fn create_primary_mock_with_replicas(replica_count: usize) -> Vec<ServerMock> {
        create_primary_mock_with_replicas_az(replica_count, None, &[])
    }

    /// Creates a primary and `replica_count` replica mock servers.
    /// Returns `[primary, replica_0, replica_1, ...]`.
    /// When `primary_az` is set, the primary's INFO response includes that AZ.
    /// `replica_azs` maps each replica index to an AZ; replicas without an entry get no AZ.
    fn create_primary_mock_with_replicas_az(
        replica_count: usize,
        primary_az: Option<&str>,
        replica_azs: &[&str],
    ) -> Vec<ServerMock> {
        let mut listeners: Vec<std::net::TcpListener> = (0..replica_count + 1)
            .map(|_| get_listener_on_available_port())
            .collect();

        let primary_responses = match primary_az {
            Some(az) => create_response_with_az(create_primary_responses(), az),
            None => create_primary_responses(),
        };
        let primary = ServerMock::new_with_listener(primary_responses, listeners.pop().unwrap());
        let mut mocks = vec![primary];

        for (i, listener) in listeners.into_iter().enumerate() {
            let responses = match replica_azs.get(i) {
                Some(az) => create_response_with_az(create_replica_response(), az),
                None => create_replica_response(),
            };
            mocks.push(ServerMock::new_with_listener(responses, listener));
        }
        mocks
    }

    struct ReadFromReplicaTestConfig {
        read_from: ReadFrom,
        expected_primary_reads: u16,
        expected_replica_reads: Vec<u16>,
        number_of_initial_replicas: usize,
        number_of_missing_replicas: usize,
        number_of_replicas_dropped_after_connection: usize,
        number_of_requests_sent: usize,
        client_az: Option<String>,
        primary_az: Option<String>,
        replica_azs: Vec<String>,
    }

    impl Default for ReadFromReplicaTestConfig {
        fn default() -> Self {
            Self {
                read_from: ReadFrom::Primary,
                expected_primary_reads: 3,
                expected_replica_reads: vec![0, 0, 0],
                number_of_initial_replicas: 3,
                number_of_missing_replicas: 0,
                number_of_replicas_dropped_after_connection: 0,
                number_of_requests_sent: 3,
                client_az: None,
                primary_az: None,
                replica_azs: vec![],
            }
        }
    }

    fn test_read_from_replica(config: ReadFromReplicaTestConfig) {
        let replica_az_refs: Vec<&str> = config.replica_azs.iter().map(|s| s.as_str()).collect();
        let mut servers = create_primary_mock_with_replicas_az(
            config.number_of_initial_replicas - config.number_of_missing_replicas,
            config.primary_az.as_deref(),
            &replica_az_refs,
        );
        let mut cmd = redis::cmd("GET");
        cmd.arg("foo");

        for server in servers.iter() {
            for _ in 0..config.number_of_requests_sent {
                server.add_response(&cmd, "$-1\r\n".to_string());
            }
        }

        let mut addresses = get_mock_addresses(&servers);
        for i in 4 - config.number_of_missing_replicas..4 {
            addresses.push(redis::ConnectionAddr::Tcp(
                "192.0.2.1".to_string(), // Use non-routable IP for fast connection failure
                6379 + i as u16,
            ));
        }
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_from = config.read_from.into();
        if let Some(ref az) = config.client_az {
            connection_request.client_az = az.clone().into();
        }

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            glide_logger::log_info(
                "Test",
                format!(
                    "Closing {} servers after connection established",
                    config.number_of_replicas_dropped_after_connection
                ),
            );
            for server in servers.drain(1..config.number_of_replicas_dropped_after_connection + 1) {
                server.close().await;
            }
            glide_logger::log_info(
                "Test",
                format!("sending {} messages", config.number_of_requests_sent),
            );

            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            for _ in 0..config.number_of_requests_sent {
                let _ = client.send_command(&cmd).await;
            }
        });

        let primary_reads = servers[0].get_number_of_received_commands();
        assert_eq!(
            primary_reads, config.expected_primary_reads,
            "Primary reads: expected {}, got {}",
            config.expected_primary_reads, primary_reads
        );

        let mut replica_reads: Vec<_> = servers
            .iter()
            .skip(1)
            .map(|mock| mock.get_number_of_received_commands())
            .collect();

        replica_reads.sort();

        assert!(
            config.expected_replica_reads <= replica_reads,
            "Replica reads: expected {:?}, got {:?}",
            config.expected_replica_reads,
            replica_reads
        );
    }

    fn assert_pipeline_routes_to_primary(pipeline: redis::Pipeline) {
        let servers = create_primary_mock_with_replicas(1);
        for server in &servers {
            for command in pipeline.cmd_iter() {
                server.add_response(command.as_ref(), "+OK\r\n".to_string());
            }
        }

        let command_count = pipeline.len();
        let addresses = get_mock_addresses(&servers);
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_from = ReadFrom::PreferReplica.into();

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            let result = client
                .send_pipeline(&pipeline, 0, command_count)
                .await
                .unwrap();
            assert_eq!(result.len(), command_count);
        });

        assert_eq!(
            servers[0].get_number_of_received_commands(),
            command_count as u16
        );
        assert_eq!(servers[1].get_number_of_received_commands(), 0);
    }

    #[rstest]
    #[case(ReadFrom::Primary, 4, 0)]
    #[case(ReadFrom::PreferReplica, 0, 4)]
    #[case(ReadFrom::AllNodes, 2, 2)]
    #[case(ReadFrom::AZAffinity, 0, 4)]
    #[case(ReadFrom::AZAffinityReplicasAndPrimary, 0, 4)]
    #[case(ReadFrom::AZAffinityAllNodes, 2, 2)]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_readonly_pipeline_uses_read_from_strategy(
        #[case] read_from: ReadFrom,
        #[case] expected_primary_reads: u16,
        #[case] expected_replica_reads: u16,
    ) {
        let servers = create_primary_mock_with_replicas_az(1, Some("test-az"), &["test-az"]);
        let mut first_get = redis::cmd("GET");
        first_get.arg("key-1");
        let mut second_get = redis::cmd("GET");
        second_get.arg("key-2");

        for server in &servers {
            for _ in 0..2 {
                server.add_response(&first_get, "$-1\r\n".to_string());
                server.add_response(&second_get, "$-1\r\n".to_string());
            }
        }

        let addresses = get_mock_addresses(&servers);
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_from = read_from.into();
        connection_request.client_az = "test-az".to_string().into();

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            let mut pipeline = redis::Pipeline::new();
            pipeline.add_command(first_get).add_command(second_get);

            for _ in 0..2 {
                let result = client.send_pipeline(&pipeline, 0, 2).await.unwrap();
                assert_eq!(result, vec![Value::Nil, Value::Nil]);
            }
        });

        assert_eq!(
            servers[0].get_number_of_received_commands(),
            expected_primary_reads
        );
        assert_eq!(
            servers[1].get_number_of_received_commands(),
            expected_replica_reads
        );
    }

    const CURSOR_CALLS: u16 = 4;
    const SCAN_REPLY: &str = "*2\r\n$1\r\n0\r\n*0\r\n";
    fn cursor_command(name: &str) -> redis::Cmd {
        let mut command = redis::cmd(name);
        match name {
            "SCAN" => command.arg("0"),
            "FT.AGGREGATE" => command.arg("index").arg("*").arg("WITHCURSOR"),
            _ => command.arg("key").arg("0"),
        };
        command
    }
    /// Sends `CURSOR_CALLS` calls of `command` and returns how many each server received.
    fn send_cursor_calls(
        servers: &[ServerMock],
        connection_request: glide_core::connection_request::ConnectionRequest,
        command: &redis::Cmd,
    ) -> Vec<u16> {
        for server in servers {
            for _ in 0..CURSOR_CALLS {
                server.add_response(command, SCAN_REPLY.to_string());
            }
        }
        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();
            for _ in 0..CURSOR_CALLS {
                client.send_command(command).await.unwrap();
            }
        });
        servers
            .iter()
            .map(|server| server.get_number_of_received_commands())
            .collect()
    }
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_cursor_commands_use_primary_with_read_from_strategy(
        #[values("SCAN", "HSCAN", "SSCAN", "ZSCAN", "FT.AGGREGATE")] name: &str,
        #[values(ReadFrom::PreferReplica, ReadFrom::AllNodes)] read_from: ReadFrom,
    ) {
        let servers = create_primary_mock_with_replicas(2);
        let mut connection_request =
            create_connection_request(&get_mock_addresses(&servers), &Default::default());
        connection_request.read_from = read_from.into();
        let received = send_cursor_calls(&servers, connection_request, &cursor_command(name));
        assert_eq!(received, [CURSOR_CALLS, 0, 0]);
    }
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_ft_aggregate_without_cursor_reads_from_replicas() {
        let servers = create_primary_mock_with_replicas(2);
        let mut connection_request =
            create_connection_request(&get_mock_addresses(&servers), &Default::default());
        connection_request.read_from = ReadFrom::PreferReplica.into();
        let mut aggregate = redis::cmd("FT.AGGREGATE");
        aggregate.arg("index").arg("*");
        let received = send_cursor_calls(&servers, connection_request, &aggregate);
        assert_eq!(received, [0, CURSOR_CALLS / 2, CURSOR_CALLS / 2]);
    }
    // There is no primary in read-only mode, so a scan stays on the first node instead.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_cursor_commands_stay_on_one_node_when_read_only() {
        let servers: Vec<_> = (0..3).map(|_| create_replica_only_mock()).collect();
        let mut connection_request =
            create_connection_request(&get_mock_addresses(&servers), &Default::default());
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::PreferReplica.into();
        let mut received =
            send_cursor_calls(&servers, connection_request, &cursor_command("HSCAN"));
        received.sort();
        assert_eq!(received, [0, 0, CURSOR_CALLS]);
    }
    /// A closed port as a node address, with no retries so it fails at once.
    fn unreachable_node_request(
        server: &ServerMock,
        unreachable_first: bool,
    ) -> glide_core::connection_request::ConnectionRequest {
        let port = get_listener_on_available_port()
            .local_addr()
            .unwrap()
            .port();
        let mut addresses = get_mock_addresses(std::slice::from_ref(server));
        let unreachable = redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), port);
        if unreachable_first {
            addresses.insert(0, unreachable);
        } else {
            addresses.push(unreachable);
        }
        let configuration = TestConfiguration {
            connection_retry_strategy: Some(
                glide_core::connection_request::ConnectionRetryStrategy {
                    number_of_retries: 0,
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        create_connection_request(&addresses, &configuration)
    }
    // A node that is down at startup must not get the scans of a read-only client.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_cursor_commands_use_a_connected_node() {
        let server = create_replica_only_mock();
        let mut connection_request = unreachable_node_request(&server, true);
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::PreferReplica.into();
        let received = send_cursor_calls(
            std::slice::from_ref(&server),
            connection_request,
            &cursor_command("HSCAN"),
        );
        assert_eq!(received, [CURSOR_CALLS]);
    }
    // Static mode treats the first address as the primary, even when a later one
    // finishes connecting first (#8330).
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_static_discovery_sends_writes_to_the_first_address() {
        let server = create_replica_only_mock();
        let mut connection_request = unreachable_node_request(&server, false);
        connection_request.node_discovery_mode =
            glide_core::connection_request::NodeDiscoveryMode::Static.into();
        let mut set = redis::cmd("SET");
        set.arg("key").arg("value");
        let received = send_cursor_calls(std::slice::from_ref(&server), connection_request, &set);
        assert_eq!(received, [CURSOR_CALLS]);
    }
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_pipeline_with_write_uses_primary() {
        let mut pipeline = redis::Pipeline::new();
        pipeline.get("key").set("key", "value");
        assert_pipeline_routes_to_primary(pipeline);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_pipeline_with_config_set_uses_primary() {
        let mut pipeline = redis::Pipeline::new();
        pipeline.cmd("CONFIG").arg("SET").arg("maxmemory").arg("0");
        assert_pipeline_routes_to_primary(pipeline);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_pipeline_with_cursor_aggregate_uses_primary() {
        let mut pipeline = redis::Pipeline::new();
        pipeline
            .cmd("FT.AGGREGATE")
            .arg("index")
            .arg("*")
            .arg("WITHCURSOR");
        assert_pipeline_routes_to_primary(pipeline);
    }

    /// A mock that answers the named commands with the given RESP replies; the
    /// last reply of each script repeats. Commands without a script must match a
    /// response queued with `add_response`, or the request fails.
    fn create_scripted_mock(
        responses: HashMap<String, Value>,
        scripts: &[(&str, &[&str])],
    ) -> ServerMock {
        ServerMock::new_with_command_scripts(
            responses,
            scripts
                .iter()
                .map(|(name, replies)| {
                    let replies = replies.iter().map(|reply| reply.to_string()).collect();
                    (name.to_string(), replies)
                })
                .collect(),
        )
    }

    fn create_replica_read_client_request(
        servers: &[ServerMock],
        read_from: ReadFrom,
        request_timeout: Option<u32>,
    ) -> glide_core::connection_request::ConnectionRequest {
        let addresses = get_mock_addresses(servers);
        let mut connection_request = create_connection_request(
            addresses.as_slice(),
            &TestConfiguration {
                request_timeout,
                ..Default::default()
            },
        );
        connection_request.read_from = read_from.into();
        connection_request
    }

    async fn send_batch(client: &mut GlideClient, commands: &[redis::Cmd]) -> Value {
        let mut pipeline = redis::Pipeline::new();
        for command in commands {
            pipeline.add_command(command.clone());
        }
        client
            .send_pipeline(
                &pipeline,
                None,
                false,
                None,
                redis::PipelineRetryStrategy::default(),
            )
            .await
            .unwrap()
    }

    fn select_cmd(database_id: u32) -> redis::Cmd {
        let mut select = redis::cmd("SELECT");
        select.arg(database_id);
        select
    }

    fn get_cmd() -> redis::Cmd {
        let mut get = redis::cmd("GET");
        get.arg("key");
        get
    }

    const WAIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

    async fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
        let deadline = std::time::Instant::now() + WAIT_DEADLINE;
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Sends `GET`s until `server` has received `received` commands. Replica sync
    /// runs in the background, so reads reach a replica only once it has selected
    /// the database.
    async fn get_until_received(client: &mut GlideClient, server: &ServerMock, received: u16) {
        let deadline = std::time::Instant::now() + WAIT_DEADLINE;
        while server.get_number_of_received_commands() < received {
            assert!(
                std::time::Instant::now() < deadline,
                "server never received {received} commands"
            );
            assert_eq!(
                client.send_command(&mut get_cmd(), None).await.unwrap(),
                Value::Nil
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_batch_select_selects_database_on_replicas() {
        let servers = vec![
            create_scripted_mock(create_primary_responses(), &[("GET", &["$-1\r\n"])]),
            create_scripted_mock(create_replica_response(), &[("GET", &["$-1\r\n"])]),
        ];
        // Exact matches, so both nodes must receive `SELECT 1`.
        for server in &servers {
            server.add_response(&select_cmd(1), "+OK\r\n".to_string());
        }
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            assert_eq!(
                send_batch(&mut client, &[select_cmd(1)]).await,
                Value::Array(vec![Value::Okay])
            );
            // SELECT 1, then a GET.
            get_until_received(&mut client, &servers[1], 2).await;
        });

        assert_eq!(servers[1].get_number_of_received_commands(), 2);
    }

    /// A batch `RESET` returns the primary to db 0, so replicas must select db 0
    /// again before they serve reads, also when the batch selected another db
    /// before the `RESET`.
    #[rstest]
    #[case::reset_only(false)]
    #[case::select_then_reset(true)]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_batch_reset_selects_database_zero_on_replicas(#[case] select_first: bool) {
        let servers = vec![
            create_scripted_mock(create_primary_responses(), &[("GET", &["$-1\r\n"])]),
            create_scripted_mock(create_replica_response(), &[("GET", &["$-1\r\n"])]),
        ];
        servers[0].add_response(&select_cmd(1), "+OK\r\n".to_string());
        let mut reset_batch = vec![redis::cmd("RESET")];
        let mut reset_replies = vec![Value::SimpleString("RESET".to_string())];
        if select_first {
            servers[0].add_response(&select_cmd(2), "+OK\r\n".to_string());
            reset_batch.insert(0, select_cmd(2));
            reset_replies.insert(0, Value::Okay);
        }
        servers[0].add_response(&redis::cmd("RESET"), "+RESET\r\n".to_string());
        // Exact matches, so the replica must receive `SELECT 1`, then `SELECT 0`.
        servers[1].add_response(&select_cmd(1), "+OK\r\n".to_string());
        servers[1].add_response(&select_cmd(0), "+OK\r\n".to_string());
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            assert_eq!(
                send_batch(&mut client, &[select_cmd(1)]).await,
                Value::Array(vec![Value::Okay])
            );
            // SELECT 1, then a GET.
            get_until_received(&mut client, &servers[1], 2).await;

            assert_eq!(
                send_batch(&mut client, &reset_batch).await,
                Value::Array(reset_replies)
            );
            // No reads until the replica has selected db 0: without the sync, the
            // replica would stay on db 1 and receive nothing more.
            wait_until(
                || servers[1].get_number_of_received_commands() == 3,
                "the replica SELECT 0",
            )
            .await;
            get_until_received(&mut client, &servers[1], 4).await;
        });

        // SELECT 1, GET, SELECT 0, GET.
        assert_eq!(servers[1].get_number_of_received_commands(), 4);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_batch_select_with_primary_read_from_does_not_select_on_replicas() {
        let servers = vec![
            create_scripted_mock(create_primary_responses(), &[("SELECT", &["+OK\r\n"])]),
            create_scripted_mock(create_replica_response(), &[("SELECT", &["+OK\r\n"])]),
        ];
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::Primary, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            assert_eq!(
                send_batch(&mut client, &[select_cmd(1)]).await,
                Value::Array(vec![Value::Okay])
            );
            // Give a replica sync, if one were started, time to send its SELECT.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });

        assert_eq!(servers[0].get_number_of_received_commands(), 1);
        assert_eq!(servers[1].get_number_of_received_commands(), 0);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_batch_select_with_unresponsive_replica_does_not_delay_requests() {
        let request_timeout = std::time::Duration::from_millis(1_000);
        let servers = vec![
            create_scripted_mock(
                create_primary_responses(),
                &[("SELECT", &["+OK\r\n"]), ("GET", &["$-1\r\n"])],
            ),
            // The replica never answers SELECT.
            create_scripted_mock(create_replica_response(), &[("SELECT", &[""])]),
        ];
        let connection_request = create_replica_read_client_request(
            &servers,
            ReadFrom::PreferReplica,
            Some(request_timeout.as_millis() as u32),
        );

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            let started = std::time::Instant::now();
            assert_eq!(
                send_batch(&mut client, &[select_cmd(1)]).await,
                Value::Array(vec![Value::Okay])
            );
            assert!(started.elapsed() < request_timeout / 2);

            wait_until(
                || servers[1].get_number_of_received_commands() == 1,
                "the replica SELECT",
            )
            .await;
            // The replica SELECT is pending: reads skip the replica, without waiting.
            let started = std::time::Instant::now();
            assert_eq!(
                client.send_command(&mut get_cmd(), None).await.unwrap(),
                Value::Nil
            );
            assert!(started.elapsed() < request_timeout / 2);
        });

        // SELECT, then the GET.
        assert_eq!(servers[0].get_number_of_received_commands(), 2);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_batch_select_retries_replica_until_it_selects() {
        let servers = vec![
            create_scripted_mock(
                create_primary_responses(),
                &[("SELECT", &["+OK\r\n"]), ("GET", &["$-1\r\n"])],
            ),
            create_scripted_mock(
                create_replica_response(),
                &[
                    ("SELECT", &["-ERR busy\r\n", "+OK\r\n"]),
                    ("GET", &["$-1\r\n"]),
                ],
            ),
        ];
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            send_batch(&mut client, &[select_cmd(1)]).await;
            // A failed SELECT, the retried SELECT, then a GET.
            get_until_received(&mut client, &servers[1], 3).await;
        });

        assert_eq!(servers[1].get_number_of_received_commands(), 3);
    }

    #[rstest]
    #[case(ReadFrom::PreferReplica, 0, 4)]
    #[case(ReadFrom::AllNodes, 2, 2)]
    #[case(ReadFrom::AZAffinity, 0, 4)]
    #[case(ReadFrom::AZAffinityReplicasAndPrimary, 0, 4)]
    #[case(ReadFrom::AZAffinityAllNodes, 0, 4)]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_batch_select_skips_only_replicas_that_failed_to_select(
        #[case] read_from: ReadFrom,
        #[case] expected_primary_reads: u16,
        #[case] expected_replica_reads: u16,
    ) {
        // Both replicas are in the client's AZ. The failing replica has no GET
        // reply, so a read sent to it fails the request.
        let servers = vec![
            create_scripted_mock(
                create_response_with_az(create_primary_responses(), "az-2"),
                &[("SELECT", &["+OK\r\n"]), ("GET", &["$-1\r\n"])],
            ),
            create_scripted_mock(
                create_response_with_az(create_replica_response(), "az-1"),
                &[("SELECT", &["-ERR busy\r\n"])],
            ),
            create_scripted_mock(
                create_response_with_az(create_replica_response(), "az-1"),
                &[("SELECT", &["+OK\r\n"]), ("GET", &["$-1\r\n"])],
            ),
        ];
        let mut connection_request = create_replica_read_client_request(&servers, read_from, None);
        connection_request.client_az = "az-1".to_string().into();

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            send_batch(&mut client, &[select_cmd(1)]).await;
            // SELECT, then a GET.
            get_until_received(&mut client, &servers[2], 2).await;

            let primary_before = servers[0].get_number_of_received_commands();
            let replica_before = servers[2].get_number_of_received_commands();
            for _ in 0..4 {
                assert_eq!(
                    send_batch(&mut client, &[get_cmd()]).await,
                    Value::Array(vec![Value::Nil])
                );
            }
            assert_eq!(
                servers[0].get_number_of_received_commands() - primary_before,
                expected_primary_reads
            );
            assert_eq!(
                servers[2].get_number_of_received_commands() - replica_before,
                expected_replica_reads
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_single_select_supersedes_replica_sync_of_earlier_batch_select() {
        let servers = vec![
            create_primary_mock_with_replicas(0).pop().unwrap(),
            create_scripted_mock(create_replica_response(), &[("GET", &["$-1\r\n"])]),
        ];
        servers[0].add_response(&select_cmd(1), "+OK\r\n".to_string());
        servers[0].add_response(&select_cmd(2), "+OK\r\n".to_string());
        // Exact matches: a second `SELECT 1` from a stale retry would fail the
        // replica connection.
        servers[1].add_response(&select_cmd(1), "-ERR busy\r\n".to_string());
        servers[1].add_response(&select_cmd(2), "+OK\r\n".to_string());
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            send_batch(&mut client, &[select_cmd(1)]).await;
            wait_until(
                || servers[1].get_number_of_received_commands() == 1,
                "the failed replica SELECT",
            )
            .await;

            // A single SELECT reaches every node, so the replica is current again.
            assert_eq!(
                client.send_command(&mut select_cmd(2), None).await.unwrap(),
                Value::Okay
            );
            assert_eq!(
                client.send_command(&mut get_cmd(), None).await.unwrap(),
                Value::Nil
            );
            // Past the first retry delay: the retry must not send SELECT 1 again.
            tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
            assert_eq!(
                client.send_command(&mut get_cmd(), None).await.unwrap(),
                Value::Nil
            );
        });

        assert_eq!(servers[0].get_number_of_received_commands(), 2);
        // SELECT 1, SELECT 2, then two GETs.
        assert_eq!(servers[1].get_number_of_received_commands(), 4);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_replica_sync_stops_after_client_is_dropped() {
        let servers = vec![
            create_scripted_mock(create_primary_responses(), &[("SELECT", &["+OK\r\n"])]),
            create_scripted_mock(create_replica_response(), &[("SELECT", &["-ERR busy\r\n"])]),
        ];
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            send_batch(&mut client, &[select_cmd(1)]).await;
            wait_until(
                || servers[1].get_number_of_received_commands() == 1,
                "the failed replica SELECT",
            )
            .await;
            drop(client);
            // Past the first two retry delays (1s, then 2s).
            tokio::time::sleep(std::time::Duration::from_millis(3_500)).await;
        });

        assert_eq!(servers[1].get_number_of_received_commands(), 1);
    }

    #[rstest]
    #[case::applied("*1\r\n+OK\r\n", 2)]
    #[case::aborted("*-1\r\n", 0)]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_transaction_select_selects_database_on_replicas(
        #[case] exec_reply: &str,
        #[case] expected_replica_commands: u16,
    ) {
        let servers = vec![
            create_scripted_mock(
                create_primary_responses(),
                &[
                    ("MULTI", &["+OK\r\n"]),
                    ("SELECT", &["+QUEUED\r\n"]),
                    ("EXEC", &[exec_reply]),
                    ("GET", &["$-1\r\n"]),
                ],
            ),
            create_scripted_mock(create_replica_response(), &[("GET", &["$-1\r\n"])]),
        ];
        servers[1].add_response(&select_cmd(1), "+OK\r\n".to_string());
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            let mut transaction = redis::Pipeline::new();
            transaction.atomic().add_command(select_cmd(1));
            client
                .send_transaction(&transaction, None, None, false)
                .await
                .unwrap();
            if expected_replica_commands > 0 {
                // SELECT 1, then a GET.
                get_until_received(&mut client, &servers[1], expected_replica_commands).await;
            } else {
                // Give a replica sync, if one were started, time to send its SELECT.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        });

        assert_eq!(
            servers[1].get_number_of_received_commands(),
            expected_replica_commands
        );
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_readonly_pipeline_while_multi_open_uses_primary(
        #[values(false, true)] multi_in_batch: bool,
    ) {
        let servers = vec![
            create_scripted_mock(
                create_primary_responses(),
                &[
                    ("MULTI", &["+OK\r\n"]),
                    ("GET", &["+QUEUED\r\n"]),
                    ("EXEC", &["*1\r\n$-1\r\n"]),
                ],
            ),
            create_scripted_mock(create_replica_response(), &[("GET", &["$-1\r\n"])]),
        ];
        let connection_request =
            create_replica_read_client_request(&servers, ReadFrom::PreferReplica, None);

        block_on_all(async {
            let mut client = GlideClient::new(connection_request.into(), None)
                .await
                .unwrap();
            if multi_in_batch {
                send_batch(&mut client, &[redis::cmd("MULTI")]).await;
            } else {
                client
                    .send_command(&mut redis::cmd("MULTI"), None)
                    .await
                    .unwrap();
            }
            assert_eq!(
                send_batch(&mut client, &[get_cmd()]).await,
                Value::Array(vec![Value::SimpleString("QUEUED".to_string())])
            );
            assert_eq!(
                send_batch(&mut client, &[redis::cmd("EXEC")]).await,
                Value::Array(vec![Value::Array(vec![Value::Nil])])
            );
        });

        // MULTI, GET, EXEC.
        assert_eq!(servers[0].get_number_of_received_commands(), 3);
        assert_eq!(servers[1].get_number_of_received_commands(), 0);
    }

    #[rstest]
    #[case("SCAN")]
    #[case("HSCAN")]
    #[case("SSCAN")]
    #[case("ZSCAN")]
    #[case("SELECT")]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_pipeline_with_node_local_state_uses_primary(#[case] command_name: &str) {
        let mut pipeline = redis::Pipeline::new();
        pipeline.cmd(command_name);
        assert_pipeline_routes_to_primary(pipeline);
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_always_read_from_primary() {
        test_read_from_replica(ReadFromReplicaTestConfig::default());
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_round_robin() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::PreferReplica,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 1, 1],
            ..Default::default()
        });
    }

    // At least one replica matches client AZ.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinity,
            expected_primary_reads: 0,
            expected_replica_reads: vec![0, 0, 3],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1b".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1b".to_string(),
                "us-east-1b".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinity: no replica matches client AZ, falls back to round-robin across replicas
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_primary_az_match() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinity,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 1, 1],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_no_az_match() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinity,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 1, 1],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1c".to_string()),
            replica_azs: vec![
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinity: client reads from local replicas first. Fallback to other replicas or primary.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_all_az_match() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinity,
            number_of_requests_sent: 4,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 1, 2],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityReplicasAndPrimary: same-AZ replica preferred over primary
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_replicas_and_primary_az_match_replica() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityReplicasAndPrimary,
            number_of_requests_sent: 4,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 1, 2],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1b".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityReplicasAndPrimary: same-AZ replica preferred over primary
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_replicas_and_primary_az_match_primary() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityReplicasAndPrimary,
            expected_primary_reads: 3,
            expected_replica_reads: vec![0, 0, 0],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityReplicasAndPrimary: When there are no local nodes, distribute read evenly starting with replicas.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_replicas_and_primary_no_az_match() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityReplicasAndPrimary,
            number_of_requests_sent: 4,
            expected_primary_reads: 1,
            expected_replica_reads: vec![1, 1, 1],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1c".to_string()),
            replica_azs: vec![
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityReplicasAndPrimary: When all nodes local, distribute read to all replicas first then primary.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_replicas_and_primary_all_az_match_prioritize_replicas() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityReplicasAndPrimary,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 1, 1],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityAllNodes: same-AZ primary and replica share reads equally.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_all_nodes_az_match_mixed() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityAllNodes,
            number_of_requests_sent: 4,
            expected_primary_reads: 2,
            expected_replica_reads: vec![0, 0, 2],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1b".to_string(),
                "us-east-1b".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityAllNodes: only the primary matches the client AZ, so it gets all reads.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_all_nodes_az_match_primary() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityAllNodes,
            expected_primary_reads: 3,
            expected_replica_reads: vec![0, 0, 0],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityAllNodes: when there are no local nodes, distribute reads evenly across all nodes.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_all_nodes_no_az_match() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityAllNodes,
            number_of_requests_sent: 4,
            expected_primary_reads: 1,
            expected_replica_reads: vec![1, 1, 1],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1c".to_string()),
            replica_azs: vec![
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityAllNodes: the primary is an equal member of the in-AZ rotation; out-of-AZ replicas get no reads.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_all_nodes_most_az_match() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityAllNodes,
            number_of_requests_sent: 6,
            expected_primary_reads: 2,
            expected_replica_reads: vec![0, 2, 2],
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // AZAffinityAllNodes: a disconnected in-AZ node is skipped; the remaining in-AZ nodes serve all reads.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_az_affinity_all_nodes_skips_disconnected_nodes() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::AZAffinityAllNodes,
            number_of_requests_sent: 6,
            expected_primary_reads: 3,
            expected_replica_reads: vec![0, 3],
            number_of_replicas_dropped_after_connection: 1,
            client_az: Some("us-east-1a".to_string()),
            primary_az: Some("us-east-1a".to_string()),
            replica_azs: vec![
                "us-east-1a".to_string(),
                "us-east-1a".to_string(),
                "us-east-1c".to_string(),
            ],
            ..Default::default()
        });
    }

    // Both entry points trim the client AZ: `Client::new` for bindings and the Rust client,
    // `StandaloneClient::create_client` for direct callers. Only the 1a replica is in the
    // client's zone, so every strategy sends it all reads.
    #[rstest]
    #[case(glide_core::client::ReadFrom::AZAffinity as fn(String) -> glide_core::client::ReadFrom)]
    #[case(glide_core::client::ReadFrom::AZAffinityReplicasAndPrimary)]
    #[case(glide_core::client::ReadFrom::AZAffinityAllNodes)]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_padded_client_az_routes_to_matching_replica(
        #[case] read_from: fn(String) -> glide_core::client::ReadFrom,
        #[values(true, false)] via_client_new: bool,
    ) {
        let servers = create_primary_mock_with_replicas_az(
            3,
            Some("us-east-1b"),
            &["us-east-1a", "us-east-1b", "us-east-1b"],
        );
        let mut cmd = redis::cmd("GET");
        cmd.arg("foo");
        for server in servers.iter() {
            for _ in 0..3 {
                server.add_response(&cmd, "$-1\r\n".to_string());
            }
        }
        let mut request: glide_core::client::ConnectionRequest =
            create_connection_request(&get_mock_addresses(&servers), &Default::default()).into();
        request.read_from = Some(read_from(" us-east-1a ".to_string()));

        block_on_all(async {
            if via_client_new {
                let mut client = GlideClient::new(request, None).await.unwrap();
                for _ in 0..3 {
                    client.send_command(&mut cmd, None).await.unwrap();
                }
            } else {
                let mut client = StandaloneClient::create_client(request, None, None, None)
                    .await
                    .unwrap();
                for _ in 0..3 {
                    client.send_command(&cmd).await.unwrap();
                }
            }
        });

        let reads: Vec<_> = servers
            .iter()
            .map(|server| server.get_number_of_received_commands())
            .collect();
        assert_eq!(reads, vec![0, 3, 0, 0], "reads per [primary, replicas...]");
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_round_robin_skip_disconnected_replicas() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::PreferReplica,
            expected_primary_reads: 0,
            expected_replica_reads: vec![1, 2],
            number_of_missing_replicas: 1,
            ..Default::default()
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_round_robin_read_from_primary_if_no_replica_is_connected() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::PreferReplica,
            expected_primary_reads: 3,
            expected_replica_reads: vec![],
            number_of_missing_replicas: 3,
            ..Default::default()
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_round_robin_do_not_read_from_disconnected_replica() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::PreferReplica,
            expected_primary_reads: 0,
            // Since we drop 1 replica after connection establishment
            // we expect all reads to be handled by the remaining replicas
            expected_replica_reads: vec![3, 3],
            number_of_replicas_dropped_after_connection: 1,
            number_of_requests_sent: 6,
            ..Default::default()
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_from_replica_round_robin_with_single_replica() {
        test_read_from_replica(ReadFromReplicaTestConfig {
            read_from: ReadFrom::PreferReplica,
            expected_primary_reads: 0,
            expected_replica_reads: vec![3],
            number_of_initial_replicas: 1,
            number_of_requests_sent: 3,
            ..Default::default()
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_primary_conflict_raises_error() {
        let mocks = create_primary_conflict_mock_two_primaries_one_replica();
        let addresses = get_mock_addresses(&mocks);
        let connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        block_on_all(async {
            let client_res =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .map_err(ConnectionError::Standalone);
            assert!(client_res.is_err());
            let error = client_res.unwrap_err();
            assert!(matches!(error, ConnectionError::Standalone(_),));
            let primary_1_addr = addresses.first().unwrap().to_string();
            let primary_2_addr = addresses.get(1).unwrap().to_string();
            let replica_addr = addresses.get(2).unwrap().to_string();
            let err_msg = error.to_string().to_ascii_lowercase();
            assert!(
                err_msg.contains("conflict")
                    && err_msg.contains(&primary_1_addr)
                    && err_msg.contains(&primary_2_addr)
                    && !err_msg.contains(&replica_addr)
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    #[case::replica(
        Value::BulkString(
            b"# Replication\r\nrole:slave\r\nmaster_host:10.0.0.1\r\nmaster_port:6379\r\n\
              master_link_status:down\r\nmaster_last_io_seconds_ago:-1\r\n\
              master_sync_in_progress:0\r\nmaster_replid:abc\r\n"
                .to_vec()
                .into(),
        ),
        "role:slave, master_host:10.0.0.1, master_port:6379, master_link_status:down, \
         master_sync_in_progress:0"
    )]
    #[case::not_text(Value::Array(vec![]), "<reply is not text>")]
    #[case::no_fields(
        Value::BulkString(Vec::new().into()),
        "<reply has no replication fields>"
    )]
    fn test_no_primary_error_includes_replication_info(
        #[case] replication_reply: Value,
        #[case] expected: &str,
    ) {
        let mut listeners: Vec<std::net::TcpListener> =
            (0..2).map(|_| get_listener_on_available_port()).collect();
        let mut responses = create_replica_response();
        responses.insert(
            "*2\r\n$4\r\nINFO\r\n$11\r\nREPLICATION\r\n".to_string(),
            replication_reply,
        );
        let mocks: Vec<ServerMock> = (0..2)
            .map(|_| ServerMock::new_with_listener(responses.clone(), listeners.pop().unwrap()))
            .collect();
        let addresses = get_mock_addresses(&mocks);
        let connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        block_on_all(async {
            let error =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .map_err(ConnectionError::Standalone)
                    .expect_err("client creation should fail without a primary");
            let err_msg = error.to_string();
            assert!(err_msg.contains("No primary node found"), "{err_msg}");
            for address in &addresses {
                assert!(
                    err_msg.contains(&format!("{address}: {expected}")),
                    "{err_msg}"
                );
            }
            assert!(!err_msg.contains("master_replid"), "{err_msg}");
        });
    }

    #[rstest]
    #[serial_test::parallel]
    #[case("ACL", &["SETUSER", "foo"])]
    #[case("SELECT", &["1"])]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_send_request_to_all_nodes(#[case] command: &str, #[case] arguments: &[&str]) {
        let mocks = create_primary_mock_with_replicas(2);
        let mut cmd = redis::cmd(command);
        cmd.arg(arguments);

        for mock in &mocks {
            mock.add_response(&cmd, "+OK\r\n".to_string());
        }

        let addresses = get_mock_addresses(&mocks);
        let connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();

            let result = client.send_command(&cmd).await;
            assert_eq!(result, Ok(Value::Okay));
        });

        for mock in mocks {
            assert_eq!(mock.get_number_of_received_commands(), 1);
        }
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    /// Test that verifies the client maintains the correct database ID after an automatic reconnection.
    /// This test:
    /// 1. Creates a client connected to database 4
    /// 2. Verifies the initial connection is to the correct database
    /// 3. Simulates a connection drop by killing the connection
    /// 4. Sends another command which either:
    ///    - Fails due to the dropped connection, then retries and verifies reconnection to db=4
    ///    - Succeeds with a new client ID (indicating reconnection) and verifies still on db=4
    /// This ensures that database selection persists across reconnections.
    fn test_set_database_id_after_reconnection() {
        let mut client_info_cmd = redis::Cmd::new();
        client_info_cmd.arg("CLIENT").arg("INFO");
        block_on_all(async move {
            let test_basics = setup_test_basics_internal(&TestConfiguration {
                database_id: 4,
                shared_server: true,
                ..Default::default()
            })
            .await;
            let mut client = test_basics.client;

            let client_info: String = String::from_owned_redis_value(
                client.send_command(&client_info_cmd).await.unwrap(),
            )
            .unwrap();
            assert!(client_info.contains("db=4"));

            // Extract initial client ID
            let initial_client_id =
                extract_client_id(&client_info).expect("Failed to extract initial client ID");

            kill_connection(&mut client).await;

            let res = client.send_command(&client_info_cmd).await;
            match res {
                Err(err) => {
                    // Connection was dropped as expected
                    assert!(
                        err.is_connection_dropped()
                            || err.is_timeout()
                            || err.kind() == redis::ErrorKind::AllConnectionsUnavailable,
                        "Expected connection dropped, timeout, or unavailable error, got: {err:?}",
                    );
                    let client_info = retry(|| async {
                        let mut client = client.clone();
                        String::from_owned_redis_value(
                            client.send_command(&client_info_cmd).await.unwrap(),
                        )
                        .ok()
                    })
                    .await;
                    assert!(client_info.contains("db=4"));
                }
                Ok(response) => {
                    // Command succeeded, extract new client ID and compare
                    let new_client_info: String = String::from_owned_redis_value(response).unwrap();
                    let new_client_id = extract_client_id(&new_client_info)
                        .expect("Failed to extract new client ID");
                    assert_ne!(
                        initial_client_id, new_client_id,
                        "Client ID should change after reconnection if command succeeds"
                    );
                    // Check that the database ID is still 4
                    assert!(new_client_info.contains("db=4"));
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_STANDALONE_TEST_TIMEOUT)]
    fn test_lazy_connection_establishes_on_first_command(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async move {
            const USE_TLS: bool = false;

            // 1. Base configuration for creating a DEDICATED standalone server
            let base_config_for_dedicated_server = utilities::TestConfiguration {
                use_tls: USE_TLS,
                protocol,
                shared_server: false, // request a dedicated server
                cluster_mode: ClusterMode::Disabled,
                lazy_connect: false, // Monitoring client connects eagerly
                ..Default::default()
            };

            // 2. Setup the dedicated standalone server and the monitoring client.
            let mut monitoring_test_basics =
                utilities::setup_test_basics_internal(&base_config_for_dedicated_server).await;
            // monitoring_client is already a StandaloneClient
            let monitoring_client = &mut monitoring_test_basics.client;

            // Extract the address of the DEDICATED standalone server
            let dedicated_server_address = match &monitoring_test_basics.server {
                // Corrected field access
                Some(server) => {
                    // Directly use `server`
                    server.get_client_addr().clone()
                }
                None => panic!(
                    "Expected a dedicated standalone server to be created by setup_test_basics_internal"
                ),
            };

            // 3. Get initial client count on the DEDICATED server.
            let clients_before_lazy_init = get_connected_clients(monitoring_client).await;
            glide_logger::log_info(
                "TestStandaloneLazy",
                format!(
                    "Clients before lazy client init (protocol={protocol:?} on dedicated server): {clients_before_lazy_init}"
                ),
            );

            // 4. Configuration for the lazy client, targeting the SAME dedicated server.
            let mut lazy_client_config = base_config_for_dedicated_server.clone();
            lazy_client_config.lazy_connect = true;

            let mut lazy_client_connection_request_pb = utilities::create_connection_request(
                std::slice::from_ref(&dedicated_server_address),
                &lazy_client_config,
            );
            lazy_client_connection_request_pb.cluster_mode_enabled = false;

            // 5. Create the "lazy" client.
            // For standalone lazy client, we'd expect to create a glide_core::client::Client
            // that internally holds a LazyClient configured for standalone.
            let core_connection_request: glide_core::connection_request::ConnectionRequest =
                lazy_client_connection_request_pb;

            // We need to use the generic Client::new for lazy loading behavior
            let mut lazy_glide_client_enum = GlideClient::new(core_connection_request.into(), None)
                .await
                .expect("Failed to create lazy GlideClient for dedicated server");

            // 6. Assert that no new connection was made yet by the lazy client
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let clients_after_lazy_init = get_connected_clients(monitoring_client).await; // Pass &mut StandaloneClient
            glide_logger::log_info(
                "TestStandaloneLazy",
                format!(
                    "Clients after lazy client init (protocol={protocol:?} on dedicated server): {clients_after_lazy_init}"
                ),
            );
            assert_eq!(
                clients_after_lazy_init, clients_before_lazy_init,
                "Lazy client (on dedicated server) should not connect before the first command. Before: {clients_before_lazy_init}, After: {clients_after_lazy_init}. protocol={protocol:?}"
            );

            assert!(lazy_glide_client_enum.is_lazy());

            // 7. Send the first command using the lazy client (which is a GlideClient)
            glide_logger::log_info(
                "TestStandaloneLazy",
                format!(
                    "Sending first command to lazy client (PING) (protocol={protocol:?} on dedicated server)"
                ),
            );
            assert_connected(&mut lazy_glide_client_enum).await;
            assert!(!lazy_glide_client_enum.is_lazy());

            // 8. Assert that a new connection was made by the lazy client on the dedicated server
            let clients_after_first_command = get_connected_clients(monitoring_client).await; // Pass &mut StandaloneClient
            glide_logger::log_info(
                "TestStandaloneLazy",
                format!(
                    "Clients after first command (protocol={protocol:?} on dedicated server): {clients_after_first_command}"
                ),
            );
            assert_eq!(
                clients_after_first_command,
                clients_before_lazy_init + 1,
                "Lazy client (on dedicated server) should connect after the first command. Before: {clients_before_lazy_init}, After: {clients_after_first_command}. protocol={protocol:?}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_tls_connection_with_custom_root_cert() {
        block_on_all(async move {
            // Create a dedicated TLS server with custom certificates
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();
            let server = RedisServer::new_with_tls(true, Some(tls_paths));

            let server_addr = server.get_client_addr();
            // The address skips certificate verification (`insecure: true`), so the
            // readiness check doesn't need the custom root certificate.
            wait_for_server_to_become_ready(&server_addr).await;

            // Create connection request with custom root certificate
            let mut connection_request = create_connection_request(
                &[server_addr],
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs = vec![ca_cert_bytes.into()];

            // Test that connection works with custom root cert
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("Failed to create client with custom root cert");

            assert_connected(&mut client).await;
        });
    }

    /// A server certificate the client doesn't trust fails client creation at once with
    /// the certificate error, instead of retrying until `connection_timeout` runs out.
    /// Covers custom root certificates from another CA and the platform's root
    /// certificates, which don't include the test CA.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_untrusted_server_certificate_fails_client_creation_at_once(
        #[values(true, false)] custom_root_certs: bool,
    ) {
        block_on_all(async move {
            let server_tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let server =
                RedisServer::new_with_tls(true, Some(build_tls_file_paths(&server_tempdir)));
            let server_addr = server.get_client_addr();
            // Listening, so the time bound below measures only the failed creation and not
            // retries of a refused connection. The address skips certificate verification
            // (`insecure: true`), so the readiness check doesn't need the test CA.
            wait_for_server_to_become_ready(&server_addr).await;

            let mut request = create_connection_request(
                &[server_addr],
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            );
            request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            // Kept until the end of the test, so the certificate files stay on disk.
            let client_tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            if custom_root_certs {
                let other_ca = build_tls_file_paths(&client_tempdir).read_ca_cert_as_bytes();
                request.root_certs = vec![other_ca.into()];
            }
            request.connection_timeout = 5_000;

            let start = std::time::Instant::now();
            let err = match GlideClient::new(request.into(), None).await {
                Ok(_) => panic!("client creation should fail"),
                Err(err) => err,
            };
            let elapsed = start.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "creation should fail at once, took {elapsed:?}: {err}"
            );
            assert!(
                err.to_string().contains("certificate"),
                "the error should name the certificate failure, got: {err}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_tls_connection_fails_with_invalid_cert_bytes() {
        block_on_all(async move {
            let server_addr = redis::ConnectionAddr::TcpTls {
                host: IP_ADDRESS_V4.to_string(),
                port: get_available_port(),
                insecure: false,
                tls_params: None,
            };

            let mut connection_request = create_connection_request(
                &[server_addr],
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            // Provide invalid certificate bytes that will fail PEM parsing
            // Using a PEM-like structure but with invalid base64 content
            connection_request.root_certs = vec![
                b"-----BEGIN CERTIFICATE-----\n!!!invalid base64!!!\n-----END CERTIFICATE-----"
                    .to_vec()
                    .into(),
            ];

            // Client creation should fail during certificate parsing
            let client_result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                client_result.is_err(),
                "Expected client creation to fail with invalid certificate bytes"
            );
        });
    }

    // TODO #7707: Add tests that root certificates with `TlsMode::InsecureTls` are rejected,
    // in standalone and cluster mode.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_tls_connection_fails_with_custom_certs_and_no_tls() {
        block_on_all(async move {
            let server_addr =
                redis::ConnectionAddr::Tcp(IP_ADDRESS_V4.to_string(), get_available_port());

            let mut connection_request = create_connection_request(
                &[server_addr],
                &TestConfiguration {
                    use_tls: false,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::NoTls.into();
            // Provide custom root certs but with NoTls mode
            connection_request.root_certs = vec![b"some certificate".to_vec().into()];

            // Client creation should fail due to invalid configuration
            let client_result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                client_result.is_err(),
                "Expected client creation to fail when custom certs provided with NoTls mode"
            );
            let err = client_result.unwrap_err();
            let err_msg = format!("{:?}", err).to_lowercase();
            assert!(
                err_msg.contains("tls") && err_msg.contains("disabled"),
                "Error message should mention TLS being disabled, got: {}",
                err_msg
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_tls_connection_with_multiple_root_certs_first_invalid(
        #[values(true, false)] first_ends_with_newline: bool,
    ) {
        block_on_all(async move {
            // Create server with valid certificates
            let server_tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let server_tls_paths = build_tls_file_paths(&server_tempdir);
            let valid_ca_cert_bytes = server_tls_paths.read_ca_cert_as_bytes();

            // Create invalid CA certificate
            let invalid_tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let invalid_tls_paths = build_tls_file_paths(&invalid_tempdir);
            let mut invalid_ca_cert_bytes = invalid_tls_paths.read_ca_cert_as_bytes();
            if !first_ends_with_newline {
                assert_eq!(invalid_ca_cert_bytes.pop(), Some(b'\n'));
            }

            let server = RedisServer::new_with_tls(true, Some(server_tls_paths));

            let server_addr = server.get_client_addr();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;

            // Provide two root certs: first invalid, second valid
            let mut connection_request = create_connection_request(
                &[server_addr],
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs =
                vec![invalid_ca_cert_bytes.into(), valid_ca_cert_bytes.into()];

            // Connection should succeed using the second (valid) certificate
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("Failed to create client with multiple root certs");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_tls_connection_with_client_tls_auth() {
        block_on_all(async move {
            // Create a dedicated TLS server with custom certificates
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);

            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();
            let client_cert_bytes = tls_paths.read_redis_cert_as_bytes();
            let client_key_bytes = tls_paths.read_redis_key_as_bytes();

            let server = RedisServer::new_with_addr_tls_modules_and_spawner(
                redis::ConnectionAddr::TcpTls {
                    host: "127.0.0.1".to_string(),
                    port: get_available_port(),
                    insecure: false,
                    tls_params: None,
                },
                Some(tls_paths.clone()),
                &[],
                true,
                |cmd| cmd.spawn().expect("Failed to spawn server"),
            );

            let server_addr = server.get_client_addr();
            // Skip wait_for_server_to_become_ready: the server requires a client
            // certificate (`tls_auth_clients`), which the readiness check doesn't send.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await; // Give server time to start

            // Create connection request with custom root certificate
            let mut connection_request = create_connection_request(
                &[server_addr],
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs = vec![ca_cert_bytes.into()];
            connection_request.client_cert = client_cert_bytes.into();
            connection_request.client_key = client_key_bytes.into();

            // Test that connection works with custom root cert and client TLS auth
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("Failed to create client with custom root cert");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_tls_connection_with_ip_address_succeeds(
        #[values(IP_ADDRESS_V4, IP_ADDRESS_V6)] host: &str,
    ) {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();

            let ip_addr = redis::ConnectionAddr::TcpTls {
                host: host.to_string(),
                port: get_available_port(),
                insecure: false,
                tls_params: None,
            };

            let _server = RedisServer::new_with_addr_tls_modules_and_spawner(
                ip_addr.clone(),
                Some(tls_paths.clone()),
                &[],
                false,
                |cmd| cmd.spawn().expect("Failed to spawn server"),
            );

            // Wait to ensure server is ready before connecting.
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;

            let mut connection_request = create_connection_request(
                &[ip_addr],
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs = vec![ca_cert_bytes.into()];

            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("Failed to create client with IP address");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_connection_with_ip_address_succeeds(
        #[values(IP_ADDRESS_V4, IP_ADDRESS_V6)] host: &str,
    ) {
        block_on_all(async move {
            let ip_addr = redis::ConnectionAddr::Tcp(host.to_string(), get_available_port());

            let _server = RedisServer::new_with_addr_and_modules(ip_addr.clone(), &[]);

            // Wait to ensure server is ready before connecting.
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;

            let connection_request = create_connection_request(
                &[ip_addr],
                &TestConfiguration {
                    shared_server: false,
                    ..Default::default()
                },
            );

            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("Failed to create client with IP address");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[serial_test::parallel]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_unsupported_client_setinfo_does_not_prevent_connection() {
        let mut responses = create_primary_responses();
        responses.insert(
            "*1\r\n$4\r\nPING\r\n".to_string(),
            Value::SimpleString("PONG".to_string()),
        );
        let server = ServerMock::new_with_setinfo_response(responses, SetInfoResponse::Unsupported);
        let addresses = server.get_addresses();
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.lib_name = "GlideRust(framework:1.2)".into();

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("unsupported CLIENT SETINFO should not prevent client creation");

            assert_connected(&mut client).await;
        });

        assert_eq!(
            server.get_number_of_received_setinfo_commands(),
            2,
            "connection setup should send CLIENT SETINFO for LIB-NAME and LIB-VER"
        );
    }

    #[rstest]
    #[serial_test::parallel]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_setinfo_in_library_name_keeps_setup_responses_synchronized() {
        let mut responses = create_primary_responses();
        responses.insert(
            "*1\r\n$4\r\nPING\r\n".to_string(),
            Value::SimpleString("PONG".to_string()),
        );
        let server = ServerMock::new(responses);
        let addresses = server.get_addresses();
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.lib_name = "GlideSETINFOClient".into();

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .expect("SETINFO in the library name should not desynchronize setup responses");

            assert_connected(&mut client).await;
        });

        assert_eq!(
            server.get_number_of_received_setinfo_commands(),
            2,
            "only CLIENT SETINFO command frames should be counted"
        );
    }

    // ==================== Read-Only Mode Tests ====================

    /// Creates mock responses for a replica-only server (no primary detection needed)
    fn create_replica_only_responses() -> HashMap<String, Value> {
        let mut responses = std::collections::HashMap::new();
        responses.insert(
            "*1\r\n$4\r\nPING\r\n".to_string(),
            Value::BulkString(b"PONG".to_vec().into()),
        );
        // GET command response
        responses.insert(
            "*2\r\n$3\r\nGET\r\n$3\r\nfoo\r\n".to_string(),
            Value::BulkString(b"bar".to_vec().into()),
        );
        // SET command response (for testing write blocking)
        responses.insert(
            "*3\r\n$3\r\nSET\r\n$3\r\nfoo\r\n$3\r\nbar\r\n".to_string(),
            Value::Okay,
        );
        responses
    }

    fn create_replica_only_mock() -> ServerMock {
        let listener = get_listener_on_available_port();
        ServerMock::new_with_listener(create_replica_only_responses(), listener)
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_connects_without_primary() {
        // Create a mock server that doesn't respond to INFO REPLICATION as a primary
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);

        block_on_all(async {
            // This should succeed because read_only mode doesn't require a primary
            let client_result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                client_result.is_ok(),
                "read_only mode should connect without requiring a primary node"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_blocks_write_commands() {
        // Use a primary mock so the connection succeeds, then test write blocking
        let servers = create_primary_mock_with_replicas(0);
        let mock = &servers[0];

        let mut get_cmd = redis::cmd("GET");
        get_cmd.arg("foo");
        mock.add_response(&get_cmd, "$3\r\nbar\r\n".to_string());

        let addresses = get_mock_addresses(&servers);
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();

            // Write command should be blocked before reaching the server
            let mut set_cmd = redis::cmd("SET");
            set_cmd.arg("foo").arg("bar");
            let result = client.send_command(&set_cmd).await;
            assert!(result.is_err(), "Write command should be blocked");
            let err = result.unwrap_err();
            assert!(
                err.to_string()
                    .contains("write commands are not allowed in read-only mode"),
                "Error message should indicate write commands are not allowed, got: {}",
                err
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_allows_read_commands() {
        // Use a primary mock so the connection succeeds
        let servers = create_primary_mock_with_replicas(0);
        let mock = &servers[0];

        let mut get_cmd = redis::cmd("GET");
        get_cmd.arg("foo");
        mock.add_response(&get_cmd, "$3\r\nbar\r\n".to_string());

        let addresses = get_mock_addresses(&servers);
        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);

        block_on_all(async {
            let mut client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();

            // Read command should be allowed
            let result = client.send_command(&get_cmd).await;
            assert!(
                result.is_ok(),
                "Read command should be allowed in read-only mode, got error: {:?}",
                result.err()
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_rejects_az_affinity() {
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::AZAffinity.into();
        connection_request.client_az = "us-east-1a".into();

        block_on_all(async {
            let result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                result.is_err(),
                "AZAffinity should be rejected with read_only mode"
            );
            let err = format!("{:?}", result.unwrap_err());
            assert!(
                err.contains("read-only mode is not compatible with AZAffinity"),
                "Error message should indicate AZAffinity incompatibility, got: {}",
                err
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_rejects_az_affinity_replicas_and_primary() {
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::AZAffinityReplicasAndPrimary.into();
        connection_request.client_az = "us-east-1a".into();

        block_on_all(async {
            let result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                result.is_err(),
                "AZAffinityReplicasAndPrimary should be rejected with read_only mode"
            );
            let err = format!("{:?}", result.unwrap_err());
            assert!(
                err.contains("read-only mode is not compatible with AZAffinity"),
                "Error message should indicate AZAffinity incompatibility, got: {}",
                err
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_rejects_az_affinity_all_nodes() {
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::AZAffinityAllNodes.into();
        connection_request.client_az = "us-east-1a".into();

        block_on_all(async {
            let result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                result.is_err(),
                "AZAffinityAllNodes should be rejected with read_only mode"
            );
            let err = format!("{:?}", result.unwrap_err());
            assert!(
                err.contains("read-only mode is not compatible with AZAffinity"),
                "Error message should indicate AZAffinity incompatibility, got: {}",
                err
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_accepts_prefer_replica() {
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::PreferReplica.into();

        block_on_all(async {
            let result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                result.is_ok(),
                "PreferReplica should be accepted with read_only mode"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_accepts_primary_read_from() {
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);
        connection_request.read_from = ReadFrom::Primary.into();

        block_on_all(async {
            let result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            assert!(
                result.is_ok(),
                "Primary ReadFrom should be accepted with read_only mode (reads go to connected nodes)"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_skips_info_replication() {
        // Create a mock that tracks received commands
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let mut connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        connection_request.read_only = Some(true);

        block_on_all(async {
            let _client =
                StandaloneClient::create_client(connection_request.into(), None, None, None)
                    .await
                    .unwrap();

            // In read_only mode, INFO REPLICATION should not be sent
            // The mock should only receive connection-related commands, not INFO REPLICATION
            // Note: This test verifies the behavior indirectly - if INFO REPLICATION was sent,
            // the mock would fail because it doesn't have a response for it
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_normal_mode_requires_primary() {
        // Create a mock that responds as a replica (not primary)
        let mock = create_replica_only_mock();
        let addresses = get_mock_addresses(&[mock]);

        let connection_request =
            create_connection_request(addresses.as_slice(), &Default::default());
        // read_only is false by default

        block_on_all(async {
            let result =
                StandaloneClient::create_client(connection_request.into(), None, None, None).await;
            // Normal mode should fail because no primary is found
            assert!(
                result.is_err(),
                "Normal mode should fail without a primary node"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_primary_writes_replica_reads() {
        // Create a primary mock and a replica mock
        let servers = create_primary_mock_with_replicas(1);
        let primary_mock = &servers[0];
        let replica_mock = &servers[1];

        // Add SET command response to primary
        let mut set_cmd = redis::cmd("SET");
        set_cmd.arg("test_key").arg("test_value");
        primary_mock.add_response(&set_cmd, "+OK\r\n".to_string());

        // Add GET command response to replica (simulating replicated data)
        let mut get_cmd = redis::cmd("GET");
        get_cmd.arg("test_key");
        replica_mock.add_response(&get_cmd, "$10\r\ntest_value\r\n".to_string());

        let addresses = get_mock_addresses(&servers);
        let primary_address = vec![addresses[0].clone()];
        let replica_address = vec![addresses[1].clone()];

        block_on_all(async {
            // Create a normal client connected to the primary for writes
            let primary_connection_request =
                create_connection_request(primary_address.as_slice(), &Default::default());
            let mut primary_client = StandaloneClient::create_client(
                primary_connection_request.into(),
                None,
                None,
                None,
            )
            .await
            .expect("Primary client should connect successfully");

            // Create a read-only client connected to the replica for reads
            let mut replica_connection_request =
                create_connection_request(replica_address.as_slice(), &Default::default());
            replica_connection_request.read_only = Some(true);
            let mut replica_client = StandaloneClient::create_client(
                replica_connection_request.into(),
                None,
                None,
                None,
            )
            .await
            .expect("Read-only replica client should connect successfully");

            // Write to primary using normal client
            let write_result = primary_client.send_command(&set_cmd).await;
            assert!(
                write_result.is_ok(),
                "Write to primary should succeed, got error: {:?}",
                write_result.err()
            );

            // Read from replica using read-only client
            let read_result = replica_client.send_command(&get_cmd).await;
            assert!(
                read_result.is_ok(),
                "Read from replica should succeed in read-only mode, got error: {:?}",
                read_result.err()
            );
            let value = read_result.unwrap();
            assert_eq!(
                value,
                Value::BulkString(b"test_value".to_vec().into()),
                "Read value should match written value"
            );

            // Verify that write commands are blocked on the read-only replica client
            let blocked_write_result = replica_client.send_command(&set_cmd).await;
            assert!(
                blocked_write_result.is_err(),
                "Write command should be blocked on read-only client"
            );
            let err = blocked_write_result.unwrap_err();
            assert!(
                err.to_string()
                    .contains("write commands are not allowed in read-only mode"),
                "Error message should indicate write commands are not allowed, got: {}",
                err
            );
        });
    }

    async fn connections_named(admin: &mut redis::aio::MultiplexedConnection, name: &str) -> usize {
        let list: String = redis::cmd("CLIENT")
            .arg("LIST")
            .query_async(admin)
            .await
            .unwrap();
        list.lines()
            .filter(|line| line.contains(&format!(" name={name} ")))
            .count()
    }

    #[rstest]
    #[serial_test::parallel]
    #[timeout(LONG_STANDALONE_TEST_TIMEOUT)]
    fn test_drop_after_request_timed_out_closes_connection() {
        // A request that timed out while the server was paused is still owed a reply.
        // Once the client is dropped and the server answers, the connection must close.
        block_on_all(async {
            const CLIENT_NAME: &str = "drop-after-timeout";
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            let request = create_connection_request(
                std::slice::from_ref(&addr),
                &TestConfiguration {
                    client_name: Some(CLIENT_NAME.to_string()),
                    request_timeout: Some(500),
                    ..Default::default()
                },
            );
            let mut client = GlideClient::new(request.into(), None).await.unwrap();

            let mut admin = redis::Client::open(redis::ConnectionInfo {
                addr: addr.clone(),
                redis: redis::RedisConnectionInfo {
                    protocol: redis::ProtocolVersion::RESP2,
                    ..Default::default()
                },
            })
            .unwrap()
            .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
            .await
            .unwrap();
            assert_eq!(connections_named(&mut admin, CLIENT_NAME).await, 1);

            // The periodic connection check keeps a handle to the connection until its next
            // tick (every 3 s), and the connection only starts closing once every handle is
            // gone. The pause outlasts that, so the reply is still owed when it does.
            let mut pause = redis::cmd("CLIENT");
            pause.arg("PAUSE").arg(8000).arg("ALL");
            let _: () = pause.query_async(&mut admin).await.unwrap();
            let mut get = redis::cmd("GET");
            get.arg("key");
            let result = client.send_command(&mut get, None).await;
            assert!(
                result.as_ref().is_err_and(|err| err.is_timeout()),
                "GET under CLIENT PAUSE: {result:?}"
            );

            drop(client);

            // CLIENT LIST itself waits for the pause to end.
            let closed = tokio::time::timeout(std::time::Duration::from_secs(15), async {
                while connections_named(&mut admin, CLIENT_NAME).await > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .await;
            assert!(
                closed.is_ok(),
                "the dropped client's connection is still open after the server answered"
            );
        });
    }

    /// A read-only `Client` on the shared primary, plus a normal client to check
    /// what reached the server.
    async fn read_only_batch_clients() -> (GlideClient, StandaloneClient) {
        let config = TestConfiguration {
            shared_server: true,
            ..Default::default()
        };
        let checker = setup_test_basics_internal(&config).await.client;
        let mut request = create_connection_request(&[get_shared_server_address(false)], &config);
        request.cluster_mode_enabled = false;
        request.read_only = Some(true);
        let client = GlideClient::new(request.into(), None).await.unwrap();
        (client, checker)
    }

    async fn send_batch_or_transaction(
        client: &mut GlideClient,
        pipe: &redis::Pipeline,
        atomic: bool,
        raise_on_error: bool,
    ) -> redis::RedisResult<Value> {
        if atomic {
            client
                .send_transaction(pipe, None, None, raise_on_error)
                .await
        } else {
            client
                .send_pipeline(pipe, None, raise_on_error, None, Default::default())
                .await
        }
    }

    async fn key_exists(checker: &mut StandaloneClient, key: &str) -> bool {
        let reply = checker
            .send_command(redis::cmd("EXISTS").arg(key))
            .await
            .unwrap();
        i64::from_owned_redis_value(reply).unwrap() == 1
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_rejects_batch_with_write(
        #[values(false, true)] atomic: bool,
        #[values(0, 1, 2)] write_index: usize,
        #[values(false, true)] raise_on_error: bool,
    ) {
        block_on_all(async move {
            let (mut client, mut checker) = read_only_batch_clients().await;
            let key = generate_random_string(10);
            let mut pipe = redis::pipe();
            if atomic {
                pipe.atomic();
            }
            for i in 0..3 {
                if i == write_index {
                    pipe.cmd("set").arg(&key).arg("value");
                } else {
                    pipe.cmd("GET").arg(&key);
                }
            }

            let err = send_batch_or_transaction(&mut client, &pipe, atomic, raise_on_error)
                .await
                .expect_err("a batch with a write should be rejected in read-only mode");
            let single_err = client
                .send_command(redis::cmd("SET").arg(&key).arg("value"), None)
                .await
                .expect_err("a single write should be rejected in read-only mode");
            assert_eq!(err.kind(), redis::ErrorKind::ReadOnly, "got: {err}");
            assert_eq!(err.to_string(), single_err.to_string());
            assert!(
                !key_exists(&mut checker, &key).await,
                "the rejected batch must not write {key}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_mode_runs_read_only_batch(#[values(false, true)] atomic: bool) {
        block_on_all(async move {
            let (mut client, mut checker) = read_only_batch_clients().await;
            let key = generate_random_string(10);
            checker
                .send_command(redis::cmd("SET").arg(&key).arg("value"))
                .await
                .unwrap();
            let mut pipe = redis::pipe();
            if atomic {
                pipe.atomic();
            }
            pipe.cmd("GET").arg(&key).cmd("EXISTS").arg(&key);

            let reply = send_batch_or_transaction(&mut client, &pipe, atomic, true)
                .await
                .unwrap();
            assert_eq!(
                reply,
                Value::Array(vec![
                    Value::BulkString(b"value".to_vec().into()),
                    Value::Int(1)
                ])
            );
        });
    }

    /// Creates a standalone client with a 5s `connection_timeout` and returns the creation
    /// error and how long creation took.
    async fn failed_creation(
        addr: &redis::ConnectionAddr,
        configuration: &TestConfiguration,
    ) -> (ConnectionError, std::time::Duration) {
        let mut request = create_connection_request(std::slice::from_ref(addr), configuration);
        request.connection_timeout = 5_000;
        let start = std::time::Instant::now();
        match GlideClient::new(request.into(), None).await {
            Ok(_) => panic!("client creation should fail"),
            Err(err) => (err, start.elapsed()),
        }
    }

    /// Connects to `addr` as the default user, once the server accepts connections.
    async fn admin_connection(addr: &redis::ConnectionAddr) -> redis::aio::MultiplexedConnection {
        let client = redis::Client::open(redis::ConnectionInfo {
            addr: addr.clone(),
            redis: redis::RedisConnectionInfo::default(),
        })
        .unwrap();
        retry(|| async {
            client
                .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                .await
                .ok()
        })
        .await
    }

    /// Creates a user with password `pw` that may run everything except what `denied`
    /// (such as `-client`) takes away.
    async fn create_restricted_user(addr: &redis::ConnectionAddr, name: &str, denied: &str) {
        let mut acl = redis::cmd("ACL");
        acl.arg("SETUSER")
            .arg(name)
            .arg("on")
            .arg(">pw")
            .arg("~*")
            .arg("&*")
            .arg("+@all")
            .arg(denied);
        let admin = admin_connection(addr).await;
        admin.send_packed_command(&acl).await.unwrap();
    }

    /// A database index the server rejects fails client creation at once with the
    /// server's reply, instead of retrying until `connection_timeout` runs out.
    #[rstest]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_rejected_select_fails_client_creation_at_once(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            // Started, so the time bound below measures only the failed creation.
            wait_for_server_to_become_ready(&addr).await;
            let (err, elapsed) = failed_creation(
                &addr,
                &TestConfiguration {
                    // The server has 16 databases by default.
                    database_id: 99,
                    protocol,
                    ..Default::default()
                },
            )
            .await;
            let message = err.to_string();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "client creation took {elapsed:?}, it must not wait for connection_timeout: {message}"
            );
            assert!(message.contains("refused to switch database"), "{message}");
            assert!(message.contains("DB index is out of range"), "{message}");
            assert!(!message.contains("timed out"), "{message}");
        });
    }

    /// A `CLIENT SETNAME` the server rejects, here for an ACL user without `+client`,
    /// fails client creation at once with the server's reply.
    #[rstest]
    // The control client changes the global connection count that serial tests check.
    #[serial_test::parallel]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_rejected_client_setname_fails_client_creation_at_once(
        // RESP2 sends AUTH before CLIENT SETNAME, RESP3 sends HELLO with AUTH.
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            create_restricted_user(&addr, "noclient", "-client").await;

            let configuration = |client_name: Option<String>| TestConfiguration {
                connection_info: Some(redis::RedisConnectionInfo {
                    username: Some("noclient".to_string()),
                    password: Some("pw".to_string()),
                    ..Default::default()
                }),
                client_name,
                protocol,
                ..Default::default()
            };

            // Control: the same user connects when no client name is set.
            let request =
                create_connection_request(std::slice::from_ref(&addr), &configuration(None));
            assert!(GlideClient::new(request.into(), None).await.is_ok());

            let (err, elapsed) =
                failed_creation(&addr, &configuration(Some("myname".to_string()))).await;
            let message = err.to_string();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "client creation took {elapsed:?}, it must not wait for connection_timeout: {message}"
            );
            assert!(message.contains("refused to set client name"), "{message}");
            assert!(message.contains("NOPERM"), "{message}");
            assert!(!message.contains("timed out"), "{message}");
        });
    }

    /// With AZ affinity the client sends `INFO` during setup. A rejected `INFO`, here for an
    /// ACL user without `+info`, fails client creation at once with the server's reply.
    #[rstest]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_rejected_az_info_fails_client_creation_at_once() {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            create_restricted_user(&addr, "noinfo", "-info").await;

            let (err, elapsed) = failed_creation(
                &addr,
                &TestConfiguration {
                    connection_info: Some(redis::RedisConnectionInfo {
                        username: Some("noinfo".to_string()),
                        password: Some("pw".to_string()),
                        ..Default::default()
                    }),
                    read_from: Some(ReadFrom::AZAffinity),
                    client_az: Some("us-east-1a".to_string()),
                    ..Default::default()
                },
            )
            .await;
            let message = err.to_string();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "client creation took {elapsed:?}, it must not wait for connection_timeout: {message}"
            );
            assert!(
                message.contains("Failed to execute INFO command"),
                "{message}"
            );
            assert!(message.contains("NOPERM"), "{message}");
            assert!(!message.contains("timed out"), "{message}");
        });
    }

    /// A `NOAUTH` reply to `SELECT`, from a server that requires a password the client
    /// doesn't send, fails client creation at once with the server's reply. With RESP2
    /// and no password, `SELECT` is the first command the client sends.
    #[rstest]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_select_without_required_password_fails_client_creation_at_once() {
        block_on_all(async move {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            let admin = admin_connection(&addr).await;
            let mut config_set = redis::cmd("CONFIG");
            config_set.arg("SET").arg("requirepass").arg("pw");
            admin.send_packed_command(&config_set).await.unwrap();

            let (err, elapsed) = failed_creation(
                &addr,
                &TestConfiguration {
                    database_id: 1,
                    protocol: ProtocolVersion::RESP2,
                    ..Default::default()
                },
            )
            .await;
            let message = err.to_string();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "client creation took {elapsed:?}, it must not wait for connection_timeout: {message}"
            );
            assert!(message.contains("refused to switch database"), "{message}");
            assert!(message.contains("NOAUTH"), "{message}");
        });
    }

    /// A reply to `SELECT` or `CLIENT SETNAME` for a state that clears is retried: creation
    /// succeeds on the second connection.
    #[rstest]
    #[case::select_loading("SELECT", "LOADING Valkey is loading the dataset in memory")]
    #[case::setname_max_clients("CLIENT", "ERR max number of clients reached")]
    #[serial_test::parallel]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_client_creation_retries_transient_setup_replies(
        #[case] command: &str,
        #[case] reply: &str,
    ) {
        let server = ServerMock::new_with_command_scripts_accepting_reconnects(
            create_primary_responses(),
            HashMap::from([(
                command.to_string(),
                vec![format!("-{reply}\r\n"), "+OK\r\n".to_string()],
            )]),
        );
        let request = create_connection_request(
            &server.get_addresses(),
            &TestConfiguration {
                database_id: if command == "SELECT" { 1 } else { 0 },
                client_name: (command == "CLIENT").then(|| "myname".to_string()),
                connection_retry_strategy: Some(
                    glide_core::connection_request::ConnectionRetryStrategy {
                        number_of_retries: 3,
                        factor: 10,
                        exponent_base: 1,
                        ..Default::default()
                    },
                ),
                ..Default::default()
            },
        );

        block_on_all(async {
            if let Err(err) =
                StandaloneClient::create_client(request.into(), None, None, None).await
            {
                panic!("client creation failed: {err:?}");
            }
        });
        // The rejected attempt and the one that connected.
        assert_eq!(server.get_number_of_accepted_connections(), 2);
    }

    /// When every connection attempt fails until `connection_timeout` runs out, the
    /// timeout error carries the last attempt's error.
    #[rstest]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_connection_timeout_reports_the_last_error() {
        block_on_all(async move {
            // Nothing listens on this port, so every attempt is refused.
            let port = get_available_port();
            let mut request = create_connection_request(
                &[redis::ConnectionAddr::Tcp(IP_ADDRESS_V4.to_string(), port)],
                &TestConfiguration::default(),
            );
            request.connection_timeout = 500;
            let message = match GlideClient::new(request.into(), None).await {
                Ok(_) => panic!("client creation should fail with nothing listening"),
                Err(err) => err.to_string(),
            };
            assert!(
                message.contains("timed out, last error before the timeout:"),
                "{message}"
            );
            assert!(message.contains("refused"), "{message}");
        });
    }

    /// A failed `GlideClient::new` must not leave an orphaned connect task
    /// redialling in the background (#7809). The accept loop runs inside the same
    /// `block_on_all` future, so the runtime stays alive while an orphaned task
    /// would be retrying.
    #[rstest]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_failed_client_creation_leaves_no_orphaned_connect_task() {
        block_on_all(async move {
            // Bind the listener up front and let the port come from it: a TCP
            // connect then succeeds while no server speaks RESP, so creation
            // times out. This also removes the probe-then-bind race that
            // `get_available_port()` leaves open.
            let listener = get_listener_on_available_port();
            let port = listener
                .local_addr()
                .expect("listener should have a local address")
                .port();
            listener
                .set_nonblocking(true)
                .expect("listener should go non-blocking");

            let mut request = create_connection_request(
                &[redis::ConnectionAddr::Tcp(IP_ADDRESS_V4.to_string(), port)],
                &TestConfiguration {
                    // Tiny backoff, so an unfixed reconnect loop would redial
                    // continuously rather than in rare bursts.
                    connection_retry_strategy: Some(
                        glide_core::connection_request::ConnectionRetryStrategy {
                            number_of_retries: 1,
                            factor: 1,
                            exponent_base: 1,
                            ..Default::default()
                        },
                    ),
                    ..Default::default()
                },
            );
            request.connection_timeout = 300;

            let error = match GlideClient::new(request.into(), None).await {
                Ok(_) => panic!("creation against a listener that never speaks RESP should fail"),
                Err(error) => error,
            };
            // Pin the path that spawns the CreateError reconnect task: a real
            // connection attempt made it past validation and timed out on the RESP
            // handshake, rather than being rejected before the task was spawned.
            assert!(
                matches!(error, ConnectionError::Standalone(_)),
                "expected a standalone connection failure, got {error:?}"
            );
            assert!(
                error.to_string().contains("timed out"),
                "expected the RESP handshake to time out, got {error}"
            );

            // All owners of the failed node's connection are gone by now: an
            // orphaned reconnect task would connect to this listener on every
            // retry, a fixed one exits at its next ownership check. Count empty
            // polls rather than measure a quiet window by wall clock: one
            // in-flight attempt may still land, but an orphan keeps redialling,
            // so the empty-poll streak never reaches the threshold. A stalled
            // process cannot end the loop early either.
            const QUIET_POLLS: usize = 50;
            let total = std::time::Duration::from_secs(3);
            let start = std::time::Instant::now();
            let mut empty_polls = 0;
            while start.elapsed() < total && empty_polls < QUIET_POLLS {
                match listener.accept() {
                    Ok((stream, _)) => {
                        empty_polls = 0;
                        drop(stream); // close it, so a redialling loop reconnects
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        empty_polls += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    Err(err) => panic!("accept failed: {err}"),
                }
            }

            assert_eq!(
                empty_polls, QUIET_POLLS,
                "an orphaned connect task is still redialling after the failed \
                 creation dropped its connection"
            );
        });
    }
}
