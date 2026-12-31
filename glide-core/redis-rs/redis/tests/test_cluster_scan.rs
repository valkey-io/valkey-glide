#![cfg(feature = "cluster-async")]
mod support;

#[cfg(test)]
mod test_cluster_scan_async {
    use crate::support::*;
    use redis::cluster_routing::{
        MultipleNodeRoutingInfo, ResponsePolicy, RoutingInfo, SingleNodeRoutingInfo,
    };
    use redis::{
        cmd, from_redis_value, ClusterScanArgs, ObjectType, RedisResult, ScanStateRC, Value,
    };
    use std::time::Duration;
    use tokio::time::{sleep, Instant};

    async fn del_slots_range(
        cluster: &TestClusterContext,
        range: (u16, u16),
    ) -> Result<(), &'static str> {
        let mut cluster_conn = cluster.async_connection(None).await;
        let mut del_slots_cmd = cmd("CLUSTER");
        let (start, end) = range;
        del_slots_cmd.arg("DELSLOTSRANGE").arg(start).arg(end);
        let _: RedisResult<Value> = cluster_conn
            .route_command(
                &del_slots_cmd,
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(ResponsePolicy::AllSucceeded),
                )),
            )
            .await;

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let slot_distribution =
                cluster.get_slots_ranges_distribution(&cluster.get_cluster_nodes().await);
            let deleted = slot_distribution
                .iter()
                .flat_map(|(_, _, _, slot_ranges)| slot_ranges)
                .all(|slot_range| slot_range[1] < start || slot_range[0] > end);
            if deleted {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err("Timeout while waiting for slots to be deleted");
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn test_async_cluster_scan() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(1),
            false,
        );
        let mut connection = cluster.async_connection(None).await;

        // Set some keys
        for i in 0..10 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        loop {
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        // Check if all keys were scanned
        keys.sort();
        keys.dedup();
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(key.to_owned(), format!("key{i}"));
        }
    }

    #[tokio::test]
    async fn test_async_cluster_scan_with_allow_non_covered_slots() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(1),
            false,
        );

        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();

        for i in 0..1000 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
        }

        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        loop {
            let cluster_scan_args = ClusterScanArgs::builder()
                .allow_non_covered_slots(true)
                .build();
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, cluster_scan_args)
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }

        keys.sort();
        expected_keys.sort();
        assert_eq!(keys, expected_keys);
    }

    #[tokio::test]
    async fn test_async_cluster_scan_with_delslots() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(1),
            false,
        );
        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();

        for i in 0..1000 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
        }

        del_slots_range(&cluster, (1, 100)).await.unwrap();

        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        loop {
            let cluster_scan_args = ClusterScanArgs::builder()
                .allow_non_covered_slots(true)
                .build();
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, cluster_scan_args)
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }

        keys.sort();
        expected_keys.sort();
        assert_eq!(keys, expected_keys);
    }

    #[tokio::test]
    async fn test_async_cluster_scan_with_migration() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(1),
            false,
        );

        let mut connection = cluster.async_connection(None).await;
        // Set some keys
        let mut expected_keys: Vec<String> = Vec::new();

        for i in 0..1000 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        let mut count = 0;
        loop {
            count += 1;
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.extend(scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
            if count == 5 {
                let mut cluster_nodes = cluster.get_cluster_nodes().await;
                let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
                cluster
                    .migrate_slots_from_node_to_another(slot_distribution.clone())
                    .await;
                for node in &slot_distribution {
                    let ready = cluster
                        .wait_for_connection_is_ready(&RoutingInfo::SingleNode(
                            SingleNodeRoutingInfo::ByAddress {
                                host: node.1.clone(),
                                port: node.2.parse::<u16>().unwrap(),
                            },
                        ))
                        .await;
                    match ready {
                        Ok(_) => {}
                        Err(e) => {
                            println!("error: {e:?}");
                            break;
                        }
                    }
                }

                cluster_nodes = cluster.get_cluster_nodes().await;
                // Compare slot distribution before and after migration
                let new_slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
                assert_ne!(slot_distribution, new_slot_distribution);
            }
        }
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        assert_eq!(keys, expected_keys);
    }

    #[tokio::test]
    async fn test_async_cluster_scan_with_fail() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(1),
            false,
        );
        let mut connection = cluster.async_connection(None).await;
        // Set some keys
        for i in 0..1000 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        let mut count = 0;
        let mut result: RedisResult<Value> = Ok(Value::Nil);
        let mut next_cursor = ScanStateRC::new();
        let mut scan_keys;
        loop {
            count += 1;
            let scan_response: RedisResult<(ScanStateRC, Vec<Value>)> = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await;
            (next_cursor, scan_keys) = match scan_response {
                Ok((cursor, keys)) => (cursor.clone(), keys),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            scan_state_rc = next_cursor.clone();
            keys.extend(scan_keys.into_iter().map(|v| from_redis_value(&v).unwrap()));
            if scan_state_rc.is_finished() {
                break;
            }
            if count == 5 {
                let cluster_nodes = cluster.get_cluster_nodes().await;
                let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
                // simulate node failure
                let killed_node_routing =
                    cluster.kill_one_node(slot_distribution.clone(), None).await;
                let ready = cluster.wait_for_fail_to_finish(&killed_node_routing).await;
                match ready {
                    Ok(_) => {}
                    Err(e) => {
                        println!("error: {e:?}");
                        break;
                    }
                }
                let cluster_nodes = cluster.get_cluster_nodes().await;
                let new_slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
                assert_ne!(slot_distribution, new_slot_distribution);
            }
        }
        // We expect an error of finding address
        assert!(result.is_err());

        // Test we can continue scanning after the fail using allow_non_covered_slots=true
        scan_state_rc = next_cursor;
        // config cluster to allow missing slots
        let mut config_cmd = cmd("CONFIG");
        config_cmd
            .arg("SET")
            .arg("cluster-require-full-coverage")
            .arg("no");
        let res: RedisResult<Value> = connection
            .route_command(
                &config_cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await;
        print!("config result: {res:?}");
        let args = ClusterScanArgs::builder()
            .allow_non_covered_slots(true)
            .build();
        loop {
            let res = connection
                .cluster_scan(scan_state_rc.clone(), args.clone())
                .await;
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = match res {
                Ok((cursor, keys)) => (cursor.clone(), keys),
                Err(e) => {
                    println!("error: {e:?}");
                    break;
                }
            };
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        assert!(scan_state_rc.is_finished());
    }

    #[tokio::test]
    async fn test_async_cluster_scan_with_all_masters_down() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            6,
            1,
            |builder| {
                builder
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
                    .retries(1)
            },
            false,
        );

        let mut connection = cluster.async_connection(None).await;

        let mut expected_keys: Vec<String> = Vec::new();

        cluster.wait_for_cluster_up();

        let mut cluster_nodes = cluster.get_cluster_nodes().await;

        let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
        let masters = cluster.get_masters(&cluster_nodes).await;
        let replicas = cluster.get_replicas(&cluster_nodes).await;

        for i in 0..1000 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
        }
        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        let mut count = 0;
        loop {
            count += 1;
            let scan_response: RedisResult<(ScanStateRC, Vec<Value>)> = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await;
            if scan_response.is_err() {
                println!("error: {scan_response:?}");
            }
            let (next_cursor, scan_keys) = scan_response.unwrap();
            scan_state_rc = next_cursor;
            keys.extend(scan_keys.into_iter().map(|v| from_redis_value(&v).unwrap()));
            if scan_state_rc.is_finished() {
                break;
            }
            if count == 5 {
                for replica in replicas.iter() {
                    let mut failover_cmd = cmd("CLUSTER");
                    let _: RedisResult<Value> = connection
                        .route_command(
                            failover_cmd.arg("FAILOVER").arg("TAKEOVER"),
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                host: replica[1].clone(),
                                port: replica[2].parse::<u16>().unwrap(),
                            }),
                        )
                        .await;
                    let ready = cluster
                        .wait_for_connection_is_ready(&RoutingInfo::SingleNode(
                            SingleNodeRoutingInfo::ByAddress {
                                host: replica[1].clone(),
                                port: replica[2].parse::<u16>().unwrap(),
                            },
                        ))
                        .await;
                    match ready {
                        Ok(_) => {}
                        Err(e) => {
                            println!("error: {e:?}");
                            break;
                        }
                    }
                }

                for master in masters.iter() {
                    for replica in replicas.clone() {
                        let mut forget_cmd = cmd("CLUSTER");
                        forget_cmd.arg("FORGET").arg(master[0].clone());
                        let _: RedisResult<Value> = connection
                            .route_command(
                                &forget_cmd,
                                RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                    host: replica[1].clone(),
                                    port: replica[2].parse::<u16>().unwrap(),
                                }),
                            )
                            .await;
                    }
                }
                for master in masters.iter() {
                    let mut shut_cmd = cmd("SHUTDOWN");
                    shut_cmd.arg("NOSAVE");
                    let _ = connection
                        .route_command(
                            &shut_cmd,
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                host: master[1].clone(),
                                port: master[2].parse::<u16>().unwrap(),
                            }),
                        )
                        .await;
                    let ready = cluster
                        .wait_for_fail_to_finish(&RoutingInfo::SingleNode(
                            SingleNodeRoutingInfo::ByAddress {
                                host: master[1].clone(),
                                port: master[2].parse::<u16>().unwrap(),
                            },
                        ))
                        .await;
                    match ready {
                        Ok(_) => {}
                        Err(e) => {
                            println!("error: {e:?}");
                            break;
                        }
                    }
                }
                for replica in replicas.iter() {
                    let ready = cluster
                        .wait_for_connection_is_ready(&RoutingInfo::SingleNode(
                            SingleNodeRoutingInfo::ByAddress {
                                host: replica[1].clone(),
                                port: replica[2].parse::<u16>().unwrap(),
                            },
                        ))
                        .await;
                    match ready {
                        Ok(_) => {}
                        Err(e) => {
                            println!("error: {e:?}");
                            break;
                        }
                    }
                }
                cluster_nodes = cluster.get_cluster_nodes().await;
                let new_slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
                assert_ne!(slot_distribution, new_slot_distribution);
            }
        }
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        assert_eq!(keys, expected_keys);
    }

    #[tokio::test]
    // Test cluster scan with killing all replicas during scan
    async fn test_async_cluster_scan_with_all_replicas_down() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            6,
            1,
            |builder| {
                builder
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
                    .retries(1)
            },
            false,
        );

        let mut connection = cluster.async_connection(None).await;

        let mut expected_keys: Vec<String> = Vec::new();

        for server in cluster.cluster.servers.iter() {
            let address = server.addr.clone().to_string();
            let host_and_port = address.split(':');
            let host = host_and_port.clone().next().unwrap().to_string();
            let port = host_and_port
                .clone()
                .next_back()
                .unwrap()
                .parse::<u16>()
                .unwrap();
            let ready = cluster
                .wait_for_connection_is_ready(&RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::ByAddress { host, port },
                ))
                .await;
            match ready {
                Ok(_) => {}
                Err(e) => {
                    println!("error: {e:?}");
                    break;
                }
            }
        }

        let cluster_nodes = cluster.get_cluster_nodes().await;

        let replicas = cluster.get_replicas(&cluster_nodes).await;

        for i in 0..1000 {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
        }
        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        let mut count = 0;
        loop {
            count += 1;
            let scan_response: RedisResult<(ScanStateRC, Vec<Value>)> = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await;
            if scan_response.is_err() {
                println!("error: {scan_response:?}");
            }
            let (next_cursor, scan_keys) = scan_response.unwrap();
            scan_state_rc = next_cursor;
            keys.extend(scan_keys.into_iter().map(|v| from_redis_value(&v).unwrap()));
            if scan_state_rc.is_finished() {
                break;
            }
            if count == 5 {
                for replica in replicas.iter() {
                    let mut shut_cmd = cmd("SHUTDOWN");
                    shut_cmd.arg("NOSAVE");
                    let ready: RedisResult<Value> = connection
                        .route_command(
                            &shut_cmd,
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                host: replica[1].clone(),
                                port: replica[2].parse::<u16>().unwrap(),
                            }),
                        )
                        .await;
                    match ready {
                        Ok(_) => {}
                        Err(e) => {
                            println!("error: {e:?}");
                            break;
                        }
                    }
                }
                let new_cluster_nodes = cluster.get_cluster_nodes().await;
                assert_ne!(cluster_nodes, new_cluster_nodes);
            }
        }
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        assert_eq!(keys, expected_keys);
    }
    #[tokio::test]
    // Test cluster scan with setting keys for each iteration
    async fn test_async_cluster_scan_set_in_the_middle() {
        let cluster = TestClusterContext::new(3, 0);
        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();
        let mut i = 0;
        // Set some keys
        loop {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
            i += 1;
            if i == 1000 {
                break;
            }
        }
        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        loop {
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>(); // Change the type of `keys` to `Vec<String>`
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
            let key = format!("key{i}");
            i += 1;
            let res: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            assert!(res.is_ok());
        }
        // Check if all keys were scanned
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        for key in expected_keys.iter() {
            assert!(keys.contains(key));
        }
        assert!(keys.len() >= expected_keys.len());
    }

    #[tokio::test]
    // Test cluster scan with deleting keys for each iteration
    async fn test_async_cluster_scan_dell_in_the_middle() {
        let cluster = TestClusterContext::new(3, 0);

        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();
        let mut i = 0;
        // Set some keys
        loop {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
            i += 1;
            if i == 1000 {
                break;
            }
        }
        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        loop {
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>(); // Change the type of `keys` to `Vec<String>`
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
            i -= 1;
            let key = format!("key{i}");

            let res: Result<(), redis::RedisError> = redis::cmd("del")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            assert!(res.is_ok());
            expected_keys.remove(i as usize);
        }
        // Check if all keys were scanned
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        for key in expected_keys.iter() {
            assert!(keys.contains(key));
        }
        assert!(keys.len() >= expected_keys.len());
    }

    #[tokio::test]
    // Testing cluster scan with Pattern option
    async fn test_async_cluster_scan_with_pattern() {
        let cluster = TestClusterContext::new(3, 0);
        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();
        let mut i = 0;
        // Set some keys
        loop {
            let key = format!("key:pattern:{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
            let non_relevant_key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&non_relevant_key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            i += 1;
            if i == 500 {
                break;
            }
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        loop {
            let cluster_scan_args = ClusterScanArgs::builder()
                .with_match_pattern("key:pattern:*")
                .allow_non_covered_slots(false)
                .build();

            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, cluster_scan_args)
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        // Check if all keys were scanned
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        for key in expected_keys.iter() {
            assert!(keys.contains(key));
        }
        assert_eq!(keys.len(), expected_keys.len());
    }

    #[tokio::test]
    // Testing cluster scan with TYPE option
    async fn test_async_cluster_scan_with_type() {
        let cluster = TestClusterContext::new(3, 0);
        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();
        let mut i = 0;
        // Set some keys
        loop {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SADD")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
            let key = format!("key-that-is-not-set{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            i += 1;
            if i == 500 {
                break;
            }
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        loop {
            let cluster_scan_args = ClusterScanArgs::builder()
                .with_object_type(ObjectType::Set)
                .allow_non_covered_slots(false)
                .build();

            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, cluster_scan_args)
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        // Check if all keys were scanned
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        for key in expected_keys.iter() {
            assert!(keys.contains(key));
        }
        assert_eq!(keys.len(), expected_keys.len());
    }

    #[tokio::test]
    // Testing cluster scan with COUNT option
    async fn test_async_cluster_scan_with_count() {
        let cluster = TestClusterContext::new(3, 0);
        let mut connection = cluster.async_connection(None).await;
        let mut expected_keys: Vec<String> = Vec::new();
        let mut i = 0;
        // Set some keys
        loop {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            expected_keys.push(key);
            i += 1;
            if i == 1000 {
                break;
            }
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        let mut comparing_times = 0;
        loop {
            let cluster_scan_args = ClusterScanArgs::builder()
                .with_count(100)
                .allow_non_covered_slots(false)
                .build();

            let cluster_scan_args_no_count = ClusterScanArgs::builder()
                .allow_non_covered_slots(false)
                .build();

            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc.clone(), cluster_scan_args)
                .await
                .unwrap();

            let (_, scan_without_count_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, cluster_scan_args_no_count)
                .await
                .unwrap();

            if !scan_keys.is_empty() && !scan_without_count_keys.is_empty() {
                assert!(scan_keys.len() >= scan_without_count_keys.len());
                comparing_times += 1;
            }

            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>();
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        assert!(comparing_times > 0);
        // Check if all keys were scanned
        keys.sort();
        keys.dedup();
        expected_keys.sort();
        expected_keys.dedup();
        // check if all keys were scanned
        for key in expected_keys.iter() {
            assert!(keys.contains(key));
        }
        assert_eq!(keys.len(), expected_keys.len());
    }

    #[tokio::test]
    // Testing cluster scan when connection fails in the middle and we get an error
    // then cluster up again and scanning can continue without any problem
    async fn test_async_cluster_scan_failover() {
        let mut cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(1),
            false,
        );
        let mut connection = cluster.async_connection(None).await;
        let mut i = 0;
        loop {
            let key = format!("key{i}");
            let _: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            i += 1;
            if i == 1000 {
                break;
            }
        }
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        let mut count = 0;
        loop {
            count += 1;
            let scan_response: RedisResult<(ScanStateRC, Vec<Value>)> = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await;
            if scan_response.is_err() {
                println!("error: {scan_response:?}");
            }
            let (next_cursor, scan_keys) = scan_response.unwrap();
            scan_state_rc = next_cursor;
            keys.extend(scan_keys.into_iter().map(|v| from_redis_value(&v).unwrap()));
            if scan_state_rc.is_finished() {
                break;
            }
            if count == 5 {
                // The old connection keeps retrying these addresses, so the cluster must come back on them.
                let ports = cluster.cluster.reserve_ports_for_restart();
                drop(cluster);
                let scan_response: RedisResult<(ScanStateRC, Vec<Value>)> = tokio::time::timeout(
                    Duration::from_secs(10),
                    connection.cluster_scan(scan_state_rc.clone(), ClusterScanArgs::default()),
                )
                .await
                .expect("cluster_scan did not return after the cluster went down");
                assert!(scan_response.is_err());
                cluster = TestClusterContext::restart_on_ports(
                    ports,
                    0,
                    |builder| builder.retries(1),
                    false,
                );
                break;
            };
        }
        connection = cluster.async_connection(None).await;
        loop {
            let scan_response: RedisResult<(ScanStateRC, Vec<Value>)> = connection
                .cluster_scan(scan_state_rc, ClusterScanArgs::default())
                .await;
            if scan_response.is_err() {
                println!("error: {scan_response:?}");
            }
            let (next_cursor, scan_keys) = scan_response.unwrap();
            scan_state_rc = next_cursor;
            keys.extend(scan_keys.into_iter().map(|v| from_redis_value(&v).unwrap()));
            if scan_state_rc.is_finished() {
                break;
            }
        }
    }

    #[tokio::test]
    /// Test a case where a node is killed, key set into the cluster, and the client is still able to scan all keys
    async fn test_async_cluster_scan_uncovered_slots_of_missing_node() {
        // Create a cluster with 3 nodes
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0),
            false,
        );
        let mut connection = cluster.async_connection(None).await;

        let mut config_cmd = cmd("CONFIG");
        config_cmd
            .arg("SET")
            .arg("cluster-require-full-coverage")
            .arg("no");
        let _: RedisResult<Value> = connection
            .route_command(
                &config_cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await;
        // Kill one node
        let mut cluster_nodes = cluster.get_cluster_nodes().await;
        let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
        let killed_node_routing = cluster.kill_one_node(slot_distribution.clone(), None).await;
        let ready = cluster.wait_for_fail_to_finish(&killed_node_routing).await;
        match ready {
            Ok(_) => {}
            Err(e) => {
                println!("error: {e:?}");
            }
        }

        // Compare slot distribution before and after killing a node
        cluster_nodes = cluster.get_cluster_nodes().await;
        let new_slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
        assert_ne!(slot_distribution, new_slot_distribution);
        let mut excepted_keys: Vec<String> = vec![];
        // Set some keys
        for i in 0..100 {
            let key = format!("key{i}");
            let res: Result<(), redis::RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
            if res.is_ok() {
                excepted_keys.push(key);
            }
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        let args = ClusterScanArgs::builder()
            .allow_non_covered_slots(true)
            .build();
        loop {
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = connection
                .cluster_scan(scan_state_rc, args.clone())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>(); // Change the type of `keys` to `Vec<String>`
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        // Check if all keys available scanned
        keys.sort();
        keys.dedup();
        excepted_keys.sort();
        excepted_keys.dedup();
        for key in excepted_keys.iter() {
            assert!(keys.contains(key));
        }
        assert!(!keys.is_empty());
    }

    #[tokio::test]
    /// Test scanning after killing a node and compare with "KEYS *" from remaining nodes
    async fn test_async_cluster_scan_after_node_killed() {
        // Create a cluster with 3 nodes
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0),
            false,
        );
        let mut connection = cluster.async_connection(None).await;

        // Set cluster-require-full-coverage to no
        let mut config_cmd = cmd("CONFIG");
        config_cmd
            .arg("SET")
            .arg("cluster-require-full-coverage")
            .arg("no");
        let _: RedisResult<Value> = connection
            .route_command(
                &config_cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await;

        for i in 0..100 {
            let key = format!("key{i}");
            let _res: RedisResult<()> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
        }

        // Kill one node
        let cluster_nodes = cluster.get_cluster_nodes().await;
        let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
        let killed_node_routing = cluster.kill_one_node(slot_distribution.clone(), None).await;
        let ready = cluster.wait_for_fail_to_finish(&killed_node_routing).await;
        match ready {
            Ok(_) => {}
            Err(e) => {
                println!("error: {e:?}");
            }
        }

        // Scan the keys
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        let args = ClusterScanArgs::builder()
            .allow_non_covered_slots(true)
            .build();
        // A page can still go to the killed node. With `retries(0)` it fails when the scan's
        // topology check also queries the killed node, so retry it with the same cursor.
        let mut failed_pages = 0;
        loop {
            let (next_cursor, scan_keys): (ScanStateRC, Vec<Value>) = match connection
                .cluster_scan(scan_state_rc.clone(), args.clone())
                .await
            {
                Ok(page) => page,
                Err(err)
                    if failed_pages < 10
                        && matches!(
                            err.kind(),
                            redis::ErrorKind::IoError
                                | redis::ErrorKind::FatalSendError
                                | redis::ErrorKind::ConnectionNotFoundForRoute
                                | redis::ErrorKind::AllConnectionsUnavailable
                        ) =>
                {
                    failed_pages += 1;
                    continue;
                }
                Err(err) => panic!("cluster_scan failed: {err}"),
            };
            scan_state_rc = next_cursor;
            let mut scan_keys = scan_keys
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect::<Vec<String>>(); // Change the type of `keys` to `Vec<String>`
            keys.append(&mut scan_keys);
            if scan_state_rc.is_finished() {
                break;
            }
        }

        // Get keys from remaining nodes using "KEYS *"
        let mut keys_from_keys_command: Vec<String> = Vec::new();
        let key_res: RedisResult<Value> = connection
            .route_command(
                cmd("KEYS").arg("*"),
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(ResponsePolicy::CombineArrays),
                )),
            )
            .await;
        if let Ok(value) = key_res {
            let values: Vec<Value> = from_redis_value(&value).unwrap();
            keys_from_keys_command
                .extend(values.into_iter().map(|v| from_redis_value(&v).unwrap()));
        }

        // Sort and dedup keys
        keys.sort();
        keys.dedup();
        keys_from_keys_command.sort();
        keys_from_keys_command.dedup();

        // Check if scanned keys match keys from "KEYS *"
        assert_eq!(keys, keys_from_keys_command);
    }

    #[tokio::test]
    /// Killing the node that owns the last unscanned slots while the scan is on it ends the
    /// scan, instead of starting it over from slot 0 and returning every earlier key again.
    async fn test_async_cluster_scan_finishes_when_last_node_is_killed_mid_scan() {
        // Use the glide client's 3 retries. With the builder's default of 16,
        // `wait_for_fail_to_finish` backs off on the killed node for minutes.
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(3),
            false,
        );
        let mut connection = cluster.async_connection(None).await;
        let mut config_cmd = cmd("CONFIG");
        config_cmd
            .arg("SET")
            .arg("cluster-require-full-coverage")
            .arg("no");
        let _: Value = connection
            .route_command(
                &config_cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();
        for i in 0..1000 {
            let _: () = cmd("SET")
                .arg(format!("key{i}"))
                .arg("value")
                .query_async(&mut connection)
                .await
                .unwrap();
        }
        let slot_distribution =
            cluster.get_slots_ranges_distribution(&cluster.get_cluster_nodes().await);
        let last_node_slots = slot_distribution
            .iter()
            .find(|(_, _, _, ranges)| ranges.iter().any(|range| range[1] == 16383))
            .map(|(_, _, _, ranges)| ranges.clone())
            .unwrap();
        let on_last_node = |key: &str| {
            let slot = redis::cluster_topology::get_slot(key.as_bytes());
            last_node_slots
                .iter()
                .any(|range| range[0] <= slot && slot <= range[1])
        };

        let args = ClusterScanArgs::builder()
            .with_count(10)
            .allow_non_covered_slots(true)
            .build();
        let mut scan_state_rc = ScanStateRC::new();
        let mut keys: Vec<String> = Vec::new();
        let mut killed = false;
        loop {
            let (next_cursor, page) = connection
                .cluster_scan(scan_state_rc, args.clone())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            let page: Vec<String> = page
                .into_iter()
                .map(|v| from_redis_value(&v).unwrap())
                .collect();
            // The page came from the last node and the cursor is not finished, so the scan is on it.
            if !killed && !scan_state_rc.is_finished() && page.iter().any(|k| on_last_node(k)) {
                let killed_node_routing = cluster
                    .kill_one_node(slot_distribution.clone(), Some(16383))
                    .await;
                cluster
                    .wait_for_fail_to_finish(&killed_node_routing)
                    .await
                    .unwrap();
                killed = true;
            }
            keys.extend(page);
            if scan_state_rc.is_finished() {
                break;
            }
        }
        assert!(killed);
        let returned = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(
            returned,
            keys.len(),
            "the scan returned keys more than once"
        );
    }

    #[tokio::test]
    /// Test scanning with allow_non_covered_slots as false after killing a node
    async fn test_async_cluster_scan_uncovered_slots_fail() {
        // Create a cluster with 3 nodes
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0),
            false,
        );
        let mut connection = cluster.async_connection(None).await;

        // Kill one node
        let cluster_nodes = cluster.get_cluster_nodes().await;
        let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
        let killed_node_routing = cluster.kill_one_node(slot_distribution.clone(), None).await;
        let ready = cluster.wait_for_fail_to_finish(&killed_node_routing).await;
        match ready {
            Ok(_) => {}
            Err(e) => {
                println!("error: {e:?}");
            }
        }

        for i in 0..100 {
            let key = format!("key{i}");
            let _res: RedisResult<()> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
        }

        // Try scanning with allow_non_covered_slots as false
        let mut scan_state_rc = ScanStateRC::new();
        let mut had_error = false;
        loop {
            let result = connection
                .cluster_scan(scan_state_rc.clone(), ClusterScanArgs::default())
                .await;

            match result {
                Ok((next_cursor, _)) => {
                    scan_state_rc = next_cursor;
                    if scan_state_rc.is_finished() {
                        break;
                    }
                }
                Err(e) => {
                    had_error = true;
                    assert_eq!(e.kind(), redis::ErrorKind::NotAllSlotsCovered);
                    break;
                }
            }
        }

        assert!(had_error);
    }
}
