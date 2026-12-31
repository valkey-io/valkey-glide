// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

#[cfg(test)]
mod cluster_client_tests {
    use std::collections::HashMap;
    #[cfg(unix)]
    use std::sync::Arc;
    #[cfg(unix)]
    use std::time::Duration;

    use crate::constants::{IP_ADDRESS_V4, IP_ADDRESS_V6};
    use crate::utilities::{
        cluster::{
            LONG_CLUSTER_TEST_TIMEOUT, RedisCluster, SHORT_CLUSTER_TEST_TIMEOUT,
            create_cluster_client, setup_cluster_with_replicas, setup_test_basics_internal,
        },
        *,
    };
    use glide_core::{
        client::Client,
        connection_request::{
            self, ProtocolVersion as GlideProtocolVersion, PubSubChannelsOrPatterns,
            PubSubSubscriptions, ReadFrom,
        },
    };
    use redis::{
        InfoDict, RedisConnectionInfo, Value,
        cluster_routing::{
            MultipleNodeRoutingInfo, Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr,
        },
    };
    use rstest::rstest;
    use versions::Versioning;

    fn count_primary_or_replica(value: &str) -> (u16, u16) {
        if value.contains("role:master") {
            (1, 0)
        } else if value.contains("role:slave") {
            (0, 1)
        } else {
            (0, 0)
        }
    }

    fn count_primaries_and_replicas(info_replication: HashMap<String, String>) -> (u16, u16) {
        info_replication
            .into_iter()
            .fold((0, 0), |acc, (_, value)| {
                let count = count_primary_or_replica(&value);
                (acc.0 + count.0, acc.1 + count.1)
            })
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_routing_no_provided_route() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                ..Default::default()
            })
            .await;

            let mut cmd = redis::cmd("INFO");
            cmd.arg("REPLICATION");
            let info = test_basics
                .client
                .send_command(&mut cmd, None)
                .await
                .unwrap();
            let info = redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
            let (primaries, replicas) = count_primaries_and_replicas(info);
            assert_eq!(primaries, 3);
            assert_eq!(replicas, 0);
        });
    }

    /// A pooled IAM client's re-AUTH goes to every node, but a transaction is
    /// open on one: that node's QUEUED must fail the borrow instead of hiding
    /// behind the other nodes' OK. The transaction is opened on each node in
    /// turn, so whichever node's reply comes last, some round would hide it.
    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_reauth_queued_on_one_node_fails_the_borrow() {
        block_on_all(async {
            // IAM sends its token over TLS only.
            let mut test_basics = setup_cluster_with_replicas(
                TestConfiguration {
                    shared_server: false,
                    use_tls: true,
                    ..Default::default()
                },
                1,
                3,
            )
            .await;
            let cluster = test_basics.cluster.as_ref().unwrap();
            let addresses = cluster.get_server_addresses();
            // An IAM user the server accepts with any token.
            let mut acl = redis::cmd("ACL");
            acl.arg("SETUSER")
                .arg("iam-user")
                .arg("on")
                .arg("nopass")
                .arg("~*")
                .arg("&*")
                .arg("+@all");
            test_basics
                .client
                .send_command(
                    &mut acl,
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllNodes,
                        None,
                    ))),
                )
                .await
                .unwrap();

            let configuration = TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                use_tls: true,
                request_timeout: Some(10000),
                ..Default::default()
            };
            let mut request: glide_core::client::ConnectionRequest =
                create_connection_request(&addresses, &configuration).into();
            let provider: glide_core::iam::CredentialsProvider = std::sync::Arc::new(|| {
                Ok((
                    "test_access_key".to_string(),
                    "test_secret_key".to_string(),
                    None,
                    None,
                ))
            });
            request.authentication_info = Some(glide_core::client::AuthenticationInfo {
                username: Some("iam-user".to_string()),
                password: None,
                iam_config: Some(glide_core::client::IamAuthenticationConfig {
                    cluster_name: "test-cluster".to_string(),
                    region: "us-east-1".to_string(),
                    service_type: glide_core::iam::ServiceType::ElastiCache,
                    refresh_interval_seconds: None,
                    credentials_provider: Some(provider),
                }),
            });
            let mut client = Client::new(request, None).await.unwrap();

            for address in &addresses {
                let (redis::ConnectionAddr::Tcp(host, port)
                | redis::ConnectionAddr::TcpTls { host, port, .. }) = address
                else {
                    panic!("unexpected address {address:?}");
                };
                let route = || {
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                        host: host.clone(),
                        port: *port,
                    }))
                };
                // A transaction the client doesn't track: the rejected DISCARD
                // clears the client's flag, but the server keeps it open.
                client
                    .send_command(&mut redis::cmd("MULTI"), route())
                    .await
                    .unwrap();
                let mut discard = redis::cmd("DISCARD");
                discard.arg("extra");
                client
                    .send_command(&mut discard, route())
                    .await
                    .unwrap_err();

                client.refresh_iam_token().await.unwrap();
                let err = client
                    .prepare_for_borrow()
                    .await
                    .expect_err("the re-AUTH was queued on one node");
                assert_eq!(err.kind(), redis::ErrorKind::ClientError, "{err}");
                assert!(err.to_string().contains("queued"), "{err}");

                // Close the transaction, dropping the queued AUTH.
                client
                    .send_command(&mut redis::cmd("DISCARD"), route())
                    .await
                    .unwrap();
            }
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_routing_to_all_primaries() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                ..Default::default()
            })
            .await;

            let mut cmd = redis::cmd("INFO");
            cmd.arg("REPLICATION");
            let info = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllMasters,
                        None,
                    ))),
                )
                .await
                .unwrap();
            let info = redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
            let (primaries, replicas) = count_primaries_and_replicas(info);
            assert_eq!(primaries, 3);
            assert_eq!(replicas, 0);
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_routing_to_all_nodes() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                ..Default::default()
            })
            .await;

            let mut cmd = redis::cmd("INFO");
            cmd.arg("REPLICATION");
            let info = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllNodes,
                        None,
                    ))),
                )
                .await
                .unwrap();
            let info = redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
            let (primaries, replicas) = count_primaries_and_replicas(info);
            assert_eq!(primaries, 3);
            assert_eq!(replicas, 3);
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_routing_by_slot_to_primary() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                ..Default::default()
            })
            .await;

            let mut cmd = redis::cmd("INFO");
            cmd.arg("REPLICATION");
            let info = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::SingleNode(
                        SingleNodeRoutingInfo::SpecificNode(Route::new(0, SlotAddr::Master)),
                    )),
                )
                .await
                .unwrap();
            let info = redis::from_owned_redis_value::<String>(info).unwrap();
            let (primaries, replicas) = count_primary_or_replica(&info);
            assert_eq!(primaries, 1);
            assert_eq!(replicas, 0);
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_routing_by_slot_to_replica_if_read_from_replica_configuration_allows() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                read_from: Some(ReadFrom::PreferReplica),
                ..Default::default()
            })
            .await;

            let mut cmd = redis::cmd("INFO");
            cmd.arg("REPLICATION");
            let info = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::SingleNode(
                        SingleNodeRoutingInfo::SpecificNode(Route::new(
                            0,
                            SlotAddr::ReplicaOptional,
                        )),
                    )),
                )
                .await
                .unwrap();
            let info = redis::from_owned_redis_value::<String>(info).unwrap();
            let (primaries, replicas) = count_primary_or_replica(&info);
            assert_eq!(primaries, 0);
            assert_eq!(replicas, 1);
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_key_scans_return_every_entry_with_read_from_replica() {
        // (scan, fill command, values per entry in a scan reply). 1000 entries is above
        // the compact-encoding limit, so the cursors are hash-table positions.
        const CASES: [(&str, &str, usize); 3] = [
            ("HSCAN", "HSET", 2),
            ("SSCAN", "SADD", 1),
            ("ZSCAN", "ZADD", 2),
        ];
        const ENTRIES: usize = 1000;
        block_on_all(async {
            let mut test_basics = setup_cluster_with_replicas(
                TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    shared_server: false,
                    read_from: Some(ReadFrom::PreferReplica),
                    ..Default::default()
                },
                2,
                3,
            )
            .await;
            let client = &mut test_basics.client;
            for (scan, add, _) in CASES {
                let mut fill = redis::cmd(add);
                fill.arg(format!("{{scan}}:{scan}"));
                for i in 0..ENTRIES {
                    match add {
                        "HSET" => fill.arg(format!("f{i}")).arg(format!("v{i}")),
                        "ZADD" => fill.arg(i).arg(format!("m{i}")),
                        _ => fill.arg(format!("m{i}")),
                    };
                }
                client.send_command(&mut fill, None).await.unwrap();
            }
            // Both replicas must hold the data, or the result would depend on timing.
            let primary = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                redis::cluster_topology::get_slot(b"scan"),
                SlotAddr::Master,
            )));
            let mut wait = redis::cmd("WAIT");
            wait.arg(2).arg(5000);
            let acked = client.send_command(&mut wait, Some(primary)).await.unwrap();
            assert_eq!(acked, Value::Int(2));
            for (scan, _, stride) in CASES {
                let mut seen = std::collections::HashSet::new();
                let mut cursor = "0".to_string();
                for _ in 0..ENTRIES {
                    let mut cmd = redis::cmd(scan);
                    cmd.arg(format!("{{scan}}:{scan}"))
                        .arg(&cursor)
                        .arg("COUNT")
                        .arg(10);
                    let reply = client.send_command(&mut cmd, None).await.unwrap();
                    let (next, items): (String, Vec<String>) =
                        redis::from_owned_redis_value(reply).unwrap();
                    seen.extend(items.into_iter().step_by(stride));
                    cursor = next;
                    if cursor == "0" {
                        break;
                    }
                }
                assert_eq!(seen.len(), ENTRIES, "{scan} returned an incomplete set");
            }
        });
    }
    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_routing_by_slot_to_replica_override_read_from_replica_configuration() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                read_from: Some(ReadFrom::Primary),
                ..Default::default()
            })
            .await;

            let mut cmd = redis::cmd("INFO");
            cmd.arg("REPLICATION");
            let info = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::SingleNode(
                        SingleNodeRoutingInfo::SpecificNode(Route::new(
                            0,
                            SlotAddr::ReplicaRequired,
                        )),
                    )),
                )
                .await
                .unwrap();
            let info = redis::from_owned_redis_value::<String>(info).unwrap();
            let (primaries, replicas) = count_primary_or_replica(&info);
            assert_eq!(primaries, 0);
            assert_eq!(replicas, 1);
        });
    }

    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_fail_creation_with_unsupported_sharded_pubsub() {
        block_on_all(async {
            let mut test_basics = setup_cluster_with_replicas(
                TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    shared_server: false,
                    ..Default::default()
                },
                0,
                3,
            )
            .await;

            // get engine version
            let mut cmd = redis::cmd("INFO");
            let info = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)),
                )
                .await
                .unwrap();

            let info_dict: InfoDict = redis::from_owned_redis_value(info).unwrap();
            match info_dict.get::<String>("redis_version") {
                Some(version) => match (Versioning::new(version), Versioning::new("7.0")) {
                    (Some(server_ver), Some(min_ver)) => {
                        if server_ver < min_ver {
                            // try to create client with initial nodes lacking the target sharded subscription node
                            let cluster = test_basics.cluster.unwrap();
                            let mut addresses = cluster.get_server_addresses();
                            addresses.truncate(1);

                            let mut connection_request =
                                connection_request::ConnectionRequest::new();
                            connection_request.addresses =
                                addresses.iter().map(get_address_info).collect();

                            connection_request.cluster_mode_enabled = true;
                            // Assumes the current implementation of the test cluster, where slots are distributed across nodes
                            // in a monotonically increasing order.
                            let mut last_slot_channel = PubSubChannelsOrPatterns::new();
                            last_slot_channel
                                .channels_or_patterns
                                .push("last-slot-channel-{16383}".as_bytes().into());

                            let mut subs = PubSubSubscriptions::new();
                            // First try to create a client with the Exact subscription
                            subs.channels_or_patterns_by_type
                                .insert(0, last_slot_channel.clone());
                            connection_request.pubsub_subscriptions =
                                protobuf::MessageField::from_option(Some(subs.clone()));

                            let _client = Client::new(connection_request.clone().into(), None)
                                .await
                                .unwrap();

                            // Now try to create a client with a Sharded subscription which should fail
                            subs.channels_or_patterns_by_type
                                .insert(2, last_slot_channel);
                            connection_request.pubsub_subscriptions =
                                protobuf::MessageField::from_option(Some(subs));

                            let client = Client::new(connection_request.into(), None).await;
                            assert!(client.is_err());
                        }
                    }
                    _ => {
                        panic!("Failed to parse engine version");
                    }
                },
                _ => {
                    panic!("Could not determine engine version from INFO result");
                }
            }
        });
    }

    // Helper function to get client count on shared cluster primaries using AllMasters routing
    async fn get_total_clients_on_shared_cluster_primaries(client: &mut Client) -> usize {
        let mut cmd = redis::Cmd::new();
        cmd.arg("CLIENT").arg("LIST");

        let routing_info = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
        let mut total_clients = 0;

        glide_logger::log_info(
            "TestClusterLazyHelper",
            "Querying CLIENT LIST on all shared cluster primaries via AllMasters routing.",
        );

        match client.send_command(&mut cmd, Some(routing_info)).await {
            Ok(Value::Map(node_results_map)) => {
                for (_node_addr_value, node_result_value) in node_results_map {
                    match node_result_value {
                        Value::BulkString(bytes) => {
                            // RESP2 response
                            let s = String::from_utf8_lossy(&bytes);
                            total_clients += s.lines().count();
                        }
                        Value::VerbatimString { text, format: _ } => {
                            // RESP3 response
                            total_clients += text.lines().count();
                        }
                        _ => {
                            glide_logger::log_warn(
                                "TestClusterLazyHelper",
                                format!(
                                    "CLIENT LIST from a primary (AllMasters) returned unexpected inner type for a node's result: {node_result_value:?}"
                                ),
                            );
                        }
                    }
                }
            }
            Ok(other_type) => {
                // Logging if returned type is not a map as we expect
                glide_logger::log_warn(
                    "TestClusterLazyHelper",
                    format!(
                        "CLIENT LIST with AllMasters routing returned an unexpected type (expected Map): {other_type:?}"
                    ),
                );
            }
            Err(e) => {
                glide_logger::log_warn(
                    "TestClusterLazyHelper",
                    format!("CLIENT LIST with AllMasters routing failed: {e:?}"),
                );
            }
        }

        glide_logger::log_info(
            "TestClusterLazyHelper",
            format!("Total clients found on shared primaries (AllMasters): {total_clients}"),
        );
        total_clients
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    /// Test that verifies the client maintains the correct database ID after an automatic reconnection.
    /// This test:
    /// 1. Creates a client connected to database 4
    /// 2. Verifies the initial connection is to the correct database
    /// 3. Simulates a connection drop by killing the connection
    /// 4. Sends another command to the same node, which either fails due to the dropped connection
    ///    and is retried there until the client reconnects, or succeeds on a new connection
    /// 5. Verifies the reply came from a new connection (new client ID) that is still on db=4
    /// This ensures that database selection persists across reconnections.
    fn test_set_database_id_after_reconnection() {
        let mut client_info_cmd = redis::cmd("CLIENT");
        client_info_cmd.arg("INFO");
        block_on_all(async {
            // First create a basic client to check server version
            let mut version_check_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                ..Default::default()
            })
            .await;

            // Skip test if server version is less than 9.0 (database isolation not supported)
            if !version_greater_or_equal(&mut version_check_basics.client, "9.0.0").await {
                return;
            }
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                database_id: 4, // Set a specific database ID
                ..Default::default()
            })
            .await;

            // Client IDs are per node, so pin CLIENT INFO to a single node.
            let client_info_route = Some(RoutingInfo::SingleNode(
                SingleNodeRoutingInfo::SpecificNode(Route::new(0, SlotAddr::Master)),
            ));

            let client_info = test_basics
                .client
                .send_command(&mut client_info_cmd, client_info_route.clone())
                .await
                .unwrap();
            let client_info_str = match client_info {
                redis::Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                redis::Value::VerbatimString { text, .. } => text,
                _ => panic!("Unexpected CLIENT INFO response type: {:?}", client_info),
            };
            assert!(client_info_str.contains("db=4"));

            // Extract initial client ID
            let initial_client_id =
                extract_client_id(&client_info_str).expect("Failed to extract initial client ID");

            // Kill only this client's connection. `kill_connection` would kill every client on the
            // shared cluster, including the connections of the tests running beside this one.
            let mut kill_cmd = redis::cmd("CLIENT");
            kill_cmd
                .arg("KILL")
                .arg("ID")
                .arg(&initial_client_id)
                .arg("SKIPME")
                .arg("NO");
            let killed = test_basics
                .client
                .send_command(&mut kill_cmd, client_info_route.clone())
                .await
                .unwrap();
            assert_eq!(killed, Value::Int(1));

            let res = test_basics
                .client
                .send_command(&mut client_info_cmd, client_info_route.clone())
                .await;
            let new_client_info = match res {
                Err(err) => {
                    // Connection was dropped as expected
                    assert!(
                        err.is_connection_dropped()
                            || err.is_timeout()
                            || err.kind() == redis::ErrorKind::AllConnectionsUnavailable
                            || err.kind() == redis::ErrorKind::ClientError,
                        "Expected connection dropped, timeout, unavailable, or recovery error, got: {err:?}",
                    );
                    // Retry on the same node: the other nodes' connections were never killed.
                    retry(|| async {
                        let mut client = test_basics.client.clone();
                        let mut cmd = client_info_cmd.clone();
                        let response = client
                            .send_command(&mut cmd, client_info_route.clone())
                            .await
                            .ok()?;
                        match response {
                            redis::Value::BulkString(bytes) => {
                                Some(String::from_utf8_lossy(&bytes).to_string())
                            }
                            redis::Value::VerbatimString { text, .. } => Some(text),
                            _ => None,
                        }
                    })
                    .await
                }
                Ok(response) => match response {
                    redis::Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                    redis::Value::VerbatimString { text, .. } => text,
                    _ => panic!("Unexpected CLIENT INFO response type: {:?}", response),
                },
            };
            let new_client_id =
                extract_client_id(&new_client_info).expect("Failed to extract new client ID");
            assert_ne!(
                initial_client_id, new_client_id,
                "Client ID should change after reconnection"
            );
            // Check that the database ID is still 4
            assert!(new_client_info.contains("db=4"));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_lazy_cluster_connection_establishes_on_first_command(
        #[values(GlideProtocolVersion::RESP2, GlideProtocolVersion::RESP3)]
        protocol: GlideProtocolVersion,
    ) {
        block_on_all(async move {
            const USE_TLS: bool = false;

            // 1. Base configuration for creating the DEDICATED cluster (Cluster A)
            // and the monitoring client.
            let base_config_for_dedicated_cluster = TestConfiguration {
                use_tls: USE_TLS,
                protocol,
                shared_server: false, // <<<< This ensures a dedicated cluster is made
                cluster_mode: ClusterMode::Enabled,
                lazy_connect: false, // Monitoring client connects eagerly
                client_name: Some("base_config".into()),
                ..Default::default()
            };

            // 2. Setup the dedicated cluster (Cluster A) and the monitoring client.
            // `monitoring_test_basics` now owns Cluster A.
            let mut monitoring_client_config = base_config_for_dedicated_cluster.clone();
            monitoring_client_config.client_name = Some("monitoring_client".into());
            let monitoring_test_basics = setup_test_basics_internal(monitoring_client_config).await;
            let mut monitoring_client = monitoring_test_basics.client;

            // Get addresses from the DEDICATED Cluster A
            let dedicated_cluster_addresses = monitoring_test_basics
                .cluster
                .as_ref()
                .expect("Dedicated cluster (Cluster A) should have been created")
                .get_server_addresses(); // This returns Vec<redis::ConnectionAddr>

            // 3. Get initial client count on Cluster A.
            let clients_before_lazy_init =
                get_total_clients_on_shared_cluster_primaries(&mut monitoring_client).await;
            glide_logger::log_info(
                "TestClusterLazy",
                format!(
                    "Clients before lazy client init (protocol={protocol:?} on dedicated cluster A): {clients_before_lazy_init}"
                ),
            );

            // 4. Manually create the ConnectionRequest for the lazy client,
            //    pointing to the DEDICATED Cluster A.
            //    We use the `base_config_for_dedicated_cluster` for other settings.
            let mut lazy_client_config = base_config_for_dedicated_cluster;
            lazy_client_config.lazy_connect = true;
            lazy_client_config.client_name = Some("lazy_config".into());

            // Create connection request directly with our dedicated cluster addresses
            let lazy_connection_request = create_connection_request(
                &dedicated_cluster_addresses,
                &lazy_client_config, // Uses the same config but with lazy_connect=true
            );

            // 5. Create the client
            let mut lazy_glide_client = Client::new(lazy_connection_request.into(), None)
                .await
                .expect("Failed to create lazy client for Cluster A");

            // 6. Assert that no new connections were made yet by the lazy client on Cluster A.
            let clients_after_lazy_init =
                get_total_clients_on_shared_cluster_primaries(&mut monitoring_client).await;
            glide_logger::log_info(
                "TestClusterLazy",
                format!(
                    "Clients after lazy client init (protocol={protocol:?} on dedicated cluster A): {clients_after_lazy_init}"
                ),
            );
            assert_eq!(
                clients_after_lazy_init, clients_before_lazy_init,
                "Lazy client (on dedicated cluster A) should not establish new connections before the first command. Before: {clients_before_lazy_init}, After: {clients_after_lazy_init}. protocol={protocol:?}"
            );

            assert!(lazy_glide_client.is_lazy());

            // 7. Send the first command using the lazy client to Cluster A.
            glide_logger::log_info(
                "TestClusterLazy",
                format!(
                    "Sending first command to lazy client (PING) (protocol={protocol:?} on dedicated cluster A)"
                ),
            );
            let ping_response = lazy_glide_client
                .send_command(&mut redis::cmd("PING"), None)
                .await;
            assert!(
                ping_response.is_ok(),
                "PING command failed (on dedicated cluster A): {:?}. protocol={:?}",
                ping_response.as_ref().err(),
                protocol
            );
            assert_eq!(
                ping_response.unwrap(),
                redis::Value::SimpleString("PONG".to_string())
            );
            assert!(!lazy_glide_client.is_lazy());

            // 8. Assert that new connections were made on Cluster A by the lazy client.
            let clients_after_first_command =
                get_total_clients_on_shared_cluster_primaries(&mut monitoring_client).await;
            glide_logger::log_info(
                "TestClusterLazy",
                format!(
                    "Clients after first command (protocol={protocol:?} on dedicated cluster A): {clients_after_first_command}"
                ),
            );
            assert!(
                clients_after_first_command > clients_before_lazy_init,
                "Lazy client (on dedicated cluster A) should establish new connections after the first command. Before: {clients_before_lazy_init}, After: {clients_after_first_command}. protocol={protocol:?}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_tls_connection_with_custom_root_cert() {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();

            let cluster = RedisCluster::new_with_tls(3, 0, Some(tls_paths));
            let cluster_addresses = cluster.get_server_addresses();

            // Create connection request with custom root certificate
            let mut connection_request = create_connection_request(
                &cluster_addresses,
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    cluster_mode: ClusterMode::Enabled,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs = vec![ca_cert_bytes.into()];

            // Test that connection works with custom root cert
            let mut client = Client::new(connection_request.into(), None)
                .await
                .expect("Failed to create cluster client with custom root cert");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_tls_connection_fails_with_wrong_root_cert() {
        block_on_all(async move {
            // Create a TLS cluster with one set of certificates
            let server_tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let server_tls_paths = build_tls_file_paths(&server_tempdir);

            // Create different CA certificate for client
            let client_tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let client_tls_paths = build_tls_file_paths(&client_tempdir);
            let wrong_ca_cert_bytes = client_tls_paths.read_ca_cert_as_bytes();

            let cluster = RedisCluster::new_with_tls(3, 0, Some(server_tls_paths));
            let cluster_addresses = cluster.get_server_addresses();

            // Try to connect with wrong root certificate
            let mut connection_request = create_connection_request(
                &cluster_addresses,
                &TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    cluster_mode: ClusterMode::Enabled,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs = vec![wrong_ca_cert_bytes.into()];

            // Connection should fail due to certificate mismatch
            let client_result = Client::new(connection_request.into(), None).await;
            assert!(
                client_result.is_err(),
                "Expected cluster connection to fail with wrong root certificate"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_tls_connection_with_ip_address_succeeds(
        #[values(IP_ADDRESS_V4, IP_ADDRESS_V6)] host: &str,
    ) {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();
            let cluster = RedisCluster::new_with_tls(3, 0, Some(tls_paths));

            // Wait to ensure server is ready before connecting.
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;

            let default_address = cluster.get_server_addresses()[0].clone();
            let ip_addr = match default_address {
                redis::ConnectionAddr::TcpTls { port, .. } => redis::ConnectionAddr::TcpTls {
                    host: host.to_string(),
                    port,
                    insecure: false,
                    tls_params: None,
                },
                _ => panic!("Expected TLS address"),
            };

            let mut connection_request = create_connection_request(
                &[ip_addr],
                &TestConfiguration {
                    use_tls: true,
                    cluster_mode: ClusterMode::Enabled,
                    shared_server: false,
                    ..Default::default()
                },
            );
            connection_request.tls_mode = glide_core::connection_request::TlsMode::SecureTls.into();
            connection_request.root_certs = vec![ca_cert_bytes.into()];

            let mut client = Client::new(connection_request.into(), None)
                .await
                .expect("Failed to create cluster client with IP address");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_connection_with_ip_address_succeeds(
        #[values(IP_ADDRESS_V4, IP_ADDRESS_V6)] host: &str,
    ) {
        block_on_all(async move {
            let cluster = RedisCluster::new(false, &None, None, None);

            // Wait to ensure server is ready before connecting.
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;

            let default_address = cluster.get_server_addresses()[0].clone();
            let ip_addr = match default_address {
                redis::ConnectionAddr::Tcp(_, port) => {
                    redis::ConnectionAddr::Tcp(host.to_string(), port)
                }
                _ => panic!("Expected TCP address"),
            };

            let connection_request = create_connection_request(
                &[ip_addr],
                &TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    shared_server: false,
                    ..Default::default()
                },
            );

            let mut client = Client::new(connection_request.into(), None)
                .await
                .expect("Failed to create cluster client with IP address");

            assert_connected(&mut client).await;
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    #[serial_test::serial]
    fn test_cluster_connection_fails_with_permission_denied() {
        block_on_all(async {
            // Setup a cluster with default (unrestricted) access
            let test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: false,
                ..Default::default()
            })
            .await;

            let cluster = test_basics.cluster.as_ref().unwrap();
            let mut client = test_basics.client;

            let username = "restricted_user";
            let password = "test_password_456";

            let mut cmd = redis::cmd("ACL");
            cmd.arg("SETUSER")
                .arg(username)
                .arg("on")
                .arg("allkeys")
                .arg("+@all")
                .arg("-cluster")
                .arg(format!(">{password}"));
            let routing = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None));
            let set_user = client.send_command(&mut cmd, Some(routing)).await;

            assert!(
                set_user.is_ok(),
                "Failed to set up ACL users for testing {:?}",
                set_user.err()
            );

            // Create a new connection request with the restricted user's credentials
            let restricted_configuration = TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                connection_info: Some(RedisConnectionInfo {
                    username: Some(username.to_string()),
                    password: Some(password.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let addresses = cluster.get_server_addresses();
            let mut connection_request =
                create_connection_request(&addresses, &restricted_configuration);

            // Increase connection timeout to 10 seconds to allow retries to complete
            connection_request.connection_timeout = 10_000;

            // Reconnect with the restricted user.
            let result = Client::new(connection_request.into(), None).await;

            // Assert that connection failed
            assert!(
                result.is_err(),
                "Expected connection to fail with cluster slots permission"
            );

            if let Err(err) = result {
                let error_msg = format!("{:?}", err);
                // Assert the error contains permission error
                assert!(
                    error_msg.contains("PermissionDenied"),
                    "Error should be a perrmission error, got: {}",
                    error_msg
                );
            }
        });
    }

    #[cfg(unix)]
    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_reconnect_to_initial_nodes_doesnt_block_throughput() {
        // Test for #4990: Failover causes near-zero throughput
        // See: https://github.com/valkey-io/valkey-glide/issues/4990
        //
        // Kills all cluster nodes with a TCP blackhole as seed node, then measures how many
        // commands complete in a time window during reconnection. Without the fix, poll_flush
        // blocks behind the reconnect task (2000ms per attempt) and commands are not processed.
        // With the fix, ReconnectToInitialNodes path calls fail_pending_requests immediately,
        // so commands get ClientError quickly and the loop can advance.
        block_on_all(async {
            const CONNECTION_TIMEOUT_MS: u64 = 2000;
            const WINDOW_MS: u64 = 3000;
            const MIN_COMMANDS_WITH_FIX: u32 = 10;

            // TCP blackhole: accepts connections but never responds.
            // Simulates a seed node whose DNS hasn't updated after failover.
            let blackhole_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind blackhole listener");
            let blackhole_port = blackhole_listener.local_addr().unwrap().port();
            let held_streams = Arc::new(std::sync::Mutex::new(Vec::<tokio::net::TcpStream>::new()));
            let held_clone = held_streams.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = blackhole_listener.accept().await {
                    held_clone.lock().unwrap().push(stream);
                }
            });

            let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
            let cluster_addresses = cluster.get_server_addresses();
            let pids = cluster.all_server_pids();

            // Add blackhole as a seed node to trigger blocking reconnect behavior
            let mut initial_nodes: Vec<redis::ConnectionInfo> = cluster_addresses
                .iter()
                .map(|addr| redis::ConnectionInfo {
                    addr: addr.clone(),
                    redis: redis::RedisConnectionInfo::default(),
                })
                .collect();
            initial_nodes.push(redis::ConnectionInfo {
                addr: redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), blackhole_port),
                redis: redis::RedisConnectionInfo::default(),
            });

            let cluster_client = redis::cluster::ClusterClientBuilder::new(initial_nodes)
                .periodic_connections_checks(Some(Duration::from_millis(100)))
                .connection_timeout(Duration::from_millis(CONNECTION_TIMEOUT_MS))
                .slots_refresh_rate_limit(Duration::from_millis(0), 0)
                .build()
                .expect("build cluster client");

            let mut conn: redis::cluster_async::ClusterConnection = cluster_client
                .get_async_connection(None, None, None, None)
                .await
                .expect("connect to cluster");

            let ping: redis::RedisResult<redis::Value> = conn
                .route_command(
                    &redis::cmd("PING"),
                    redis::cluster_routing::RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random),
                )
                .await;
            assert!(ping.is_ok(), "PING before kill failed: {:?}", ping);

            // Kill all cluster nodes to trigger reconnect
            for pid in &pids {
                std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .output()
                    .ok();
            }

            // Wait for connection health checks to detect failures
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Measure how many commands complete (success or error) in the window.
            // With fail-fast, each command gets ClientError immediately so the loop
            // advances quickly. Without the fix, each command would block for
            // CONNECTION_TIMEOUT_MS waiting for the reconnect task to finish.
            let mut completed: u32 = 0;
            let mut cmd = redis::cmd("GET");
            cmd.arg("{test}key");
            let window_start = std::time::Instant::now();

            while window_start.elapsed() < Duration::from_millis(WINDOW_MS) {
                let _ = tokio::time::timeout(
                    Duration::from_millis(CONNECTION_TIMEOUT_MS + 500),
                    conn.route_command(
                        &cmd,
                        redis::cluster_routing::RoutingInfo::SingleNode(
                            SingleNodeRoutingInfo::SpecificNode(Route::new(0, SlotAddr::Master)),
                        ),
                    ),
                )
                .await;
                completed += 1;
            }

            assert!(
                completed >= MIN_COMMANDS_WITH_FIX,
                "Send loop blocked: only {}/{} commands completed in {}ms. \
                 Each command serialized behind reconnect_to_initial_nodes blocking for {}ms.",
                completed,
                MIN_COMMANDS_WITH_FIX,
                WINDOW_MS,
                CONNECTION_TIMEOUT_MS,
            );
        });
    }

    /// `INFO SERVER` with partial results.
    fn partial_info() -> redis::Cmd {
        let mut cmd = redis::cmd("INFO");
        cmd.arg("SERVER").set_allow_partial_results(true);
        cmd
    }

    /// The entries of a multi-node reply, keyed by node address.
    fn node_entries(value: Value) -> HashMap<String, Value> {
        let Value::Map(entries) = value else {
            panic!("expected a map, got {value:?}");
        };
        entries
            .into_iter()
            .map(|(address, value)| (redis::from_owned_redis_value(address).unwrap(), value))
            .collect()
    }

    fn is_client_timeout(value: &Value) -> bool {
        matches!(value, Value::ServerError(error) if error.err_code() == redis::TIMEOUT_ERROR_CODE)
    }

    /// A second client, so its commands are not queued behind the client under test.
    async fn second_client(cluster: Option<&RedisCluster>) -> Client {
        create_cluster_client(
            cluster,
            TestConfiguration {
                shared_server: false,
                ..Default::default()
            },
        )
        .await
    }

    /// The route to the node at `address`.
    fn node_route(address: &str) -> RoutingInfo {
        let (host, port) = address.rsplit_once(':').unwrap();
        RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
            host: host.to_string(),
            port: port.parse().unwrap(),
        })
    }

    /// Pauses every client of the node at `address` for 3 s and returns its route.
    async fn pause_node(pauser: &mut Client, address: &str) -> RoutingInfo {
        let route = node_route(address);
        let mut pause = redis::cmd("CLIENT");
        pause.arg("PAUSE").arg(3000).arg("ALL");
        pauser
            .send_command(&mut pause, Some(route.clone()))
            .await
            .unwrap();
        route
    }

    /// Pauses writes on every primary for 1 s.
    async fn pause_writes(mut pauser: Client) {
        let mut pause = redis::cmd("CLIENT");
        pause.arg("PAUSE").arg(1000).arg("WRITE");
        let all_primaries = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
        pauser
            .send_command(&mut pause, Some(all_primaries))
            .await
            .unwrap();
    }

    /// Waits for the `CLIENT PAUSE` on each route to end (`CLIENT UNPAUSE` would
    /// wait for it too).
    async fn wait_for_pauses_to_end(pauser: &mut Client, routes: &[RoutingInfo]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        for route in routes {
            while pauser
                .send_command(&mut redis::cmd("PING"), Some(route.clone()))
                .await
                .is_err()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{route:?} did not recover"
                );
            }
        }
    }

    /// Log lines written on this thread, to read the timeout watchdog's diagnosis.
    #[derive(Clone, Default)]
    struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogCapture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogCapture {
        /// Captures this thread's warnings until the guard drops. The client's
        /// tasks run on this thread too, under `block_on_all`.
        fn start() -> (Self, tracing::subscriber::DefaultGuard) {
            let capture = Self::default();
            let writer = capture.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish();
            (capture, tracing::subscriber::set_default(subscriber))
        }

        /// The watchdog's first line for a timed out `command` that `accept`
        /// takes, if one was logged.
        fn watchdog_line(&self, command: &str, accept: impl Fn(&str) -> bool) -> Option<String> {
            let needle = format!("Timeout: cmd={command} ");
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .lines()
                .find(|line| line.contains(&needle) && accept(line))
                .map(str::to_owned)
        }
    }

    /// Sends `cmd` after `stall` until the watchdog logs one of its timeouts that
    /// `accept` takes; the log keeps one line per 2 s, so an earlier line can hide
    /// a timeout. A send can also fail another way first, as when a killed node
    /// drops the request.
    async fn timeout_diagnosis<F: std::future::Future<Output = ()>>(
        client: &mut Client,
        capture: &LogCapture,
        name: &str,
        accept: impl Fn(&str) -> bool,
        cmd: impl Fn() -> redis::Cmd,
        mut stall: impl FnMut() -> F,
    ) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            stall().await;
            let result = client.send_command(&mut cmd(), None).await;
            if let Some(line) = capture.watchdog_line(name, &accept) {
                return line;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no watchdog line for {name}, last result {result:?}"
            );
        }
    }

    /// A cluster command the server holds is diagnosed as sent and the server as
    /// unresponsive. A multi-slot command is sent as one part per slot. The
    /// connection's response timer has the same duration as the watchdog and can
    /// fire first; the command still reads sent while its error goes back.
    #[rstest]
    // On macOS the watchdog thread wakes a few ms late, so the connection's
    // response timer always ends a single-node command first and the watchdog
    // logs no line. The multi-slot case goes through the event loop and runs there.
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS: the watchdog thread wakes late, so the response timer always fires first"
    )]
    #[case::single_slot(&["{k}1"])]
    #[case::multi_slot(&["a", "b", "c", "d", "e", "f"])]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_timeout_diagnosis_of_a_held_command(#[case] keys: &[&str]) {
        block_on_all(async {
            let (capture, _guard) = LogCapture::start();
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                shared_server: false,
                request_timeout: Some(300),
                ..Default::default()
            })
            .await;
            let pauser = second_client(test_basics.cluster.as_ref()).await;
            let mut mset = redis::cmd("MSET");
            for key in keys {
                mset.arg(*key).arg("value");
            }
            let any_line = |_: &str| true;
            let line = timeout_diagnosis(
                &mut test_basics.client,
                &capture,
                "MSET",
                any_line,
                || mset.clone(),
                || pause_writes(pauser.clone()),
            )
            .await;
            assert!(
                line.contains("cause=ServerUnresponsive") && line.contains("phase=Sent"),
                "{line}"
            );
        });
    }

    /// A command whose primary was killed keeps failing and waiting for its next
    /// retry, past the request timeout: it is diagnosed as waiting to retry, not
    /// as queued behind client backpressure. It is a single-key command because a
    /// multi-slot command is not retried as a whole: its parts retry on their own,
    /// so it reads sent.
    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_timeout_diagnosis_of_a_command_waiting_to_retry() {
        block_on_all(async {
            let (capture, _guard) = LogCapture::start();
            let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
            let mut client = create_cluster_client(
                Some(&cluster),
                TestConfiguration {
                    request_timeout: Some(500),
                    ..Default::default()
                },
            )
            .await;
            let key = "key0";
            // Kill the primary of the key's slot; it has no replica.
            let mut info = redis::cmd("INFO");
            info.arg("SERVER");
            let route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                redis::cluster_topology::get_slot(key.as_bytes()),
                SlotAddr::Master,
            )));
            let info: String = redis::from_owned_redis_value(
                client.send_command(&mut info, Some(route)).await.unwrap(),
            )
            .unwrap();
            let pid = info
                .lines()
                .find_map(|line| line.strip_prefix("process_id:"))
                .unwrap()
                .trim()
                .to_owned();
            assert!(
                std::process::Command::new("kill")
                    .args(["-9", &pid])
                    .status()
                    .unwrap()
                    .success()
            );
            let get = || {
                let mut cmd = redis::cmd("GET");
                cmd.arg(key);
                cmd
            };
            let retried = |line: &str| line.contains(" retries=");
            let line =
                timeout_diagnosis(&mut client, &capture, "GET", retried, get, || async {}).await;
            assert!(
                line.contains("cause=WaitingToRetry") && line.contains("phase=Queued"),
                "{line}"
            );
        });
    }

    /// With `unresponsive_node_threshold_ms` set, a replica that holds its reads with
    /// its connection open leaves the read rotation after one read times out on it,
    /// and rejoins once it answers.
    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_read_rotation_skips_a_node_that_stopped_answering() {
        block_on_all(async {
            let default_timeout = glide_core::client::DEFAULT_RESPONSE_TIMEOUT.as_millis() as u32;
            let cluster = RedisCluster::new(false, &None, Some(3), Some(1));
            let config = |read_from| TestConfiguration {
                shared_server: false,
                read_from: Some(read_from),
                request_timeout: Some(default_timeout),
                unresponsive_node_threshold_ms: Some(default_timeout),
                ..Default::default()
            };
            let mut client =
                create_cluster_client(Some(&cluster), config(ReadFrom::AllNodes)).await;
            // Its replica route always reaches the replica.
            let mut pauser = create_cluster_client(
                Some(&cluster),
                TestConfiguration {
                    request_timeout: None,
                    unresponsive_node_threshold_ms: None,
                    ..config(ReadFrom::PreferReplica)
                },
            )
            .await;
            let key = "key";
            let replica = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                redis::cluster_topology::get_slot(key.as_bytes()),
                SlotAddr::ReplicaRequired,
            )));
            let mut set = redis::cmd("SET");
            set.arg(key).arg("value");
            client.send_command(&mut set, None).await.unwrap();
            let mut wait = redis::cmd("WAIT");
            wait.arg(1).arg(2000);
            client.send_command(&mut wait, None).await.unwrap();
            // Serial reads: (answered, timed out).
            let read = |client: &mut Client, count: u32| {
                let mut client = client.clone();
                async move {
                    let mut outcome = (0, 0);
                    for _ in 0..count {
                        match send_get(&mut client, key).await {
                            Ok(_) => outcome.0 += 1,
                            Err(error) if error.is_timeout() => outcome.1 += 1,
                            Err(error) => panic!("{error}"),
                        }
                    }
                    outcome
                }
            };

            let mut pause = redis::cmd("CLIENT");
            pause.arg("PAUSE").arg(3000).arg("ALL");
            pauser
                .send_command(&mut pause, Some(replica.clone()))
                .await
                .unwrap();
            let (answered, timed_out) = read(&mut client, 20).await;
            assert!(timed_out <= 1, "{timed_out} of 20 reads timed out");
            assert_eq!(answered + timed_out, 20);

            wait_for_pauses_to_end(&mut pauser, std::slice::from_ref(&replica)).await;
            let mut reset = redis::cmd("CONFIG");
            reset.arg("RESETSTAT");
            pauser
                .send_command(&mut reset, Some(replica.clone()))
                .await
                .unwrap();
            assert_eq!(read(&mut client, 20).await, (20, 0));
            let mut info = redis::cmd("INFO");
            info.arg("commandstats");
            let info: String = redis::from_owned_redis_value(
                pauser.send_command(&mut info, Some(replica)).await.unwrap(),
            )
            .unwrap();
            let replica_reads: u32 = info
                .lines()
                .find_map(|line| line.strip_prefix("cmdstat_get:calls="))
                .and_then(|calls| calls.split(',').next()?.parse().ok())
                .unwrap_or(0);
            assert!(
                replica_reads >= 5,
                "the replica got {replica_reads} of 20 reads"
            );
        });
    }

    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_partial_results_keep_replies_when_a_primary_is_slow() {
        block_on_all(async {
            const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: false,
                request_timeout: Some(REQUEST_TIMEOUT.as_millis() as u32),
                ..Default::default()
            })
            .await;
            let mut pauser = second_client(test_basics.cluster.as_ref()).await;
            let client = &mut test_basics.client;

            let healthy = node_entries(
                client
                    .send_command(&mut partial_info(), None)
                    .await
                    .unwrap(),
            );
            assert_eq!(healthy.len(), 3);
            assert!(
                healthy
                    .values()
                    .all(|v| !matches!(v, Value::ServerError(_)))
            );

            let slow = healthy.keys().min().unwrap();
            let route = pause_node(&mut pauser, slow).await;

            let start = std::time::Instant::now();
            let result = node_entries(
                client
                    .send_command(&mut partial_info(), None)
                    .await
                    .unwrap(),
            );
            assert!(start.elapsed() < REQUEST_TIMEOUT, "{:?}", start.elapsed());
            assert_eq!(result.len(), 3);
            assert!(is_client_timeout(&result[slow]), "{result:?}");
            assert!(
                result
                    .iter()
                    .all(|(address, v)| address == slow || !matches!(v, Value::ServerError(_))),
                "{result:?}"
            );

            wait_for_pauses_to_end(&mut pauser, &[route]).await;
        });
    }

    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_partial_results_with_no_node_answering_open_the_circuit_breaker() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut request: glide_core::client::ConnectionRequest = create_connection_request(
                &cluster.get_server_addresses(),
                &TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    request_timeout: Some(500),
                    ..Default::default()
                },
            )
            .into();
            // One counted error in two requests opens it.
            request.client_circuit_breaker = Some(glide_core::client::ClientCircuitBreakerConfig {
                window_size_ms: 60_000,
                failure_rate_threshold: 0.5,
                min_errors: 1,
                open_timeout_ms: 60_000,
                count_timeouts: true,
                consecutive_successes: 1,
            });
            let mut client = Client::new(request, None).await.unwrap();
            let mut pauser = second_client(Some(&cluster)).await;
            let healthy = node_entries(
                client
                    .send_command(&mut partial_info(), None)
                    .await
                    .unwrap(),
            );
            let mut routes = Vec::new();
            for address in healthy.keys() {
                routes.push(pause_node(&mut pauser, address).await);
            }

            let entries = node_entries(
                client
                    .send_command(&mut partial_info(), None)
                    .await
                    .unwrap(),
            );
            assert_eq!(entries.len(), routes.len());
            assert!(entries.values().all(is_client_timeout), "{entries:?}");
            assert!(
                !client.is_circuit_breaker_healthy(),
                "a result in which no node answered must count as the plain timeout"
            );

            wait_for_pauses_to_end(&mut pauser, &routes).await;
        });
    }

    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_partial_results_rejected_hello_keeps_the_stored_credentials() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: false,
                request_timeout: Some(1000),
                ..Default::default()
            })
            .await;
            let mut killer = second_client(test_basics.cluster.as_ref()).await;
            let all_nodes = |name: &[u8]| {
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    redis::cluster_routing::ResponsePolicy::for_command(name),
                ))
            };

            let mut hello = redis::cmd("HELLO");
            hello.arg("3").arg("AUTH").arg("nosuchuser").arg("badpass");
            hello.set_allow_partial_results(true);
            let rejected = test_basics
                .client
                .send_command(&mut hello, Some(all_nodes(b"HELLO")))
                .await;
            assert!(
                matches!(&rejected, Ok(Value::Map(entries))
                    if entries.iter().all(|(_, v)| matches!(v, Value::ServerError(_)))),
                "{rejected:?}"
            );

            // Drop every connection of the client under test, as a network blip
            // or a failover would; it reconnects with its stored credentials.
            let mut kill = redis::cmd("CLIENT");
            kill.arg("KILL")
                .arg("USER")
                .arg("default")
                .arg("SKIPME")
                .arg("yes");
            killer
                .send_command(&mut kill, Some(all_nodes(b"CLIENT KILL")))
                .await
                .unwrap();

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut set = redis::cmd("SET");
            set.arg("partial-hello-key").arg("v");
            while let Err(error) = test_basics.client.send_command(&mut set, None).await {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the client never reconnected: {error:?}"
                );
            }
        });
    }

    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_partial_results_blocking_command_timeout_makes_the_borrow_unresettable() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: false,
                ..Default::default()
            })
            .await;
            let mut pauser = second_client(test_basics.cluster.as_ref()).await;
            let client = &mut test_basics.client;
            let all_primaries = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
            let healthy = client
                .send_command(&mut redis::cmd("PING"), Some(all_primaries.clone()))
                .await
                .unwrap();
            let route = pause_node(&mut pauser, node_entries(healthy).keys().next().unwrap()).await;

            // WAIT blocks for up to 100 ms; the paused primary never answers in time.
            let mut wait = redis::cmd("WAIT");
            wait.arg(0).arg(100).set_allow_partial_results(true);
            let result = client.send_command(&mut wait, Some(all_primaries)).await;
            assert!(
                node_entries(result.unwrap())
                    .values()
                    .any(is_client_timeout),
                "the paused primary must time out"
            );
            assert!(client.reset_connection_state(0).await.is_err());

            wait_for_pauses_to_end(&mut pauser, &[route]).await;
        });
    }

    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_partial_results_blocking_command_connection_error_makes_the_borrow_unresettable() {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: false,
                ..Default::default()
            })
            .await;
            let mut killer = second_client(test_basics.cluster.as_ref()).await;
            let client = &mut test_basics.client;
            let all_primaries = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
            let healthy = client
                .send_command(&mut redis::cmd("PING"), Some(all_primaries.clone()))
                .await
                .unwrap();
            let victim = node_entries(healthy).into_keys().next().unwrap();
            let victim_route = node_route(&victim);

            // WAIT blocks for 1 s, since no primary has that many replicas.
            let mut wait = redis::cmd("WAIT");
            wait.arg(100).arg(1000).set_allow_partial_results(true);
            // Close the victim's connection while it holds the WAIT.
            let kill_waiting_connection = async {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let mut list = redis::cmd("CLIENT");
                    list.arg("LIST").arg("TYPE").arg("normal");
                    let clients: String = redis::from_owned_redis_value(
                        killer
                            .send_command(&mut list, Some(victim_route.clone()))
                            .await
                            .unwrap(),
                    )
                    .unwrap();
                    if let Some(id) = clients
                        .lines()
                        .find(|line| line.contains("cmd=wait"))
                        .and_then(|line| line.split(' ').find_map(|f| f.strip_prefix("id=")))
                    {
                        let mut kill = redis::cmd("CLIENT");
                        kill.arg("KILL").arg("ID").arg(id);
                        killer
                            .send_command(&mut kill, Some(victim_route.clone()))
                            .await
                            .unwrap();
                        return;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the WAIT never reached {victim}"
                    );
                }
            };
            let (result, ()) = tokio::join!(
                client.send_command(&mut wait, Some(all_primaries)),
                kill_waiting_connection
            );
            let entries = node_entries(result.unwrap());
            assert!(
                matches!(&entries[&victim], Value::ServerError(_))
                    && !is_client_timeout(&entries[&victim]),
                "{entries:?}"
            );
            assert!(client.reset_connection_state(0).await.is_err());
        });
    }

    /// Without a bound, the scan never settles and rstest kills the test at its own limit.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_scan_is_bounded_by_request_timeout() {
        const REQUEST_TIMEOUT_MS: u32 = 500;

        block_on_all(async move {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                request_timeout: Some(REQUEST_TIMEOUT_MS),
                shared_server: false,
                ..Default::default()
            })
            .await;

            block_all_primaries(&mut test_basics.client).await;

            let cursor = redis::ScanStateRC::new();
            let args = redis::ClusterScanArgs::builder().build();

            let started = std::time::Instant::now();
            let result = test_basics.client.cluster_scan(&cursor, args).await;
            let elapsed = started.elapsed();

            let err = result.expect_err("cluster_scan should fail while every primary is blocked");
            assert!(err.is_timeout(), "expected a timeout error, got: {err}");
            assert!(
                elapsed < std::time::Duration::from_millis(REQUEST_TIMEOUT_MS as u64) * 4,
                "cluster_scan took {elapsed:?}, which is not bounded by the \
                 {REQUEST_TIMEOUT_MS}ms request timeout",
            );
        });
    }

    /// Returns once the script has timed out, so every primary is running it. The
    /// script keeps running until a `SCRIPT KILL` arrives on another connection.
    async fn block_all_primaries(client: &mut Client) {
        let mut cmd = redis::cmd("EVAL");
        cmd.arg("while (true) do redis.call('ping') end").arg("0");
        let err = client
            .send_command(
                &mut cmd,
                Some(RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    None,
                ))),
            )
            .await
            .expect_err("the script never returns");
        assert!(
            err.is_timeout(),
            "expected the script to time out, got: {err}"
        );
    }

    async fn scan_page(
        client: &mut Client,
        cursor: &redis::ScanStateRC,
        keys: &mut std::collections::HashSet<String>,
    ) -> redis::RedisResult<Option<redis::ScanStateRC>> {
        let args = redis::ClusterScanArgs::builder().with_count(10).build();
        let Value::Array(reply) = client.cluster_scan(cursor, args).await? else {
            panic!("cluster_scan reply is not an array");
        };
        let [Value::BulkString(id), Value::Array(page)] = reply.as_slice() else {
            panic!("unexpected cluster_scan reply: {reply:?}");
        };
        for key in page {
            let Value::BulkString(key) = key else {
                panic!("unexpected key: {key:?}");
            };
            keys.insert(String::from_utf8(key.to_vec()).unwrap());
        }
        let id = String::from_utf8(id.to_vec()).unwrap();
        if id == glide_core::client::FINISHED_SCAN_CURSOR {
            return Ok(None);
        }
        glide_core::cluster_scan_container::get_cluster_scan_cursor(id).map(Some)
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_scan_resumes_from_cursor_after_timeout() {
        const REQUEST_TIMEOUT_MS: u32 = 500;
        const KEY_COUNT: usize = 1000;

        block_on_all(async move {
            let config = TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                request_timeout: Some(REQUEST_TIMEOUT_MS),
                shared_server: false,
                ..Default::default()
            };
            let test_basics = setup_test_basics_internal(config.clone()).await;
            let mut client = test_basics.client;
            // Connect before blocking: a busy server completes no handshake, and it answers
            // `SCRIPT KILL` only after `busy-reply-threshold` (5 s), hence the 10 s timeout.
            let addresses = test_basics.cluster.as_ref().unwrap().get_server_addresses();
            let kill_config = TestConfiguration {
                request_timeout: Some(10_000),
                ..config
            };
            let mut kill_client = Client::new(
                create_connection_request(&addresses, &kill_config).into(),
                None,
            )
            .await
            .unwrap();

            let seeded: std::collections::HashSet<String> =
                (0..KEY_COUNT).map(|i| format!("key:{i}")).collect();
            for key in &seeded {
                client
                    .send_command(redis::cmd("SET").arg(key).arg("v"), None)
                    .await
                    .unwrap();
            }

            let mut seen = std::collections::HashSet::new();
            let first = redis::ScanStateRC::new();
            let cursor = scan_page(&mut client, &first, &mut seen)
                .await
                .unwrap()
                .expect("scan finished after one page");

            block_all_primaries(&mut client).await;
            let err = scan_page(&mut client, &cursor, &mut seen)
                .await
                .expect_err("cluster_scan should fail while every primary is blocked");
            assert!(err.is_timeout(), "expected a timeout error, got: {err}");

            kill_client
                .send_command(
                    &mut redis::cmd("SCRIPT").arg("KILL").clone(),
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllMasters,
                        None,
                    ))),
                )
                .await
                .unwrap();

            let mut next = Some(cursor);
            while let Some(cursor) = next {
                next = scan_page(&mut client, &cursor, &mut seen).await.unwrap();
            }
            let missing: Vec<_> = seeded.difference(&seen).collect();
            assert!(
                missing.is_empty(),
                "keys lost across the timeout: {missing:?}"
            );
        });
    }

    /// Number of connections on `addr` whose `CLIENT LIST` name is one of `names`.
    #[cfg(unix)]
    async fn count_named_connections(addr: &redis::ConnectionAddr, names: &[&str]) -> usize {
        let client = redis::Client::open(redis::ConnectionInfo {
            addr: addr.clone(),
            redis: RedisConnectionInfo {
                protocol: redis::ProtocolVersion::RESP2,
                ..Default::default()
            },
        })
        .unwrap();
        let mut conn = client
            .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
            .await
            .unwrap();
        let list: String = redis::cmd("CLIENT")
            .arg("LIST")
            .query_async(&mut conn)
            .await
            .unwrap();
        list.lines()
            .filter(|line| {
                line.split(' ')
                    .any(|field| names.iter().any(|name| field == format!("name={name}")))
            })
            .count()
    }

    // Unix only: it kills a node with `kill -9`.
    #[cfg(unix)]
    #[rstest]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_close_releases_connections_while_reconnecting_a_dead_node() {
        // Dropping the client while it retries a node that went away must still close its
        // connections to the nodes that are up. The retry loop never ends on its own while
        // the node stays down, so it must not keep the client's connections alive.
        block_on_all(async {
            const CLIENT_NAME: &str = "close-while-reconnecting";
            let names = [
                CLIENT_NAME,
                redis::cluster_async::testing::MANAGEMENT_CONN_NAME,
            ];

            let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
            let addresses = cluster.get_server_addresses();
            let pids = cluster.all_server_pids();
            let mut client = create_cluster_client(
                Some(&cluster),
                TestConfiguration {
                    client_name: Some(CLIENT_NAME.to_string()),
                    ..Default::default()
                },
            )
            .await;

            let mut ping = redis::cmd("PING");
            client
                .send_command(
                    &mut ping,
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllMasters,
                        None,
                    ))),
                )
                .await
                .unwrap();
            for addr in &addresses {
                assert!(count_named_connections(addr, &names).await > 0);
            }

            // Kill one primary and send it a command, so the client starts reconnecting to it.
            let (dead_addr, alive_addrs) = addresses.split_first().unwrap();
            std::process::Command::new("kill")
                .args(["-9", &pids[0].to_string()])
                .output()
                .unwrap();
            let (host, port) = match dead_addr {
                redis::ConnectionAddr::Tcp(host, port) => (host.clone(), *port),
                other => panic!("unexpected address {other:?}"),
            };
            let mut ping = redis::cmd("PING");
            let result = client
                .send_command(
                    &mut ping,
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                        host,
                        port,
                    })),
                )
                .await;
            assert!(result.is_err(), "PING to the killed node: {result:?}");
            tokio::time::sleep(Duration::from_millis(500)).await;

            drop(client);

            for addr in alive_addrs {
                let closed = tokio::time::timeout(Duration::from_secs(5), async {
                    while count_named_connections(addr, &names).await > 0 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await;
                assert!(
                    closed.is_ok(),
                    "the dropped client still has {} connections on {addr:?}",
                    count_named_connections(addr, &names).await
                );
            }
        });
    }

    async fn command_calls_by_role(client: &mut Client, command: &str) -> (usize, usize) {
        let mut info = redis::cmd("INFO");
        info.arg("COMMANDSTATS").arg("REPLICATION");
        let response = client
            .send_command(
                &mut info,
                Some(RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    None,
                ))),
            )
            .await
            .unwrap();
        let nodes: HashMap<String, String> = redis::from_owned_redis_value(response).unwrap();
        let prefix = format!("cmdstat_{}:calls=", command.to_ascii_lowercase());
        let (mut primary, mut replica) = (0, 0);
        for (node, details) in nodes {
            let calls = details
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .map_or(0, |stats| {
                    stats
                        .split(',')
                        .next()
                        .unwrap()
                        .parse::<usize>()
                        .expect("invalid command call count")
                });
            match count_primary_or_replica(&details) {
                (1, 0) => primary += calls,
                (0, 1) => replica += calls,
                _ => panic!("Unknown node role in INFO response from {node}"),
            }
        }
        (primary, replica)
    }

    #[rstest]
    #[case::httl("HTTL")]
    #[case::hpttl("HPTTL")]
    #[case::hexpiretime("HEXPIRETIME")]
    #[case::hpexpiretime("HPEXPIRETIME")]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_hash_ttl_commands_routed_to_replica(#[case] cmd_name: &str) {
        block_on_all(async {
            let mut test_basics = setup_test_basics_internal(TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                shared_server: true,
                read_from: Some(ReadFrom::PreferReplica),
                ..Default::default()
            })
            .await;

            if !version_greater_or_equal(&mut test_basics.client, "9.0.0").await {
                println!("Skipping: {cmd_name} requires Valkey 9.0+");
                return;
            }

            let key = format!("hash_ttl_test_key_{}", generate_random_string(5));
            let mut hset = redis::cmd("HSET");
            hset.arg(&key).arg("f1").arg("v1");
            test_basics
                .client
                .send_command(&mut hset, None)
                .await
                .unwrap();

            let mut hexpire = redis::cmd("HEXPIRE");
            hexpire.arg(&key).arg(3600).arg("FIELDS").arg(1).arg("f1");
            test_basics
                .client
                .send_command(&mut hexpire, None)
                .await
                .unwrap();

            let (prim_before, repl_before) =
                command_calls_by_role(&mut test_basics.client, cmd_name).await;

            let mut test_cmd = redis::cmd(cmd_name);
            test_cmd.arg(&key).arg("FIELDS").arg(1).arg("f1");
            test_basics
                .client
                .send_command(&mut test_cmd, None)
                .await
                .unwrap();

            let (prim_after, repl_after) =
                command_calls_by_role(&mut test_basics.client, cmd_name).await;

            assert_eq!(
                prim_after, prim_before,
                "{cmd_name} should not be served by primary"
            );
            assert!(
                repl_after > repl_before,
                "{cmd_name} must be served by replica"
            );
        });
    }
}
