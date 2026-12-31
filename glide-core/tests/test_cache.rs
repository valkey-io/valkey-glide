// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

pub(crate) mod test_cache {

    use super::*;
    use glide_core::connection_request::ClientSideCache;
    use glide_core::connection_request::EvictionPolicy;
    use glide_core::connection_request::ProtocolVersion;
    use redis::cache::glide_cache::CachedKeyType;
    use redis::cluster_routing::{Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr};
    use redis::{Value, cluster_topology::get_slot};
    use rstest::rstest;
    use utilities::cluster::*;
    use utilities::*;

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_basic_cache_hit_with_metrics(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache".to_string().into(),
                        max_cache_kb: 1,
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Reset command stats for a clean slate
            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // Set a key
            let mut set_cmd = redis::Cmd::new();
            set_cmd
                .arg("SET")
                .arg("cache_test_key")
                .arg("cache_test_value");
            let set_result = test_basics.client.send_command(&mut set_cmd, None).await;
            assert!(set_result.is_ok());

            // First GET - should hit the server (cache miss)
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("cache_test_key");
            let get_result = test_basics.client.send_command(&mut get_cmd, None).await;
            assert!(get_result.is_ok());
            assert_eq!(
                get_result.unwrap(),
                Value::BulkString(b"cache_test_value".to_vec().into())
            );

            // Entry count should be 1
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(1));

            // Second GET - should come from cache, NOT hit server
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("cache_test_key");
            let get_result = test_basics.client.send_command(&mut get_cmd, None).await;
            assert!(get_result.is_ok());
            assert_eq!(
                get_result.unwrap(),
                Value::BulkString(b"cache_test_value".to_vec().into())
            );

            // Third GET - should also come from cache
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("cache_test_key");
            let get_result = test_basics.client.send_command(&mut get_cmd, None).await;
            assert!(get_result.is_ok());
            assert_eq!(
                get_result.unwrap(),
                Value::BulkString(b"cache_test_value".to_vec().into())
            );

            // Verify only 1 GET hit the server
            assert_command_count(&mut test_basics.client, "GET", 1, use_cluster).await;

            // Verify metrics
            let hit_rate = test_basics.client.cache_hit_rate().unwrap();
            let miss_rate = test_basics.client.cache_miss_rate().unwrap();

            let hit_rate = match hit_rate {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double, got {:?}", hit_rate),
            };
            let miss_rate = match miss_rate {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double, got {:?}", miss_rate),
            };

            // 1 miss + 2 hits = 3 total
            assert_eq!(hit_rate, 2.0 / 3.0, "Expected 66.67% hit rate");
            assert_eq!(miss_rate, 1.0 / 3.0, "Expected 33.33% miss rate");
            assert!(
                (hit_rate + miss_rate - 1.0).abs() < 0.0001,
                "Rates should sum to 1.0"
            );

            let total_lookups = test_basics.client.cache_total_lookups().unwrap();
            assert_eq!(total_lookups, Value::Int(3), "Expected 3 total lookups");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_mget_cache_uses_hits_and_fetches_only_misses(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: format!("test_cache_mget_{use_cluster}").into(),
                        max_cache_kb: 1,
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let keys = [
                "{mget-cache}first",
                "{mget-cache}second",
                "{mget-cache}third",
                "{mget-cache}fourth",
            ];
            for (key, value) in
                keys.iter()
                    .zip(["first value", "second value", "third value", "fourth value"])
            {
                let mut set_cmd = redis::Cmd::new();
                set_cmd.arg("SET").arg(key).arg(value);
                test_basics
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();
            }

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();

            let mut mget_cmd = redis::Cmd::new();
            mget_cmd.arg("MGET").arg(keys[0]).arg(keys[1]);
            let result = test_basics
                .client
                .send_command(&mut mget_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::BulkString(b"first value".to_vec().into()),
                    Value::BulkString(b"second value".to_vec().into()),
                ])
            );
            assert_command_count(&mut test_basics.client, "MGET", 1, use_cluster).await;

            let mut cached_mget_cmd = redis::Cmd::new();
            cached_mget_cmd.arg("MGET").arg(keys[0]).arg(keys[1]);
            let result = test_basics
                .client
                .send_command(&mut cached_mget_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::BulkString(b"first value".to_vec().into()),
                    Value::BulkString(b"second value".to_vec().into()),
                ])
            );
            assert_command_count(&mut test_basics.client, "MGET", 1, use_cluster).await;

            let mut mixed_mget_cmd = redis::Cmd::new();
            mixed_mget_cmd
                .arg("MGET")
                .arg(keys[0])
                .arg(keys[2])
                .arg(keys[0]);
            let result = test_basics
                .client
                .send_command(&mut mixed_mget_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::BulkString(b"first value".to_vec().into()),
                    Value::BulkString(b"third value".to_vec().into()),
                    Value::BulkString(b"first value".to_vec().into()),
                ])
            );
            assert_command_count(&mut test_basics.client, "MGET", 2, use_cluster).await;

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg(keys[2]);
            let result = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::BulkString(b"third value".to_vec().into()));
            assert_command_count(&mut test_basics.client, "GET", 0, use_cluster).await;

            let mut uncached_get_cmd = redis::Cmd::new();
            uncached_get_cmd.arg("GET").arg(keys[3]);
            let result = test_basics
                .client
                .send_command(&mut uncached_get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::BulkString(b"fourth value".to_vec().into()));
            assert_command_count(&mut test_basics.client, "GET", 1, use_cluster).await;

            let mut get_warmed_mget_cmd = redis::Cmd::new();
            get_warmed_mget_cmd.arg("MGET").arg(keys[3]).arg(keys[0]);
            let result = test_basics
                .client
                .send_command(&mut get_warmed_mget_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::BulkString(b"fourth value".to_vec().into()),
                    Value::BulkString(b"first value".to_vec().into()),
                ])
            );
            assert_command_count(&mut test_basics.client, "MGET", 2, use_cluster).await;

            let hit_rate = match test_basics.client.cache_hit_rate().unwrap() {
                Value::Double(rate) => rate,
                value => panic!("Expected Value::Double, got {value:?}"),
            };
            assert_eq!(hit_rate, 7.0 / 11.0);
            assert_eq!(
                test_basics.client.cache_total_lookups().unwrap(),
                Value::Int(11)
            );
        });
    }

    /// Verify that MGET caching preserves the response order when cluster routing
    /// splits the request into commands for different shards.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_mget_cache_multi_slot_cluster() {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                true,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache_mget_multi_slot".into(),
                        max_cache_kb: 1,
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // These tags map to the low, middle, and high slot ranges of the
            // shared three-primary test cluster.
            let keys = [
                "{user1000}mget-cache-low",
                "{foo}mget-cache-high",
                "{zap}mget-cache-middle",
            ];
            assert_eq!(get_slot(keys[0].as_bytes()), 3443);
            assert_eq!(get_slot(keys[1].as_bytes()), 12182);
            assert_eq!(get_slot(keys[2].as_bytes()), 6469);

            for (key, value) in keys.iter().zip(["low value", "high value", "middle value"]) {
                let mut set_cmd = redis::cmd("SET");
                set_cmd.arg(key).arg(value);
                test_basics
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();
            }

            let mut reset_cmd = redis::cmd("CONFIG");
            reset_cmd.arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();

            let expected_initial = Value::Array(vec![
                Value::BulkString(b"low value".to_vec().into()),
                Value::BulkString(b"high value".to_vec().into()),
            ]);
            let mut initial_mget = redis::cmd("MGET");
            initial_mget.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                test_basics
                    .client
                    .send_command(&mut initial_mget, None)
                    .await
                    .unwrap(),
                expected_initial
            );
            assert_command_count(&mut test_basics.client, "MGET", 2, true).await;

            let mut cached_mget = redis::cmd("MGET");
            cached_mget.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                test_basics
                    .client
                    .send_command(&mut cached_mget, None)
                    .await
                    .unwrap(),
                expected_initial
            );
            assert_command_count(&mut test_basics.client, "MGET", 2, true).await;

            let mut partially_cached_mget = redis::cmd("MGET");
            partially_cached_mget.arg(keys[0]).arg(keys[2]).arg(keys[1]);
            assert_eq!(
                test_basics
                    .client
                    .send_command(&mut partially_cached_mget, None)
                    .await
                    .unwrap(),
                Value::Array(vec![
                    Value::BulkString(b"low value".to_vec().into()),
                    Value::BulkString(b"middle value".to_vec().into()),
                    Value::BulkString(b"high value".to_vec().into()),
                ])
            );
            assert_command_count(&mut test_basics.client, "MGET", 3, true).await;

            assert_eq!(
                test_basics.client.cache_total_lookups().unwrap(),
                Value::Int(7)
            );
            assert_eq!(
                test_basics.client.cache_hit_rate().unwrap(),
                Value::Double(4.0 / 7.0)
            );
        });
    }

    /// Verify that server-assisted invalidation refetches only the changed MGET key across shards.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_mget_cache_multi_slot_invalidation() {
        block_on_all(async {
            let mut cached_client = setup_test_basics(
                true,
                TestConfiguration {
                    shared_server: true,
                    protocol: ProtocolVersion::RESP3,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "server_assisted_mget_multi_slot".into(),
                        max_cache_kb: 1024,
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        server_assisted: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let mut writer = setup_test_basics(
                true,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let keys = [
                "{user1000}server-assisted-mget-low",
                "{foo}server-assisted-mget-high",
            ];
            assert_eq!(get_slot(keys[0].as_bytes()), 3443);
            assert_eq!(get_slot(keys[1].as_bytes()), 12182);

            for (key, value) in keys.iter().zip(["low value", "high value"]) {
                let mut set_cmd = redis::cmd("SET");
                set_cmd.arg(key).arg(value);
                writer
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();
            }

            let mut reset_cmd = redis::cmd("CONFIG");
            reset_cmd.arg("RESETSTAT");
            cached_client
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();

            let expected_initial = Value::Array(vec![
                Value::BulkString(b"low value".to_vec().into()),
                Value::BulkString(b"high value".to_vec().into()),
            ]);
            let mut initial_mget = redis::cmd("MGET");
            initial_mget.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                cached_client
                    .client
                    .send_command(&mut initial_mget, None)
                    .await
                    .unwrap(),
                expected_initial
            );
            assert_command_count(&mut cached_client.client, "MGET", 2, true).await;

            let mut cached_mget = redis::cmd("MGET");
            cached_mget.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                cached_client
                    .client
                    .send_command(&mut cached_mget, None)
                    .await
                    .unwrap(),
                expected_initial
            );
            assert_command_count(&mut cached_client.client, "MGET", 2, true).await;

            let mut update_cmd = redis::cmd("SET");
            update_cmd.arg(keys[0]).arg("updated low value");
            writer
                .client
                .send_command(&mut update_cmd, None)
                .await
                .unwrap();

            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if cached_client.client.cache_entry_count().unwrap() == Value::Int(1) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("server-assisted invalidation must remove only the changed key");

            let mut refreshed_mget = redis::cmd("MGET");
            refreshed_mget.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                cached_client
                    .client
                    .send_command(&mut refreshed_mget, None)
                    .await
                    .unwrap(),
                Value::Array(vec![
                    Value::BulkString(b"updated low value".to_vec().into()),
                    Value::BulkString(b"high value".to_vec().into()),
                ])
            );
            assert_command_count(&mut cached_client.client, "MGET", 3, true).await;
        });
    }

    /// Test that server-assisted invalidation removes only the changed MGET key.
    /// The final MGET must fetch the invalidated key and merge it with the cached key.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_mget_cache_invalidation(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut cached_client = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    protocol: ProtocolVersion::RESP3,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: format!("server_assisted_mget_invalidation_{use_cluster}").into(),
                        max_cache_kb: 1024,
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        server_assisted: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let mut writer = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            // Keep both keys on one cluster shard so the writer triggers the
            // BCAST invalidation on the tracking connection that served MGET.
            let keys = [
                "{server-assisted-mget}first",
                "{server-assisted-mget}second",
            ];
            for (key, value) in keys.iter().zip(["first value", "second value"]) {
                let mut set_cmd = redis::cmd("SET");
                set_cmd.arg(key).arg(value);
                writer
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();
            }

            let mut reset_cmd = redis::cmd("CONFIG");
            reset_cmd.arg("RESETSTAT");
            cached_client
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();

            let mut mget_cmd = redis::cmd("MGET");
            mget_cmd.arg(keys[0]).arg(keys[1]);
            let expected_initial = Value::Array(vec![
                Value::BulkString(b"first value".to_vec().into()),
                Value::BulkString(b"second value".to_vec().into()),
            ]);
            assert_eq!(
                cached_client
                    .client
                    .send_command(&mut mget_cmd, None)
                    .await
                    .unwrap(),
                expected_initial
            );
            assert_command_count(&mut cached_client.client, "MGET", 1, use_cluster).await;

            let mut cached_mget_cmd = redis::cmd("MGET");
            cached_mget_cmd.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                cached_client
                    .client
                    .send_command(&mut cached_mget_cmd, None)
                    .await
                    .unwrap(),
                expected_initial
            );
            assert_command_count(&mut cached_client.client, "MGET", 1, use_cluster).await;

            let mut update_cmd = redis::cmd("SET");
            update_cmd.arg(keys[0]).arg("updated first value");
            writer
                .client
                .send_command(&mut update_cmd, None)
                .await
                .unwrap();

            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if cached_client.client.cache_entry_count().unwrap() == Value::Int(1) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("server-assisted invalidation must remove the changed MGET key");

            let mut refreshed_mget_cmd = redis::cmd("MGET");
            refreshed_mget_cmd.arg(keys[0]).arg(keys[1]);
            assert_eq!(
                cached_client
                    .client
                    .send_command(&mut refreshed_mget_cmd, None)
                    .await
                    .unwrap(),
                Value::Array(vec![
                    Value::BulkString(b"updated first value".to_vec().into()),
                    Value::BulkString(b"second value".to_vec().into()),
                ])
            );
            assert_command_count(&mut cached_client.client, "MGET", 2, use_cluster).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_without_metrics(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache_no_metrics".to_string().into(),
                        max_cache_kb: 10 * 1024,
                        entry_ttl_ms: 60_000,
                        eviction_policy: None,
                        enable_metrics: false, // Disabled
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Reset command stats for a clean slate
            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // Cache should work
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("key").arg("value");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("key");
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            // Should come from cache
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();

            // Verify only 1 GET hit the server
            assert_command_count(&mut test_basics.client, "GET", 1, use_cluster).await;

            // But metrics should fail
            let hit_rate = test_basics.client.cache_hit_rate();
            assert!(hit_rate.is_err());
            assert!(
                hit_rate
                    .unwrap_err()
                    .to_string()
                    .contains("Cache metrics tracking is not enabled")
            );
            let miss_rate = test_basics.client.cache_miss_rate();
            assert!(miss_rate.is_err());
            assert!(
                miss_rate
                    .unwrap_err()
                    .to_string()
                    .contains("Cache metrics tracking is not enabled")
            );
            let evictions = test_basics.client.cache_evictions();
            assert!(evictions.is_err());
            assert!(
                evictions
                    .unwrap_err()
                    .to_string()
                    .contains("Cache metrics tracking is not enabled")
            );
            let expirations = test_basics.client.cache_expirations();
            assert!(expirations.is_err());
            assert!(
                expirations
                    .unwrap_err()
                    .to_string()
                    .contains("Cache metrics tracking is not enabled")
            );
            let total_lookups = test_basics.client.cache_total_lookups();
            assert!(total_lookups.is_err());
            assert!(
                total_lookups
                    .unwrap_err()
                    .to_string()
                    .contains("Cache metrics tracking is not enabled")
            );

            // Entry count should still work
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(1));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_nil_values_not_cached(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache_nil".to_string().into(),
                        max_cache_kb: 1,
                        entry_ttl_ms: 60_000,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // GET non-existent key (returns NIL)
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("nonexistent_key");
            let result = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::Nil);

            // Entry count should be 0
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(0));

            // GET again - should NOT be cached (NIL values not cached)
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("nonexistent_key");
            let result = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::Nil);

            // Both GETs should hit the server
            assert_command_count(&mut test_basics.client, "GET", 2, use_cluster).await;

            // Miss rate should be 100%
            let miss_rate = test_basics.client.cache_miss_rate().unwrap();
            let miss_rate = match miss_rate {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double, got {:?}", miss_rate),
            };
            assert_eq!(miss_rate, 1.0, "Expected 100% miss rate");

            let total_lookups = test_basics.client.cache_total_lookups().unwrap();
            assert_eq!(total_lookups, Value::Int(2), "Expected 2 total lookups");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_ttl_expiration(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache_ttl".to_string().into(),
                        max_cache_kb: 1,
                        entry_ttl_ms: 2_000, // 2 seconds
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // Set and GET
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("ttl_key").arg("ttl_value");
            let set_res = test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();
            assert_eq!(set_res, Value::Okay);

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("ttl_key");
            let mut get_res = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(get_res, Value::BulkString(b"ttl_value".to_vec().into()));

            // Entry count should be 1
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(1));

            // Second GET - from cache
            get_res = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(get_res, Value::BulkString(b"ttl_value".to_vec().into()));

            // Should have 1 GET so far
            assert_command_count(&mut test_basics.client, "GET", 1, use_cluster).await;

            // Wait for TTL to expire
            tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

            // GET after expiration - should hit server again
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("ttl_key");
            get_res = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(get_res, Value::BulkString(b"ttl_value".to_vec().into()));

            // Should now have 2 GETs
            assert_command_count(&mut test_basics.client, "GET", 2, use_cluster).await;

            // Expirations should be 1
            let expirations = test_basics.client.cache_expirations().unwrap();
            assert_eq!(expirations, Value::Int(1));

            // Miss rate should be 2 misses out of 3 total GETs = 66.67%
            let miss_rate = test_basics.client.cache_miss_rate().unwrap();
            let miss_rate = match miss_rate {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double, got {:?}", miss_rate),
            };
            assert_eq!(miss_rate, (2.0 / 3.0), "Expected 66.67% miss rate");

            let total_lookups = test_basics.client.cache_total_lookups().unwrap();
            assert_eq!(total_lookups, Value::Int(3), "Expected 3 total lookups");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_multiple_keys(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache_multi".to_string().into(),
                        max_cache_kb: 1,
                        entry_ttl_ms: 60_000,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // Set 3 keys
            for i in 1..=3 {
                let mut set_cmd = redis::Cmd::new();
                set_cmd
                    .arg("SET")
                    .arg(format!("key{}", i))
                    .arg(format!("value{}", i));
                test_basics
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();
            }

            // GET each key twice (miss + hit)
            for i in 1..=3 {
                let mut get_cmd = redis::Cmd::new();
                get_cmd.arg("GET").arg(format!("key{}", i));
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
            }

            // Should have 3 GETs (one per key, second GETs cached)
            assert_command_count(&mut test_basics.client, "GET", 3, use_cluster).await;

            // Entry count should be 3
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(3));

            // Verify metrics: 3 misses + 3 hits = 50% rate
            let hit_rate = test_basics.client.cache_hit_rate().unwrap();
            let hit_rate = match hit_rate {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double, got {:?}", hit_rate),
            };
            assert_eq!(hit_rate, 0.5);

            let total_lookups = test_basics.client.cache_total_lookups().unwrap();
            assert_eq!(total_lookups, Value::Int(6), "Expected 6 total lookups");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_no_cache_all_requests_hit_server(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: None, // No cache
                    ..Default::default()
                },
            )
            .await;

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("key").arg("value");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            // GET 3 times - all should hit server
            for _ in 0..3 {
                let mut get_cmd = redis::Cmd::new();
                get_cmd.arg("GET").arg("key");
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
            }

            // All 3 should hit server
            assert_command_count(&mut test_basics.client, "GET", 3, use_cluster).await;

            // Metrics should error
            let mut result = test_basics.client.cache_hit_rate();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Client-side caching is not enabled")
            );
            result = test_basics.client.cache_miss_rate();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Client-side caching is not enabled")
            );
            result = test_basics.client.cache_evictions();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Client-side caching is not enabled")
            );
            result = test_basics.client.cache_expirations();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Client-side caching is not enabled")
            );
            result = test_basics.client.cache_total_lookups();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Client-side caching is not enabled")
            );
            result = test_basics.client.cache_entry_count();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Client-side caching is not enabled")
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_eviction_policy_lru(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let cache_id = "test_cache_lru";

            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: cache_id.to_string().into(),
                        max_cache_kb: 1, // 1 KB = 1024 bytes
                        entry_ttl_ms: 0,
                        eviction_policy: Some(EvictionPolicy::LRU.into()),
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Use larger values to force eviction faster
            // Each entry: key (~10 bytes) + value (~250 bytes) = ~260 bytes
            // 1024 / 260 = ~3 entries before eviction
            let value = "x".repeat(250);

            // Set and cache 3 keys
            for i in 1..=3 {
                let mut set_cmd = redis::Cmd::new();
                set_cmd.arg("SET").arg(format!("lru_key{}", i)).arg(&value);
                test_basics
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();

                let mut get_cmd = redis::Cmd::new();
                get_cmd.arg("GET").arg(format!("lru_key{}", i));
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
            }

            // Cache should have 3 entries
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(3));

            // Access key1 to make it recently used (move to front in LRU)
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("lru_key1");
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();

            // Add 2 more keys - should evict key2 and key3 (least recently used)
            for i in 4..=5 {
                let mut set_cmd = redis::Cmd::new();
                set_cmd.arg("SET").arg(format!("lru_key{}", i)).arg(&value);
                test_basics
                    .client
                    .send_command(&mut set_cmd, None)
                    .await
                    .unwrap();

                let mut get_cmd = redis::Cmd::new();
                get_cmd.arg("GET").arg(format!("lru_key{}", i));
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
            }

            // Verify evictions
            let evictions = test_basics.client.cache_evictions().unwrap();
            assert_eq!(evictions, Value::Int(2));

            // Verify LRU behavior: key1 should still be cached (was accessed recently)
            assert!(
                is_key_cached(cache_id, b"lru_key1", CachedKeyType::String),
                "lru_key1 should still be cached (recently accessed)"
            );

            // key2 and key3 should be evicted (least recently used)
            assert!(
                !is_key_cached(cache_id, b"lru_key2", CachedKeyType::String)
                    && !is_key_cached(cache_id, b"lru_key3", CachedKeyType::String),
                "lru_key2 and lru_key3 should be evicted"
            );

            // New keys should be in cache
            assert!(
                is_key_cached(cache_id, b"lru_key4", CachedKeyType::String)
                    && is_key_cached(cache_id, b"lru_key5", CachedKeyType::String),
                "lru_key4 and lru_key5 should be in cache"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_eviction_policy_lfu(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let cache_id = "test_cache_lfu";

            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: cache_id.to_string().into(),
                        max_cache_kb: 1, // 1 KB
                        entry_ttl_ms: 0,
                        eviction_policy: Some(EvictionPolicy::LFU.into()),
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Use larger values to force eviction faster
            // Each entry: key (~10 bytes) + value (~250 bytes) = ~260 bytes
            // 1024 / 260 = ~3 entries before eviction
            let value = "x".repeat(250);

            // Set key1 and access it multiple times (high frequency)
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("lfu_key1").arg(&value);
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            // Access lfu_key1 5 times to build frequency
            for _ in 0..5 {
                let mut get_cmd = redis::Cmd::new();
                get_cmd.arg("GET").arg("lfu_key1");
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
            }
            // lfu_key1 frequency = 5

            // Set key2 and access it 2 times (medium frequency)
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("lfu_key2").arg(&value);
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            for _ in 0..2 {
                let mut get_cmd = redis::Cmd::new();
                get_cmd.arg("GET").arg("lfu_key2");
                test_basics
                    .client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap();
            }
            // lfu_key2 frequency = 2

            // Set key3 and with minimal access (low frequency)
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("lfu_key3").arg(&value);
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("lfu_key3");
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            // lfu_key3 frequency = 1

            // Entry count should be 3
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(3), "Cache should have 3 entries");

            // Set and get key4 - this would trigger eviction of key3 (lowest frequency)
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("lfu_key4").arg(&value);
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("lfu_key4");
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();

            // Entry count should still be 3
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(
                entry_count,
                Value::Int(3),
                "Cache should still have 3 entries"
            );

            // Verify evictions
            let evictions = test_basics.client.cache_evictions().unwrap();
            assert_eq!(
                evictions,
                Value::Int(1),
                "One entry should have been evicted"
            );

            // Verify LFU behavior: key1, key2 and key4 should be cached
            assert!(
                is_key_cached(cache_id, b"lfu_key1", CachedKeyType::String)
                    && is_key_cached(cache_id, b"lfu_key2", CachedKeyType::String)
                    && is_key_cached(cache_id, b"lfu_key4", CachedKeyType::String),
                "lfu_key1, lfu_key2 and lfu_key4 should be cached"
            );

            // key3 should be evicted (lowest frequency)
            assert!(
                !is_key_cached(cache_id, b"lfu_key3", CachedKeyType::String),
                "lfu_key3 should be evicted"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_shared_cache_between_clients(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let shared_cache_id = "shared_test_cache";

            // Create first client
            let mut test_basics1 = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: shared_cache_id.to_string().into(),
                        max_cache_kb: 10 * 1024,
                        entry_ttl_ms: 60_000,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Create second client with same cache_id
            let mut test_basics2 = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: shared_cache_id.to_string().into(),
                        max_cache_kb: 10 * 1024,
                        entry_ttl_ms: 60_000,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics1
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // Client 1 sets and gets a key (populates shared cache)
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("shared_key").arg("shared_value");
            test_basics1
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("shared_key");
            let result = test_basics1
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::BulkString(b"shared_value".to_vec().into()));

            // Entry count should be 1
            let entry_count = test_basics2.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(1));

            // Client 2 gets the same key - should hit shared cache
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("shared_key");
            let result = test_basics2
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::BulkString(b"shared_value".to_vec().into()));

            // Only 1 GET should have hit the server (both clients used shared cache)
            assert_command_count(&mut test_basics1.client, "GET", 1, use_cluster).await;

            // Both clients should show cache hits in their metrics
            let hit_rate1 = test_basics1.client.cache_hit_rate().unwrap();
            let hit_rate2 = test_basics2.client.cache_hit_rate().unwrap();

            // Extract doubles
            let hit_rate1 = match hit_rate1 {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double"),
            };
            let hit_rate2 = match hit_rate2 {
                Value::Double(d) => d,
                _ => panic!("Expected Value::Double"),
            };

            // Metrics are shared
            assert_eq!(hit_rate1, 0.5);
            assert_eq!(hit_rate2, 0.5);

            let total_lookups = test_basics1.client.cache_total_lookups().unwrap();
            assert_eq!(
                total_lookups,
                Value::Int(2),
                "Expected 2 total lookups on shared cache"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_wrong_key_type_raises_error(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let cache_id = "test_cache_wrong_key_type_raises_error";

            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: cache_id.to_string().into(),
                        max_cache_kb: 1, // 1 KB
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Set a string key and get it
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("string_key").arg("string_value");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("string_key");
            let result = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(result, Value::BulkString(b"string_value".to_vec().into()));

            // Entry count should be 1
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(1), "Cache should have 1 entry");

            // Perform HGETALL operation on the same key (wrong type)
            let mut hgetall_cmd = redis::Cmd::new();
            hgetall_cmd.arg("HGETALL").arg("string_key");
            let hgetall_result = test_basics
                .client
                .send_command(&mut hgetall_cmd, None)
                .await;
            assert!(
                hgetall_result.is_err(),
                "HGETALL on string key should error"
            );
            assert!(
                hgetall_result
                    .unwrap_err()
                    .to_string()
                    .contains("WRONGTYPE"),
                "Error should indicate WRONGTYPE"
            );

            // Cache entry count should remain 1
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(
                entry_count,
                Value::Int(1),
                "Cache should still have 1 entry"
            );

            // Server HGETALL count should be 1
            assert_command_count(&mut test_basics.client, "HGETALL", 1, use_cluster).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_cacheable_commands(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let cache_id = "test_cache_cacheable_commands";

            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: cache_id.to_string().into(),
                        max_cache_kb: 1, // 1 KB
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Set a string key and get it
            let mut set_cmd = redis::Cmd::new();
            set_cmd
                .arg("SET")
                .arg("cacheable_key")
                .arg("cacheable_value");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("cacheable_key");
            let result = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result,
                Value::BulkString(b"cacheable_value".to_vec().into())
            );

            // Entry count should be 1
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(1), "Cache should have 1 entry");

            // HGETALL cmd- cacheable
            let mut hset_cmd = redis::Cmd::new();
            hset_cmd
                .arg("HSET")
                .arg("hash_key")
                .arg("field1")
                .arg("value1");
            test_basics
                .client
                .send_command(&mut hset_cmd, None)
                .await
                .unwrap();

            let mut hgetall_cmd = redis::Cmd::new();
            hgetall_cmd.arg("HGETALL").arg("hash_key");
            let hgetall_result = test_basics
                .client
                .send_command(&mut hgetall_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                hgetall_result,
                Value::Map(vec![(
                    Value::BulkString(b"field1".to_vec().into()),
                    Value::BulkString(b"value1".to_vec().into())
                )])
            );

            // Entry count should be 2
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(2), "Cache should have 2 entries");

            // SMEMBERS cmd - cacheable
            let mut sadd_cmd = redis::Cmd::new();
            sadd_cmd.arg("SADD").arg("set_key").arg("member1");
            test_basics
                .client
                .send_command(&mut sadd_cmd, None)
                .await
                .unwrap();
            let mut smembers_cmd = redis::Cmd::new();
            smembers_cmd.arg("SMEMBERS").arg("set_key");
            let smembers_result = test_basics
                .client
                .send_command(&mut smembers_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                smembers_result,
                Value::Set(vec![Value::BulkString(b"member1".to_vec().into())])
            );

            // Entry count should be 3
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(entry_count, Value::Int(3), "Cache should have 3 entries");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cache_oversized_entry_not_cached(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: false,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "test_cache_oversized".to_string().into(),
                        max_cache_kb: 1, // 1 KB
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("CONFIG").arg("RESETSTAT");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .ok();

            // Create value larger than cache (2KB > 1KB)
            let large_value = "x".repeat(2048);

            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg("large_key").arg(&large_value);
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg("large_key");
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();

            // Should NOT be cached (too large)
            let entry_count = test_basics.client.cache_entry_count().unwrap();
            assert_eq!(
                entry_count,
                Value::Int(0),
                "Oversized entry should not be cached"
            );

            // Second GET should hit server again
            test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_command_count(&mut test_basics.client, "GET", 2, use_cluster).await;
        });
    }

    /// Test that server-assisted caching invalidates a key when it is updated by another client.
    /// Flow: client1 (server_assisted=true) GETs key (cached), client2 SETs key,
    /// server sends invalidation push, client1 GETs key again -> cache miss -> fresh value.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_cache_invalidation(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            // Client 1: server-assisted cache enabled
            let mut cached_client = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    protocol: ProtocolVersion::RESP3,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: "server_assisted_invalidation_test".to_string().into(),
                        max_cache_kb: 1024,
                        entry_ttl_ms: 0,
                        eviction_policy: None,
                        enable_metrics: true,
                        server_assisted: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            // Client 2: plain client for writing (triggers invalidation); no cache so SET goes to server
            let mut writer = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let key = generate_random_string(10);
            let value1 = "original";
            let value2 = "updated";

            // Set initial value via writer
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg(&key).arg(value1);
            writer
                .client
                .send_command(&mut set_cmd, None)
                .await
                .unwrap();

            // GET via cached client -> populates cache
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg(&key);
            let result1 = cached_client
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result1,
                Value::BulkString(value1.as_bytes().to_vec().into()),
                "first GET should return original value"
            );

            // GET again -> should be a cache hit
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg(&key);
            let result2 = cached_client
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result2,
                Value::BulkString(value1.as_bytes().to_vec().into()),
                "second GET should return cached value"
            );

            // Writer updates the key -> server sends invalidation push to cached_client
            let mut set_cmd2 = redis::Cmd::new();
            set_cmd2.arg("SET").arg(&key).arg(value2);
            writer
                .client
                .send_command(&mut set_cmd2, None)
                .await
                .unwrap();

            // Allow time for invalidation push to be processed
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            // GET via cached client -> cache miss -> fresh value from server
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg(&key);
            let result3 = cached_client
                .client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();
            assert_eq!(
                result3,
                Value::BulkString(value2.as_bytes().to_vec().into()),
                "GET after invalidation should return updated value"
            );
        });
    }

    /// Test that a nil invalidation (FLUSHDB in BCAST mode) flushes the entire cache.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_nil_invalidation_flushes_cache(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            let cached_configuration = TestConfiguration {
                shared_server: false,
                protocol: ProtocolVersion::RESP3,
                client_side_cache: Some(ClientSideCache {
                    cache_id: format!("nil_invalidation_test_{use_cluster}").into(),
                    max_cache_kb: 1024,
                    entry_ttl_ms: 0,
                    eviction_policy: None,
                    enable_metrics: true,
                    server_assisted: true,
                    ..Default::default()
                }),
                ..Default::default()
            };

            // Seed the key before the tracked client exists. Glide does not enable NOLOOP,
            // and in BCAST mode any write to a tracked key (from any client) sends an
            // invalidation to every tracking client. Writing first means no invalidation
            // for the key can reach the tracked client. The cluster has no replicas, so
            // no replica replays the write as a late invalidation. The tracked client is
            // created directly because in standalone mode `setup_test_basics` also builds
            // and drops an extra client on the same cache, and a dropped tracking
            // connection flushes the cache.
            let backing = if use_cluster {
                BackingServer::Cluster(Some(RedisCluster::new(false, &None, Some(3), Some(0))))
            } else {
                BackingServer::Standalone(Some(RedisServer::new(standalone_server_type(false))))
            };
            let mut writer = create_client(&backing, TestConfiguration::default()).await;

            let key = generate_random_string(10);
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg(&key).arg("value");
            writer.send_command(&mut set_cmd, None).await.unwrap();

            let mut cached_client = create_client(&backing, cached_configuration).await;

            // Populate cache
            let mut get_cmd = redis::Cmd::new();
            get_cmd.arg("GET").arg(&key);
            cached_client
                .send_command(&mut get_cmd, None)
                .await
                .unwrap();

            // Verify cache has the entry
            let entry_count_before = cached_client.cache_entry_count().unwrap();
            assert_eq!(
                entry_count_before,
                Value::Int(1),
                "cache should have entries before flush"
            );

            // FLUSHDB triggers a nil invalidation push in BCAST mode, flushing the entire cache
            let mut flushdb = redis::Cmd::new();
            flushdb.arg("FLUSHDB");
            cached_client
                .send_command(&mut flushdb, None)
                .await
                .unwrap();

            // Cache should be empty after nil invalidation (triggered by FLUSHDB)
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while cached_client.cache_entry_count().unwrap() != Value::Int(0) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("cache should be empty after nil invalidation");
        });
    }

    /// Test that server_assisted=true with RESP2 returns an error at connection time.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_requires_resp3(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let configuration = TestConfiguration {
                shared_server: false,
                protocol: ProtocolVersion::RESP2,
                client_side_cache: Some(ClientSideCache {
                    cache_id: "resp2_server_assisted_test".to_string().into(),
                    max_cache_kb: 1024,
                    entry_ttl_ms: 0,
                    eviction_policy: None,
                    enable_metrics: false,
                    server_assisted: true,
                    ..Default::default()
                }),
                ..Default::default()
            };

            // Spin up a standalone server or use shared cluster address
            let _server;
            let addr = if use_cluster {
                cluster::get_shared_cluster_addresses(false)
                    .into_iter()
                    .next()
                    .expect("cluster address")
            } else {
                _server = RedisServer::new(standalone_server_type(false));
                _server.get_client_addr()
            };

            let connection_request =
                create_connection_request(std::slice::from_ref(&addr), &configuration);
            let result = glide_core::client::Client::new(connection_request.into(), None).await;
            assert!(
                result.is_err(),
                "server_assisted=true with RESP2 should fail at connection time"
            );
        });
    }

    /// Test that a server rejecting `CLIENT TRACKING` fails client creation at once with
    /// the server's reply, instead of retrying until `connection_timeout` runs out.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_tracking_rejected_fails_fast() {
        block_on_all(async move {
            let server = RedisServer::new(standalone_server_type(false));
            let addr = server.get_client_addr();

            let admin_client = redis::Client::open(redis::ConnectionInfo {
                addr: addr.clone(),
                redis: redis::RedisConnectionInfo::default(),
            })
            .unwrap();
            let admin = retry(|| async {
                admin_client
                    .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                    .await
                    .ok()
            })
            .await;
            // A user that may run everything except CLIENT commands.
            let mut acl = redis::cmd("ACL");
            acl.arg("SETUSER")
                .arg("notrack")
                .arg("on")
                .arg(">pw")
                .arg("~*")
                .arg("&*")
                .arg("+@all")
                .arg("-client");
            admin.send_packed_command(&acl).await.unwrap();

            let configuration = |server_assisted: bool| TestConfiguration {
                shared_server: false,
                connection_info: Some(redis::RedisConnectionInfo {
                    username: Some("notrack".to_string()),
                    password: Some("pw".to_string()),
                    ..Default::default()
                }),
                client_side_cache: Some(ClientSideCache {
                    cache_id: format!("tracking_rejected_{server_assisted}").into(),
                    max_cache_kb: 64,
                    entry_ttl_ms: 1000,
                    server_assisted,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let connect = |server_assisted: bool| {
                let mut request = create_connection_request(
                    std::slice::from_ref(&addr),
                    &configuration(server_assisted),
                );
                request.connection_timeout = 5_000;
                glide_core::client::Client::new(request.into(), None)
            };

            // Control: the same user connects when the cache needs no tracking.
            assert!(connect(false).await.is_ok());

            let start = std::time::Instant::now();
            let err = match connect(true).await {
                Ok(_) => panic!("CLIENT TRACKING was rejected, client creation must fail"),
                Err(err) => err,
            };
            let elapsed = start.elapsed();
            let message = err.to_string();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "client creation took {elapsed:?}, it must not wait for connection_timeout: {message}"
            );
            assert!(
                message.contains("Failed to enable server-assisted client tracking"),
                "{message}"
            );
            assert!(message.contains("NOPERM"), "{message}");
            assert!(!message.contains("timed out"), "{message}");
        });
    }

    /// Test that a server-assisted cache drops its entries when a tracking connection
    /// closes. Invalidations the server sends while the client is disconnected never
    /// arrive, so an entry cached before the drop could otherwise be served stale after
    /// the reconnect, until its TTL runs out.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_assisted_cache_flushed_when_connection_drops(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            // Dedicated servers: the kill below closes every other client's connections.
            let cached_configuration = TestConfiguration {
                shared_server: false,
                protocol: ProtocolVersion::RESP3,
                client_side_cache: Some(ClientSideCache {
                    cache_id: format!("server_assisted_flush_on_disconnect_{use_cluster}").into(),
                    max_cache_kb: 1024,
                    // No TTL: only an invalidation or a flush can remove the entry.
                    entry_ttl_ms: 0,
                    eviction_policy: None,
                    enable_metrics: true,
                    server_assisted: true,
                    ..Default::default()
                }),
                ..Default::default()
            };
            // A replica would deliver the write's invalidation on a connection the kill
            // below does not reach, so the cluster has none.
            let (mut cached_client, mut writer, _backing) = if use_cluster {
                let cluster = RedisCluster::new(false, &None, Some(3), Some(0));
                let cached_client =
                    create_cluster_client(Some(&cluster), cached_configuration).await;
                let writer =
                    create_cluster_client(Some(&cluster), TestConfiguration::default()).await;
                (cached_client, writer, BackingServer::Cluster(Some(cluster)))
            } else {
                let cached = setup_test_basics(false, cached_configuration).await;
                let writer = create_client(&cached.server, TestConfiguration::default()).await;
                (cached.client, writer, cached.server)
            };

            let key = "server-assisted-flush-on-disconnect";
            let mut set_cmd = redis::cmd("SET");
            set_cmd.arg(key).arg("before");
            writer.send_command(&mut set_cmd, None).await.unwrap();
            let mut get_cmd = redis::cmd("GET");
            get_cmd.arg(key);
            assert_eq!(
                cached_client
                    .send_command(&mut get_cmd, None)
                    .await
                    .unwrap(),
                Value::BulkString(b"before".to_vec().into())
            );
            assert_eq!(cached_client.cache_entry_count().unwrap(), Value::Int(1));

            // Close the cached client's connections on the key's node and change the key
            // in one transaction, so the write lands after they are gone and its
            // invalidation is never delivered.
            let mut kill_and_write = redis::pipe();
            kill_and_write
                .atomic()
                .cmd("CLIENT")
                .arg("KILL")
                .arg("SKIPME")
                .arg("YES")
                .cmd("SET")
                .arg(key)
                .arg("after");
            let route = use_cluster.then(|| {
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    get_slot(key.as_bytes()),
                    SlotAddr::Master,
                )))
            });
            writer
                .send_transaction(&kill_and_write, route, None, true)
                .await
                .unwrap();

            // No request has to notice the disconnect for the entry to go.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while cached_client.cache_entry_count().unwrap() != Value::Int(0) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the cache must be flushed when a tracking connection closes");

            // Once reconnected, the read goes to the server and returns the current value.
            let value = retry(|| async {
                let mut client = cached_client.clone();
                let mut get_cmd = redis::cmd("GET");
                get_cmd.arg(key);
                client.send_command(&mut get_cmd, None).await.ok()
            })
            .await;
            assert_eq!(value, Value::BulkString(b"after".to_vec().into()));
        });
    }

    /// A value cached in one database must not answer a read in another: after a database
    /// change, `GET` returns the value the key has in the new database.
    #[rstest]
    #[case::select("SELECT")]
    #[case::select_in_batch("MULTI SELECT")]
    #[case::reset("RESET")]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cached_get_reads_the_new_database_after_a_database_change(#[case] change: &str) {
        block_on_all(async move {
            // The cached client starts on db 1 and every change moves it to db 0
            // (RESET always returns to db 0).
            let cached = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    database_id: 1,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: format!("db_change_{change}").into(),
                        max_cache_kb: 1024,
                        // No TTL, so the entry outlives the change.
                        entry_ttl_ms: 0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let mut client = cached.client;
            let mut db0_writer = create_client(
                &cached.server,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let key = format!("db-change-{change}");
            db0_writer
                .send_command(redis::cmd("SET").arg(&key).arg("db0"), None)
                .await
                .unwrap();
            set_and_fill(&mut client, &key, "db1").await;
            assert_eq!(client.cache_entry_count().unwrap(), Value::Int(1));

            match change {
                "SELECT" => {
                    client
                        .send_command(redis::cmd("SELECT").arg(0), None)
                        .await
                        .unwrap();
                }
                "MULTI SELECT" => {
                    let mut batch = redis::pipe();
                    batch.atomic().cmd("SELECT").arg(0);
                    client
                        .send_transaction(&batch, None, None, true)
                        .await
                        .unwrap();
                }
                "RESET" => {
                    client
                        .send_command(&mut redis::cmd("RESET"), None)
                        .await
                        .unwrap();
                }
                other => unreachable!("unknown database change {other}"),
            }

            assert_eq!(
                client
                    .send_command(redis::cmd("GET").arg(&key), None)
                    .await
                    .unwrap(),
                Value::BulkString(b"db0".to_vec().into()),
                "GET after {change} must read db 0, not the entry cached in db 1"
            );
        });
    }

    /// Clients that share a cache, such as the clients of a pool, can be on different
    /// databases: a read must not return the value another client cached in another one.
    #[rstest]
    #[case::get("GET", false, 5, 0)]
    #[case::get_server_assisted("GET", true, 5, 0)]
    #[case::mget("MGET", false, 5, 0)]
    #[case::peek("peek", false, 0, 5)]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_shared_cache_misses_values_cached_in_another_database(
        #[case] read: &str,
        #[case] server_assisted: bool,
        #[case] fill_db: u32,
        #[case] read_db: u32,
    ) {
        block_on_all(async move {
            let cache_id = format!("shared_db_{read}_{server_assisted}");
            let configuration = || TestConfiguration {
                shared_server: true,
                protocol: ProtocolVersion::RESP3,
                client_side_cache: Some(ClientSideCache {
                    server_assisted,
                    ..peek_cache(&cache_id)
                }),
                ..Default::default()
            };
            let mut filler = setup_test_basics(false, configuration()).await;
            let mut reader = create_client(&filler.server, configuration()).await;
            for (client, db) in [(&mut filler.client, fill_db), (&mut reader, read_db)] {
                client
                    .send_command(redis::cmd("SELECT").arg(db), None)
                    .await
                    .unwrap();
            }

            let key = format!("shared-db:{}", generate_random_string(10));
            reader
                .send_command(redis::cmd("SET").arg(&key).arg("read db"), None)
                .await
                .unwrap();
            set_and_fill(&mut filler.client, &key, "fill db").await;

            let expected = Value::BulkString(b"read db".to_vec().into());
            match read {
                "GET" => assert_eq!(
                    reader
                        .send_command(redis::cmd("GET").arg(&key), None)
                        .await
                        .unwrap(),
                    expected
                ),
                "MGET" => assert_eq!(
                    reader
                        .send_command(redis::cmd("MGET").arg(&key), None)
                        .await
                        .unwrap(),
                    Value::Array(vec![expected])
                ),
                "peek" => assert_eq!(reader.peek_cached_string(key.as_bytes()), None),
                other => unreachable!("unknown read {other}"),
            }
        });
    }

    /// A read sent while its client's `SELECT` or `RESET` waits for the server runs in the
    /// new database before the client records the change, so it must not fill the cache.
    #[rstest]
    #[case::select("SELECT")]
    #[case::select_in_transaction("MULTI SELECT")]
    #[case::select_in_batch("batch SELECT")]
    #[case::reset("RESET")]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_read_sent_during_select_is_not_cached(#[case] change: &str) {
        block_on_all(async move {
            // Its own server: CLIENT PAUSE below would stall every client of a shared one.
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: false,
                    ..Default::default()
                },
            )
            .await;
            let cache = peek_cache(&format!("select_race_cache:{}", generate_random_string(10)));
            let configuration = || TestConfiguration {
                // The racing commands wait out the pause, so they need a longer timeout.
                request_timeout: Some(5_000),
                client_side_cache: Some(cache.clone()),
                ..Default::default()
            };
            let mut racer = create_client(&test_basics.server, configuration()).await;
            let mut reader = create_client(&test_basics.server, configuration()).await;
            // RESET always moves to db 0, so its racer starts on db 5.
            let (from_db, to_db) = if change == "RESET" { (5, 0) } else { (0, 5) };
            let value = |db: u32| Value::BulkString(format!("db{db}").into_bytes().into());

            let key = format!("select-race:{}", generate_random_string(10));
            for (client, db) in [(&mut reader, from_db), (&mut racer, to_db)] {
                client
                    .send_command(redis::cmd("SELECT").arg(db), None)
                    .await
                    .unwrap();
                client
                    .send_command(redis::cmd("SET").arg(&key).arg(format!("db{db}")), None)
                    .await
                    .unwrap();
            }
            racer
                .send_command(redis::cmd("SELECT").arg(from_db), None)
                .await
                .unwrap();

            // Hold the server so the change is still in flight when the GET is sent.
            test_basics
                .client
                .send_command(redis::cmd("CLIENT").arg("PAUSE").arg(300), None)
                .await
                .unwrap();
            let mut selecting = racer.clone();
            let mut change_cmd = match change {
                "RESET" => redis::cmd("RESET"),
                _ => redis::cmd("SELECT").arg(to_db).clone(),
            };
            let mut batch = redis::pipe();
            if change == "MULTI SELECT" {
                batch.atomic();
            }
            batch.cmd("SELECT").arg(to_db);
            let mut select: redis::RedisFuture<'_, Value> = match change {
                "SELECT" | "RESET" => Box::pin(selecting.send_command(&mut change_cmd, None)),
                "MULTI SELECT" => selecting.send_transaction(&batch, None, None, true),
                "batch SELECT" => selecting.send_pipeline(
                    &batch,
                    None,
                    true,
                    None,
                    redis::PipelineRetryStrategy::default(),
                ),
                other => unreachable!("unknown database change {other}"),
            };
            // One poll sends the change: nothing before the reply waits.
            assert!(futures::poll!(select.as_mut()).is_pending());
            let racing_get = racer
                .send_command(redis::cmd("GET").arg(&key), None)
                .await
                .unwrap();
            select.await.unwrap();
            assert_eq!(
                racing_get,
                value(to_db),
                "the GET must run after the change"
            );

            assert_eq!(
                reader
                    .send_command(redis::cmd("GET").arg(&key), None)
                    .await
                    .unwrap(),
                value(from_db)
            );
        });
    }

    // ---- Client::peek_cached_string: the cache lookup a binding makes on the caller's
    // thread. Each state in which it declines gets a test here, and so does each
    // connection state in which it still answers. ----

    fn peek_cache(cache_id: &str) -> ClientSideCache {
        ClientSideCache {
            cache_id: cache_id.to_string().into(),
            max_cache_kb: 1024,
            entry_ttl_ms: 0,
            eviction_policy: None,
            enable_metrics: true,
            ..Default::default()
        }
    }

    fn standalone_address(server: &BackingServer) -> redis::ConnectionAddr {
        match server {
            BackingServer::Standalone(server) => server
                .as_ref()
                .map(|server| server.get_client_addr())
                .unwrap_or(get_shared_server_address(false)),
            BackingServer::Cluster(_) => unreachable!("standalone tests only"),
        }
    }

    async fn set_and_fill(client: &mut glide_core::client::Client, key: &str, value: &str) {
        client
            .send_command(redis::cmd("SET").arg(key).arg(value), None)
            .await
            .expect("SET");
        let got = client
            .send_command(redis::cmd("GET").arg(key), None)
            .await
            .expect("GET");
        assert_eq!(got, Value::BulkString(value.as_bytes().to_vec().into()));
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_reads_cache_without_counting() {
        block_on_all(async {
            let key = format!("peek_counts:{}", generate_random_string(10));
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(peek_cache(&format!(
                        "peek_counts_cache:{}",
                        generate_random_string(10)
                    ))),
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;

            assert_eq!(client.peek_cached_string(key.as_bytes()), None);
            set_and_fill(client, &key, "v1").await; // one miss
            assert_eq!(
                client.peek_cached_string(key.as_bytes()).as_deref(),
                Some(&b"v1"[..])
            );
            assert_eq!(
                client.cache_total_lookups().unwrap(),
                Value::Int(1),
                "a peek counts nothing"
            );
            client.record_cache_hit();
            assert_eq!(client.cache_total_lookups().unwrap(), Value::Int(2));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_declines_other_key_types() {
        block_on_all(async {
            let hash = format!("peek_type:{}", generate_random_string(10));
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(peek_cache(&format!(
                        "peek_type_cache:{}",
                        generate_random_string(10)
                    ))),
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;

            client
                .send_command(redis::cmd("HSET").arg(&hash).arg("f").arg("v"), None)
                .await
                .expect("HSET");
            client
                .send_command(redis::cmd("HGETALL").arg(&hash), None)
                .await
                .expect("HGETALL");
            assert_eq!(
                client.peek_cached_string(hash.as_bytes()),
                None,
                "a cached hash is not a string hit"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_declines_during_raw_multi() {
        block_on_all(async {
            let key = format!("peek_multi:{}", generate_random_string(10));
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(peek_cache(&format!(
                        "peek_multi_cache:{}",
                        generate_random_string(10)
                    ))),
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;
            set_and_fill(client, &key, "v").await;
            assert!(client.peek_cached_string(key.as_bytes()).is_some());

            client
                .send_command(&mut redis::cmd("MULTI"), None)
                .await
                .expect("MULTI");
            assert_eq!(
                client.peek_cached_string(key.as_bytes()),
                None,
                "a GET inside MULTI belongs to the transaction"
            );
            client
                .send_command(&mut redis::cmd("DISCARD"), None)
                .await
                .expect("DISCARD");
            assert!(client.peek_cached_string(key.as_bytes()).is_some());
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_declines_with_compression() {
        block_on_all(async {
            let key = format!("peek_compressed:{}", generate_random_string(10));
            let test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let address = standalone_address(&test_basics.server);
            let mut request = create_connection_request(
                std::slice::from_ref(&address),
                &TestConfiguration {
                    client_side_cache: Some(peek_cache(&format!(
                        "peek_compressed_cache:{}",
                        generate_random_string(10)
                    ))),
                    ..Default::default()
                },
            );
            request.compression_config =
                protobuf::MessageField::some(glide_core::connection_request::CompressionConfig {
                    enabled: true,
                    min_compression_size: 64,
                    ..Default::default()
                });
            let mut client = glide_core::client::Client::new(request.into(), None)
                .await
                .expect("client with compression");

            // Bindings compress arguments before they reach the core, so store what they send.
            let value = "compressible-".repeat(200);
            let compressed = client
                .compression_manager()
                .expect("compression is on")
                .compress_value(value.as_bytes())
                .into_owned();
            assert_ne!(compressed, value.as_bytes());
            client
                .send_command(redis::cmd("SET").arg(&key).arg(compressed), None)
                .await
                .expect("SET");
            // The filling GET caches the compressed bytes and returns the original value.
            let filled = client
                .send_command(redis::cmd("GET").arg(&key), None)
                .await
                .expect("GET");
            assert_eq!(filled, Value::BulkString(value.clone().into_bytes().into()));
            assert_eq!(
                client.peek_cached_string(key.as_bytes()),
                None,
                "the cache holds compressed bytes"
            );
            // Dispatch still answers from the cache and decompresses.
            let again = client
                .send_command(redis::cmd("GET").arg(&key), None)
                .await
                .expect("GET");
            assert_eq!(again, Value::BulkString(value.into_bytes().into()));
            assert_eq!(client.cache_hit_rate().unwrap(), Value::Double(0.5));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_declines_while_lazy() {
        block_on_all(async {
            let key = format!("peek_lazy:{}", generate_random_string(10));
            let cache_id = format!("peek_lazy_cache:{}", generate_random_string(10));
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    client_side_cache: Some(peek_cache(&cache_id)),
                    ..Default::default()
                },
            )
            .await;
            set_and_fill(&mut test_basics.client, &key, "v").await;

            // A second client on the same cache, not connected yet.
            let mut lazy = create_client(
                &test_basics.server,
                TestConfiguration {
                    shared_server: true,
                    lazy_connect: true,
                    client_side_cache: Some(peek_cache(&cache_id)),
                    ..Default::default()
                },
            )
            .await;
            assert!(lazy.is_lazy());
            assert_eq!(
                lazy.peek_cached_string(key.as_bytes()),
                None,
                "a lazy client connects before answering"
            );
            lazy.send_command(&mut redis::cmd("PING"), None)
                .await
                .expect("PING connects");
            assert_eq!(
                lazy.peek_cached_string(key.as_bytes()).as_deref(),
                Some(&b"v"[..])
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_serves_while_breaker_open() {
        block_on_all(async {
            let key = format!("peek_breaker:{}", generate_random_string(10));
            // Its own server: CLIENT PAUSE below would stall every client of a shared one.
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: false,
                    ..Default::default()
                },
            )
            .await;
            let address = standalone_address(&test_basics.server);
            let mut request = create_connection_request(
                std::slice::from_ref(&address),
                &TestConfiguration {
                    request_timeout: Some(300),
                    client_side_cache: Some(peek_cache(&format!(
                        "peek_breaker_cache:{}",
                        generate_random_string(10)
                    ))),
                    ..Default::default()
                },
            );
            request.client_circuit_breaker = protobuf::MessageField::some(
                glide_core::connection_request::ClientCircuitBreakerConfig {
                    window_size_ms: 60_000,
                    // SET and the filling GET succeed first, so one timeout is 1 failure in 3.
                    failure_rate_threshold: 0.25,
                    min_errors: 1,
                    open_timeout_ms: 60_000,
                    count_timeouts: true,
                    consecutive_successes: 1,
                    ..Default::default()
                },
            );
            let mut client = glide_core::client::Client::new(request.into(), None)
                .await
                .expect("client with a breaker");
            set_and_fill(&mut client, &key, "v").await;
            assert!(client.peek_cached_string(key.as_bytes()).is_some());

            // Trip the breaker with a timeout.
            test_basics
                .client
                .send_command(redis::cmd("CLIENT").arg("PAUSE").arg(1000), None)
                .await
                .expect("pause the server");
            let _ = client
                .send_command(redis::cmd("GET").arg(format!("{key}:uncached")), None)
                .await;
            assert!(
                !client.is_circuit_breaker_healthy(),
                "the timeout trips the breaker"
            );
            assert_eq!(
                client.peek_cached_string(key.as_bytes()).as_deref(),
                Some(&b"v"[..]),
                "a hit uses no connection"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_serves_while_disconnected() {
        block_on_all(async {
            let key = format!("peek_disconnected:{}", generate_random_string(10));
            // Its own server: the test stops it.
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: false,
                    request_timeout: Some(300),
                    client_side_cache: Some(peek_cache(&format!(
                        "peek_disconnected_cache:{}",
                        generate_random_string(10)
                    ))),
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;
            set_and_fill(client, &key, "v").await;

            let BackingServer::Standalone(Some(server)) = &mut test_basics.server else {
                unreachable!("standalone test with its own server");
            };
            server.stop();
            // Once the client sees the drop, dispatch waits for a reconnect and times out.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while client
                    .send_command(redis::cmd("GET").arg(&key), None)
                    .await
                    .is_ok()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("dispatch fails once the server is gone");
            assert_eq!(
                client.peek_cached_string(key.as_bytes()).as_deref(),
                Some(&b"v"[..]),
                "a hit uses no connection"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_declines_for_pooled_clients() {
        block_on_all(async {
            let key = format!("peek_pooled:{}", generate_random_string(10));
            let cache_id = format!("peek_pooled_cache:{}", generate_random_string(10));
            let configuration = || TestConfiguration {
                shared_server: true,
                client_side_cache: Some(peek_cache(&cache_id)),
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(false, configuration()).await;
            set_and_fill(&mut test_basics.client, &key, "v").await;
            assert!(
                test_basics
                    .client
                    .peek_cached_string(key.as_bytes())
                    .is_some()
            );

            // A pool-managed client may need its borrow-time re-AUTH before answering.
            let pooled = create_client(&test_basics.server, configuration()).await;
            assert!(pooled.peek_cached_string(key.as_bytes()).is_some());
            pooled.mark_pool_managed();
            assert_eq!(pooled.peek_cached_string(key.as_bytes()), None);
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_peek_cached_string_declines_server_assisted(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let key = format!("peek_assisted:{}", generate_random_string(10));
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    protocol: ProtocolVersion::RESP3,
                    client_side_cache: Some(ClientSideCache {
                        server_assisted: true,
                        ..peek_cache(&format!(
                            "peek_assisted_cache:{}",
                            generate_random_string(10)
                        ))
                    }),
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;
            client
                .send_command(redis::cmd("SET").arg(&key).arg("v"), None)
                .await
                .expect("SET");
            // Tracking may not be active on every connection at once, so poll until a GET is
            // answered from the cache.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    client
                        .send_command(redis::cmd("GET").arg(&key), None)
                        .await
                        .expect("GET");
                    if client.cache_hit_rate().unwrap() != Value::Double(0.0) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the key is cached");
            assert_eq!(
                client.peek_cached_string(key.as_bytes()),
                None,
                "an invalidation push could race the read"
            );
        });
    }
}
