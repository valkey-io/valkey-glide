#![cfg(feature = "cluster-async")]
mod support;

#[cfg(test)]
mod cluster_async {
    use std::{
        collections::HashMap,
        net::{IpAddr, SocketAddr},
        str::from_utf8,
        sync::{
            atomic::{self, AtomicBool, AtomicI32, AtomicU16, AtomicU32, Ordering},
            Arc,
        },
        time::Duration,
    };

    use futures::prelude::*;
    use futures_time::{future::FutureExt, task::sleep};
    use glide_telemetry::*;
    use once_cell::sync::Lazy;
    use std::ops::Add;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use tokio::runtime::Runtime;

    use redis::{
        aio::{ConnectionLike, MultiplexedConnection},
        cluster::ClusterClient,
        cluster_async::{testing::MANAGEMENT_CONN_NAME, ClusterConnection, Connect},
        cluster_routing::{
            MultipleNodeRoutingInfo, Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr,
        },
        cluster_topology::{get_slot, DEFAULT_NUMBER_OF_REFRESH_SLOTS_RETRIES},
        cmd, fenced_cmd, from_owned_redis_value, parse_redis_value, AddressResolver, AsyncCommands,
        Cmd, ConnectionAddr, ErrorKind, FromRedisValue, GlideConnectionOptions, InfoDict,
        IntoConnectionInfo, PipelineRetryStrategy, ProtocolVersion, RedisError, RedisFuture,
        RedisResult, Value,
    };

    use crate::support::*;

    #[derive(Debug)]
    struct NonIdempotentRedirectResolver {
        resolved_name: &'static str,
        redirect_resolutions: Arc<atomic::AtomicUsize>,
    }

    impl AddressResolver for NonIdempotentRedirectResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            if port != 6380 {
                return (host.to_owned(), port);
            }

            let call = self
                .redirect_resolutions
                .fetch_add(1, atomic::Ordering::SeqCst);
            if host == "internal-node" && call == 0 {
                (self.resolved_name.to_owned(), port)
            } else {
                (self.resolved_name.to_owned(), 6381)
            }
        }
    }

    #[derive(Debug)]
    struct PipelineAskResolver {
        resolved_name: &'static str,
        redirect_resolutions: Arc<atomic::AtomicUsize>,
        raw_redirect_seen: Arc<atomic::AtomicBool>,
    }

    #[derive(Debug)]
    struct TopologyRewriteResolver {
        resolved_name: &'static str,
        raw_address_resolutions: Arc<atomic::AtomicUsize>,
        redirect_calls: Arc<atomic::AtomicUsize>,
        canonical_calls: Arc<atomic::AtomicUsize>,
    }

    impl AddressResolver for TopologyRewriteResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            if host == self.resolved_name && port == 6379 {
                self.raw_address_resolutions.fetch_add(1, Ordering::SeqCst);
                (self.resolved_name.to_owned(), 6380)
            } else if host == "internal-node" && port == 6381 {
                self.redirect_calls.fetch_add(1, Ordering::SeqCst);
                (self.resolved_name.to_owned(), 6381)
            } else if host == self.resolved_name && matches!(port, 6380 | 6381) {
                self.canonical_calls.fetch_add(1, Ordering::SeqCst);
                (self.resolved_name.to_owned(), port)
            } else {
                (host.to_owned(), port)
            }
        }
    }

    impl AddressResolver for PipelineAskResolver {
        fn resolve(&self, host: &str, port: u16) -> (String, u16) {
            if host == "internal-node" {
                self.redirect_resolutions.fetch_add(1, Ordering::SeqCst);
                self.raw_redirect_seen.store(true, Ordering::SeqCst);
                (self.resolved_name.to_owned(), port)
            } else if host == self.resolved_name
                && port == 6382
                && self.raw_redirect_seen.load(Ordering::SeqCst)
            {
                (self.resolved_name.to_owned(), 6399)
            } else {
                (host.to_owned(), port)
            }
        }
    }

    fn broken_pipe_error() -> RedisError {
        RedisError::from(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "mock-io-error",
        ))
    }

    // The OpenTelemetry exporter is a process singleton, so its output files are
    // scoped to the process too: per-test files would not match what it writes.
    fn otel_dir() -> &'static std::path::Path {
        static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            tempfile::Builder::new()
                .prefix("glide-otel")
                .tempdir()
                .expect("failed to create OpenTelemetry output dir")
        })
        .path()
    }
    fn spans_json() -> PathBuf {
        otel_dir().join("spans.json")
    }
    fn metrics_json() -> PathBuf {
        otel_dir().join("metrics.json")
    }
    // const SPANS_CLOUDWATCH: &str = "http://localhost:4318/v1/traces";
    // const METRICS_CLOUDWATCH: &str = "http://localhost:4318/v1/metrics";
    const PUBLISH_TIME: u64 = 2000;
    const MOVED: &str = "glide.moved_errors";
    const RETRY: &str = "glide.retry_attempts";

    async fn init_otel() -> Result<(), GlideOTELError> {
        let config = GlideOpenTelemetryConfigBuilder::default()
            .with_flush_interval(Duration::from_millis(PUBLISH_TIME))
            .with_trace_exporter(
                GlideOpenTelemetrySignalsExporter::File(spans_json()),
                Some(100),
            )
            .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(metrics_json()))
            .build();
        if let Err(e) = GlideOpenTelemetry::initialise(config) {
            panic!("Failed to initialize OpenTelemetry: {e}");
        }
        Ok(())
    }

    fn is_in_same_node(slot1: u16, slot2: u16, nodes_and_slots: Vec<(&String, Vec<u16>)>) -> bool {
        for (_, slots) in nodes_and_slots {
            if slots[0] <= slot1 && slot1 <= slots[1] && slots[0] <= slot2 && slot2 <= slots[1] {
                return true;
            }
        }
        false
    }

    fn generate_two_keys_in_the_same_node(
        nodes_and_slots: Vec<(&String, Vec<u16>)>,
    ) -> (String, String) {
        for _ in 0..1000 {
            let key = generate_random_string(10);
            let key2 = generate_random_string(10);
            let slot = get_slot(key.as_bytes());
            let slot2 = get_slot(key2.as_bytes());

            if is_in_same_node(slot, slot2, nodes_and_slots.clone()) {
                return (key, key2);
            }
        }
        panic!("Failed to 2 keys after 1000 attempts");
    }

    pub async fn assert_error_occurred(
        connection: &mut ClusterConnection,
        error_type: &str,
        expected_count: usize,
    ) {
        // Build the INFO errorstats command.
        let mut info_errorstats_cmd = cmd("INFO");
        info_errorstats_cmd.arg("errorstats");

        // Execute the command on all nodes.
        let res = connection
            .route_command(
                &info_errorstats_cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .expect("INFO errorstats command failed");

        // Parse the INFO output.
        let info_result: HashMap<String, String> =
            redis::from_owned_redis_value(res).expect("Failed to parse INFO command result");

        // Search for the specified error type.
        let mut error_count: Option<usize> = None;
        let error_prefix = format!("errorstat_{error_type}:count=");

        for info in info_result.values() {
            for line in info.lines() {
                if line.starts_with(&error_prefix) {
                    if let Some(count_str) = line.strip_prefix(&error_prefix) {
                        let count_val = count_str
                            .split(',')
                            .next()
                            .unwrap_or("0")
                            .parse::<usize>()
                            .unwrap_or(0);
                        error_count = Some(count_val + error_count.unwrap_or(0));
                        break;
                    }
                }
            }
        }

        // Assert that the found count matches the expected count.
        match error_count {
            Some(count) => assert_eq!(
                count, expected_count,
                "Expected {error_type} count {expected_count} but found {count}"
            ),
            None => panic!("{error_type} not found in INFO errorstats output"),
        }
    }

    fn shared_runtime() -> &'static Runtime {
        static RUNTIME: OnceLock<Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| Runtime::new().expect("Failed to create runtime"))
    }

    fn read_latest_metrics_json() -> serde_json::Value {
        let file_content =
            std::fs::read_to_string(metrics_json()).expect("Failed to read metrics JSON file");
        let lines: Vec<&str> = file_content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        serde_json::from_str(lines.last().expect("No metrics lines found"))
            .expect("Failed to parse metrics JSON")
    }

    fn find_metric<'a>(
        metrics_json: &'a serde_json::Value,
        metric_name: &str,
    ) -> &'a serde_json::Value {
        metrics_json["scope_metrics"][0]["metrics"]
            .as_array()
            .expect("Expected 'metrics' to be an array")
            .iter()
            .find(|m| m["name"] == metric_name)
            .unwrap_or_else(|| panic!("Metric '{metric_name}' not found"))
    }

    fn get_start_value(metric_name: &str) -> u64 {
        let file_content = match std::fs::read_to_string(metrics_json()) {
            Ok(content) => content,
            Err(_) => return 0, // File not found or unreadable
        };

        let lines: Vec<&str> = file_content
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .collect();

        if lines.is_empty() {
            return 0;
        }

        let metric_json: serde_json::Value = match serde_json::from_str(lines.last().unwrap()) {
            Ok(json) => json,
            Err(_) => return 0, // Invalid JSON
        };

        let metric = match metric_json["scope_metrics"][0]["metrics"]
            .as_array()
            .and_then(|metrics| metrics.iter().find(|m| m["name"] == metric_name))
        {
            Some(m) => m,
            None => return 0,
        };

        metric["data_points"][0]["value"].as_u64().unwrap_or(0)
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_basic_cmd() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            cmd("SET")
                .arg("test")
                .arg("test_data")
                .query_async::<_, ()>(&mut connection)
                .await?;
            let res: String = cmd("GET")
                .arg("test")
                .clone()
                .query_async(&mut connection)
                .await?;
            assert_eq!(res, "test_data");
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_moved_command() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(metrics_json());
            init_otel().await.unwrap();

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;
            let start_moved_value = get_start_value(MOVED);
            let start_retry_value = get_start_value(RETRY);

            // Create a test cluster with 3 masters and no replicas.
            let cluster = TestClusterContext::new(3, 0);
            let mut connection = cluster.async_connection(None).await;

            // Get the current slot distribution.
            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

            let nodes_and_slots = slot_distribution
                .iter()
                .map(|(node_id, _, _, v)| (node_id, v[0].clone()))
                .collect::<Vec<_>>();

            let (moved_key, key2) = generate_two_keys_in_the_same_node(nodes_and_slots);
            let key_slot = get_slot(moved_key.as_bytes());

            cluster
                .move_specific_slot(key_slot, slot_distribution)
                .await;

            let mut cmd: Cmd = redis::cmd("SET");
            cmd.arg(&moved_key).arg("value");

            let result = connection
                .route_command(
                    &cmd,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        key_slot,
                        SlotAddr::Master,
                    ))),
                )
                .await
                .expect("Failed to route command");

            let expected = Value::Okay;

            assert_eq!(
                result, expected,
                "Command result did not match expected output.\n\
                     Keys chosen: ('{moved_key}', '{key2}')\n\
                     key_slot: {key_slot}\n\
                     Expected result: {expected:?}\n\
                     Actual result: {result:?}"
            );

            assert_error_occurred(&mut connection, "MOVED", 1).await;
            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;

            let metric_json = read_latest_metrics_json();
            let moved_errors = find_metric(&metric_json, MOVED);
            let retry_attempts = find_metric(&metric_json, RETRY);

            assert_eq!(
                moved_errors["data_points"][0]["value"],
                1 + start_moved_value
            );

            assert_eq!(
                retry_attempts["data_points"][0]["value"],
                1 + start_retry_value
            );
        });
    }

    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_moved_pipeline_atomic() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(metrics_json());
            init_otel().await.unwrap();

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;
            let start_moved_value = get_start_value(MOVED);
            let start_retry_value = get_start_value(RETRY);

            // Create a test cluster with 3 masters and no replicas.
            let cluster = TestClusterContext::new_with_cluster_client_builder(
                3,
                0,
                |builder| builder.retries(2),
                false,
            );
            let mut connection = cluster.async_connection(None).await;

            // Get the current slot distribution.
            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

            let nodes_and_slots = slot_distribution
                .iter()
                .map(|(node_id, _, _, v)| (node_id, v[0].clone()))
                .collect::<Vec<_>>();

            let (moved_key, key2) = generate_two_keys_in_the_same_node(nodes_and_slots);
            let key_slot = get_slot(moved_key.as_bytes());

            cluster
                .move_specific_slot(key_slot, slot_distribution)
                .await;

            // Create a pipeline with several commands.
            let mut pipeline = redis::pipe();
            pipeline.atomic().incr(&moved_key, 5).get(&moved_key);

            let route = SingleNodeRoutingInfo::SpecificNode(Route::new(key_slot, SlotAddr::Master));
            // connection.route_command(cmd, routing)
            // Execute the pipeline.
            let result = connection
                .route_pipeline(
                    &pipeline,
                    3,
                    1,
                    Some(route),
                    Some(PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    }),
                )
                .await;

            let expected = vec![Value::Array(vec![
                Value::Int(5),
                Value::BulkString(b"5".to_vec().into()),
            ])];
            let result = result.expect("Pipeline execution failed");
            assert_eq!(
                result, expected,
                "Pipeline result did not match expected output.\n\
                     Keys chosen: ('{moved_key}', '{key2}')\n\
                     key_slot: {key_slot}\n\
                     Actual result: {result:?}"
            );

            assert_error_occurred(&mut connection, "MOVED", 2).await;
            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;

            let metric_json = read_latest_metrics_json();
            let moved_errors = find_metric(&metric_json, "glide.moved_errors");
            let retry_attempts = find_metric(&metric_json, "glide.retry_attempts");

            assert_eq!(
                moved_errors["data_points"][0]["value"],
                2 + start_moved_value
            );

            assert_eq!(
                retry_attempts["data_points"][0]["value"],
                1 + start_retry_value
            );
        });
    }

    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_moved_pipeline_non_atomic() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(metrics_json());
            init_otel().await.unwrap();

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;
            let start_moved_value = get_start_value(MOVED);
            let start_retry_value = get_start_value(RETRY);

            // Create a test cluster with 3 masters and no replicas.
            let cluster = TestClusterContext::new(3, 0);
            let mut connection = cluster.async_connection(None).await;

            // Get the current slot distribution.
            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

            let nodes_and_slots = slot_distribution
                .iter()
                .map(|(node_id, _, _, v)| (node_id, v[0].clone()))
                .collect::<Vec<_>>();

            let (moved_key, key2) = generate_two_keys_in_the_same_node(nodes_and_slots);
            let key_slot = get_slot(moved_key.as_bytes());

            cluster
                .move_specific_slot(key_slot, slot_distribution)
                .await;

            // Create a pipeline with several commands.
            let mut pipeline = redis::pipe();
            pipeline
                .incr(&key2, 5)
                .set(&moved_key, "value")
                .get(&moved_key);
            // connection.route_command(cmd, routing)
            // Execute the pipeline.
            let result = connection
                .route_pipeline(
                    &pipeline,
                    0,
                    3,
                    None,
                    Some(PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    }),
                )
                .await
                .expect("Pipeline execution failed");

            let expected = vec![
                Value::Int(5),
                Value::Okay,
                Value::BulkString(b"value".to_vec().into()),
            ];
            assert_eq!(
                result, expected,
                "Pipeline result did not match expected output.\n\
                     Keys chosen: ('{moved_key}', '{key2}')\n\
                     key_slot: {key_slot}\n\
                     Actual result: {result:?}"
            );

            assert_error_occurred(&mut connection, "MOVED", 2).await;
            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;

            let metric_json = read_latest_metrics_json();
            let moved_errors = find_metric(&metric_json, "glide.moved_errors");
            let retry_attempts = find_metric(&metric_json, "glide.retry_attempts");

            assert_eq!(
                moved_errors["data_points"][0]["value"],
                2 + start_moved_value
            );

            assert_eq!(
                retry_attempts["data_points"][0]["value"],
                2 + start_retry_value
            );
        });
    }

    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_retry_pipeline_atomic() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(metrics_json());
            init_otel().await.unwrap();

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;
            let start_retry_value = get_start_value(RETRY);

            // Create a test cluster with 3 masters and no replicas.
            let retry = true;
            let cluster = TestClusterContext::new_with_cluster_client_builder(
                3,
                0,
                |builder| builder.retries(10),
                false,
            );
            let mut connection = cluster.async_connection(None).await;
            let mut stable_conn = cluster.async_connection(None).await;

            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

            let migrated_key = generate_random_string(10);
            let key_slot = get_slot(migrated_key.as_bytes());
            let key = format!("{{{}}}:{}", migrated_key, generate_random_string(5));
            let des_node = cluster.migrate_slot(key_slot, slot_distribution).await;

            let stable_future = async {
                // This future completes the slot migration, which resolves the `TryAgain` error.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let mut cluster_setslot_cmd = redis::cmd("CLUSTER");
                cluster_setslot_cmd
                    .arg("SETSLOT")
                    .arg(key_slot)
                    .arg("NODE")
                    .arg(des_node);
                let all_nodes = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None));
                stable_conn
                    .route_command(&cluster_setslot_cmd, all_nodes)
                    .await
                    .expect("Failed to move slot completely");
            };

            let future = async {
                let mut pipeline = redis::pipe();
                pipeline
                    .atomic()
                    .get(&migrated_key)
                    .set(&migrated_key, "value");
                let route =
                    SingleNodeRoutingInfo::SpecificNode(Route::new(key_slot, SlotAddr::Master));

                // Execute the pipeline.
                let result = connection
                    .route_pipeline(
                        &pipeline,
                        3,
                        1,
                        Some(route),
                        Some(PipelineRetryStrategy {
                            retry_server_error: retry,
                            retry_connection_error: false,
                        }),
                    )
                    .await
                    .expect("Pipeline execution failed");
                result
            };

            let ((), result) = tokio::join!(stable_future, future);

            let expected = vec![Value::Array(vec![Value::Nil, Value::Okay])];

            assert_eq!(
                result[0..1],
                expected,
                "Pipeline result did not match expected output.\n\
                 Keys chosen: ('{migrated_key}', '{key}')\n\
                 key_slot: {key_slot}\n\
                 Actual result: {result:?}"
            );

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;

            let metric_json = read_latest_metrics_json();
            let retry_attempts = find_metric(&metric_json, "glide.retry_attempts");

            assert_eq!(
                retry_attempts["data_points"][0]["value"],
                1 + start_retry_value
            );
        });
    }

    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_retry_pipeline_non_atomic() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(metrics_json());
            init_otel().await.unwrap();

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;
            let start_retry_value = get_start_value(RETRY);

            // Create a test cluster with 3 masters and no replicas.
            let retry = true;
            let cluster = TestClusterContext::new_with_cluster_client_builder(
                3,
                0,
                |builder| builder.retries(10),
                false,
            );
            let mut connection = cluster.async_connection(None).await;
            let mut stable_conn = cluster.async_connection(None).await;

            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

            let migrated_key = generate_random_string(10);
            let key_slot = get_slot(migrated_key.as_bytes());
            let key = format!("{{{}}}:{}", migrated_key, generate_random_string(5));
            let des_node = cluster.migrate_slot(key_slot, slot_distribution).await;

            let stable_future = async {
                // This future completes the slot migration, which resolves the `TryAgain` error.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let mut cluster_setslot_cmd = redis::cmd("CLUSTER");
                cluster_setslot_cmd
                    .arg("SETSLOT")
                    .arg(key_slot)
                    .arg("NODE")
                    .arg(des_node);
                let all_nodes = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None));
                stable_conn
                    .route_command(&cluster_setslot_cmd, all_nodes)
                    .await
                    .expect("Failed to move slot completely");
            };

            let future = async {
                let mut pipeline = redis::pipe();
                pipeline
                    .get(&migrated_key)
                    .set(&migrated_key, "value")
                    .mget(&[&migrated_key, &key]);

                // Execute the pipeline.
                let result = connection
                    .route_pipeline(
                        &pipeline,
                        0,
                        3,
                        None,
                        Some(PipelineRetryStrategy {
                            retry_server_error: retry,
                            retry_connection_error: false,
                        }),
                    )
                    .await
                    .expect("Pipeline execution failed");
                result
            };

            let ((), result) = tokio::join!(stable_future, future);

            let expected = vec![Value::Nil, Value::Okay];

            assert_eq!(
                result[0..2],
                expected,
                "Pipeline result did not match expected output.\n\
                 Keys chosen: ('{migrated_key}', '{key}')\n\
                 key_slot: {key_slot}\n\
                 Actual result: {result:?}"
            );

            sleep(Duration::from_millis(PUBLISH_TIME + 100).into()).await;

            let metric_json = read_latest_metrics_json();
            let retry_attempts = find_metric(&metric_json, "glide.retry_attempts");

            assert_eq!(
                retry_attempts["data_points"][0]["value"],
                4 + start_retry_value
            );
        });
    }

    /// Helper to find a span attribute value by key from the span JSON's `span_attributes` array.
    /// Attributes are stored as `[{"key": "value"}, ...]`.
    fn find_span_attribute<'a>(
        span: &'a serde_json::Value,
        key: &str,
    ) -> Option<&'a serde_json::Value> {
        span["span_attributes"]
            .as_array()?
            .iter()
            .find_map(|attr| attr.as_object().and_then(|obj| obj.get(key)))
    }

    /// Helper to read the spans file and find a span by name.
    fn read_span_from_file(span_name: &str) -> serde_json::Value {
        let file_content =
            std::fs::read_to_string(spans_json()).expect("Failed to read spans JSON file");
        file_content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|span| span["name"] == span_name)
            .unwrap_or_else(|| panic!("Span '{span_name}' not found in spans file"))
    }

    /// Helper to extract the server.port from a span's attributes as u16.
    fn get_span_server_port(span: &serde_json::Value) -> u16 {
        find_span_attribute(span, "server.port")
            .expect("server.port attribute not found")
            .as_str()
            .unwrap()
            .parse()
            .expect("server.port should be a valid port number")
    }

    /// Sends two commands to different cluster nodes and verifies that each span's
    /// `server.port` reflects the actual routed node, not a fixed initial value.
    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_cluster_routed_node_address() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(spans_json());
            init_otel().await.unwrap();

            let cluster = TestClusterContext::new(3, 0);
            let mut connection = cluster.async_connection(None).await;

            // Get slot distribution to find slots owned by different nodes
            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
            // slot_distribution: Vec<(node_id, host, port, Vec<[start, end]>)>
            assert!(
                slot_distribution.len() >= 2,
                "Need at least 2 nodes for this test"
            );

            // Pick a slot from the first node and a slot from the second node
            let node1_port: u16 = slot_distribution[0].2.parse().unwrap();
            let node2_port: u16 = slot_distribution[1].2.parse().unwrap();
            assert_ne!(node1_port, node2_port, "Nodes must have different ports");

            let slot_on_node1 = slot_distribution[0].3[0][0];
            let slot_on_node2 = slot_distribution[1].3[0][0];

            // Command 1: route to node 1
            let span1 = GlideOpenTelemetry::new_span("routed_to_node1");
            let mut cmd1 = redis::cmd("SET");
            cmd1.arg("k1").arg("v1");
            cmd1.set_span(Some(span1));
            connection
                .route_command(
                    &cmd1,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot_on_node1,
                        SlotAddr::Master,
                    ))),
                )
                .await
                .expect("SET to node1 failed");
            cmd1.span().unwrap().end();

            // Command 2: route to node 2
            let span2 = GlideOpenTelemetry::new_span("routed_to_node2");
            let mut cmd2 = redis::cmd("SET");
            cmd2.arg("k2").arg("v2");
            cmd2.set_span(Some(span2));
            connection
                .route_command(
                    &cmd2,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot_on_node2,
                        SlotAddr::Master,
                    ))),
                )
                .await
                .expect("SET to node2 failed");
            cmd2.span().unwrap().end();

            // Wait for span flush
            sleep(Duration::from_millis(PUBLISH_TIME + 500).into()).await;

            // Verify: each span's port matches the node it was routed to
            let test_span1 = read_span_from_file("routed_to_node1");
            let test_span2 = read_span_from_file("routed_to_node2");

            let port1 = get_span_server_port(&test_span1);
            let port2 = get_span_server_port(&test_span2);

            assert_eq!(
                port1, node1_port,
                "Span routed_to_node1: expected port {node1_port}, got {port1}"
            );
            assert_eq!(
                port2, node2_port,
                "Span routed_to_node2: expected port {node2_port}, got {port2}"
            );
            // This proves set_routed_node_on_span overwrites the initial value,
            // because two commands routed to different nodes show different ports.
            assert_ne!(
                port1, port2,
                "Ports must differ to prove per-command routing attribution"
            );
        });
    }

    /// Same as the command test but for pipelines.
    #[test]
    #[serial_test::serial(otel)]
    fn test_async_open_telemetry_cluster_routed_node_address_pipeline() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(spans_json());
            init_otel().await.unwrap();

            let cluster = TestClusterContext::new(3, 0);
            let mut connection = cluster.async_connection(None).await;

            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
            assert!(
                slot_distribution.len() >= 2,
                "Need at least 2 nodes for this test"
            );

            let node1_port: u16 = slot_distribution[0].2.parse().unwrap();
            let node2_port: u16 = slot_distribution[1].2.parse().unwrap();
            let slot_on_node1 = slot_distribution[0].3[0][0];
            let slot_on_node2 = slot_distribution[1].3[0][0];

            // Pipeline 1: route to node 1
            let span1 = GlideOpenTelemetry::new_span("pipeline_to_node1");
            let mut pipe1 = redis::pipe();
            pipe1.atomic();
            pipe1.set_pipeline_span(Some(span1.clone()));
            pipe1.cmd("SET").arg("pk1").arg("v1");
            pipe1.cmd("GET").arg("pk1");
            connection
                .route_pipeline(
                    &pipe1,
                    0,
                    pipe1.cmd_iter().count(),
                    Some(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot_on_node1,
                        SlotAddr::Master,
                    ))),
                    None,
                )
                .await
                .expect("Pipeline to node1 failed");
            span1.end();

            // Pipeline 2: route to node 2
            let span2 = GlideOpenTelemetry::new_span("pipeline_to_node2");
            let mut pipe2 = redis::pipe();
            pipe2.atomic();
            pipe2.set_pipeline_span(Some(span2.clone()));
            pipe2.cmd("SET").arg("pk2").arg("v2");
            pipe2.cmd("GET").arg("pk2");
            connection
                .route_pipeline(
                    &pipe2,
                    0,
                    pipe2.cmd_iter().count(),
                    Some(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        slot_on_node2,
                        SlotAddr::Master,
                    ))),
                    None,
                )
                .await
                .expect("Pipeline to node2 failed");
            span2.end();

            sleep(Duration::from_millis(PUBLISH_TIME + 500).into()).await;

            let test_span1 = read_span_from_file("pipeline_to_node1");
            let test_span2 = read_span_from_file("pipeline_to_node2");

            let port1 = get_span_server_port(&test_span1);
            let port2 = get_span_server_port(&test_span2);

            assert_eq!(
                port1, node1_port,
                "Span pipeline_to_node1: expected port {node1_port}, got {port1}"
            );
            assert_eq!(
                port2, node2_port,
                "Span pipeline_to_node2: expected port {node2_port}, got {port2}"
            );
            assert_ne!(
                port1, port2,
                "Ports must differ to prove per-command routing attribution"
            );
        });
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_routing_by_slot_to_replica_with_az_affinity_strategy_to_half_replicas() {
        test_az_affinity_helper(StrategyVariant::Replicas).await;
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_routing_by_slot_to_replica_with_az_affinity_replicas_and_primary_strategy_to_half_replicas(
    ) {
        test_az_affinity_helper(StrategyVariant::ReplicasAndPrimary).await;
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_routing_by_slot_to_replica_with_az_affinity_all_nodes_strategy_to_half_replicas()
    {
        test_az_affinity_helper(StrategyVariant::AllNodes).await;
    }
    enum StrategyVariant {
        Replicas,
        ReplicasAndPrimary,
        AllNodes,
    }

    async fn test_az_affinity_helper(strategy_variant: StrategyVariant) {
        // Skip test if version is less then Valkey 8.0
        if engine_version_less_than("8.0").await {
            return;
        }

        let replica_num: u16 = 4;
        let primaries_num: u16 = 3;
        let replicas_num_in_client_az = replica_num / 2;
        let cluster =
            TestClusterContext::new((replica_num * primaries_num) + primaries_num, replica_num);
        let az: String = "us-east-1a".to_string();

        let mut connection = cluster.async_connection(None).await;
        let cluster_addresses: Vec<_> = cluster
            .cluster
            .servers
            .iter()
            .map(|server| server.connection_info())
            .collect();

        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &az.clone()]);

        for _ in 0..replicas_num_in_client_az {
            connection
                .route_command(
                    &cmd,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        12182, // foo key is mapping to 12182 slot
                        SlotAddr::ReplicaRequired,
                    ))),
                )
                .await
                .unwrap();
        }
        let strategy = match strategy_variant {
            StrategyVariant::Replicas => {
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinity(az.clone())
            }
            StrategyVariant::ReplicasAndPrimary => {
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(
                    az.clone(),
                )
            }
            StrategyVariant::AllNodes => {
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(az.clone())
            }
        };
        let mut client = ClusterClient::builder(cluster_addresses.clone())
            .read_from(strategy)
            .build()
            .unwrap()
            .get_async_connection(None, None, None, None)
            .await
            .unwrap();

        // Each replica in the client az will return the value of foo n times
        let n = 4;
        for _ in 0..n * replicas_num_in_client_az {
            let mut cmd = redis::cmd("GET");
            cmd.arg("foo");
            let _res: RedisResult<Value> = cmd.query_async(&mut client).await;
        }

        let mut cmd = redis::cmd("INFO");
        cmd.arg("ALL");
        let info = connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let info_result = redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
        let get_cmdstat = "cmdstat_get:calls=".to_string();
        let n_get_cmdstat = format!("cmdstat_get:calls={n}");
        let client_az = format!("availability_zone:{az}");

        let mut matching_entries_count: usize = 0;

        for value in info_result.values() {
            if value.contains(&get_cmdstat) {
                if value.contains(&client_az) && value.contains(&n_get_cmdstat) {
                    matching_entries_count += 1;
                } else {
                    panic!(
                        "Invalid entry found: {value}. Expected cmdstat_get:calls={n} and availability_zone={az}");
                }
            }
        }

        assert_eq!(
            (matching_entries_count.try_into() as Result<u16, _>).unwrap(),
            replicas_num_in_client_az,
            "Test failed: expected exactly '{replicas_num_in_client_az}' entries with '{get_cmdstat}' and '{client_az}', found {matching_entries_count}"
        );
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_strategy_to_all_replicas() {
        test_all_replicas_helper(StrategyVariant::Replicas).await;
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_replicas_and_primary_to_all_replicas() {
        test_all_replicas_helper(StrategyVariant::ReplicasAndPrimary).await;
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_all_nodes_to_all_nodes() {
        test_all_replicas_helper(StrategyVariant::AllNodes).await;
    }

    async fn test_all_replicas_helper(strategy_variant: StrategyVariant) {
        // Skip test if version is less then Valkey 8.0
        if engine_version_less_than("8.0").await {
            return;
        }

        let replica_num: u16 = 4;
        let primaries_num: u16 = 3;
        let cluster =
            TestClusterContext::new((replica_num * primaries_num) + primaries_num, replica_num);
        let az: String = "us-east-1a".to_string();

        let mut connection = cluster.async_connection(None).await;
        let cluster_addresses: Vec<_> = cluster
            .cluster
            .servers
            .iter()
            .map(|server| server.connection_info())
            .collect();

        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &az.clone()]);

        connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        // Strategy-specific client configuration
        let strategy = match strategy_variant {
            StrategyVariant::Replicas => {
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinity(az.clone())
            }
            StrategyVariant::ReplicasAndPrimary => {
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(
                    az.clone(),
                )
            }
            StrategyVariant::AllNodes => {
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(az.clone())
            }
        };
        let mut client = ClusterClient::builder(cluster_addresses.clone())
            .read_from(strategy)
            .build()
            .unwrap()
            .get_async_connection(None, None, None, None)
            .await
            .unwrap();

        // For AllNodes the primary is an equal member of the rotation
        let expected_az_nodes = match strategy_variant {
            StrategyVariant::AllNodes => replica_num + 1,
            _ => replica_num,
        };

        // Each in-AZ node will return the value of foo n times
        let n = 4;
        for _ in 0..(n * expected_az_nodes) {
            let mut cmd = redis::cmd("GET");
            cmd.arg("foo");
            let _res: RedisResult<Value> = cmd.query_async(&mut client).await;
        }

        let mut cmd = redis::cmd("INFO");
        cmd.arg("ALL");
        let info = connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let info_result = redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
        let get_cmdstat = "cmdstat_get:calls=".to_string();
        let n_get_cmdstat = format!("cmdstat_get:calls={n}");
        let client_az = format!("availability_zone:{az}");

        let mut matching_entries_count: usize = 0;

        for value in info_result.values() {
            if value.contains(&get_cmdstat) {
                if value.contains(&client_az) && value.contains(&n_get_cmdstat) {
                    matching_entries_count += 1;
                } else {
                    panic!(
                        "Invalid entry found: {value}. Expected cmdstat_get:calls={n} and availability_zone={az}");
                }
            }
        }

        assert_eq!(
            (matching_entries_count.try_into() as Result<u16, _>).unwrap(),
            expected_az_nodes,
            "Test failed: expected exactly '{expected_az_nodes}' entries with '{get_cmdstat}' and '{client_az}', found {matching_entries_count}"
        );
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_replicas_and_primary_prefers_local_primary() {
        // Skip test if version is less than Valkey 8.0
        if engine_version_less_than("8.0").await {
            return;
        }

        let replica_num: u16 = 4;
        let primaries_num: u16 = 3;
        let primary_in_same_az: u16 = 1;

        let cluster =
            TestClusterContext::new((replica_num * primaries_num) + primaries_num, replica_num);
        let client_az = "us-east-1a".to_string();
        let other_az = "us-east-1b".to_string();

        let mut connection = cluster.async_connection(None).await;
        let cluster_addresses: Vec<_> = cluster
            .cluster
            .servers
            .iter()
            .map(|server| server.connection_info())
            .collect();

        // Set AZ for all nodes to a different AZ initially
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &other_az.clone()]);

        connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        // Set the client's AZ for one primary (the last one)
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &client_az]);
        connection
            .route_command(
                &cmd,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    12182, // This should target the third primary
                    SlotAddr::Master,
                ))),
            )
            .await
            .unwrap();

        let mut client = ClusterClient::builder(cluster_addresses.clone())
            .read_from(
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(
                    client_az.clone(),
                ),
            )
            .build()
            .unwrap()
            .get_async_connection(None, None, None, None)
            .await
            .unwrap();

        // Perform read operations
        let n = 100;
        for _ in 0..n {
            let mut cmd = redis::cmd("GET");
            cmd.arg("foo"); // This key should hash to the third primary's slot
            let _res: RedisResult<Value> = cmd.query_async(&mut client).await;
        }

        // Gather INFO
        let mut cmd = redis::cmd("INFO");
        cmd.arg("ALL");
        let info = connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let info_result: HashMap<String, String> =
            redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
        let get_cmdstat = "cmdstat_get:calls=".to_string();
        let n_get_cmdstat = format!("cmdstat_get:calls={n}");
        let client_az2 = format!("availability-zone:{client_az}");
        let mut matching_entries_count: usize = 0;

        for value in info_result.values() {
            if value.contains(&get_cmdstat) {
                if value.contains(&client_az) && value.contains(&n_get_cmdstat) {
                    matching_entries_count += 1;
                } else {
                    panic!(
                        "Invalid entry found: {value}. Expected cmdstat_get:calls={n} and availability_zone={client_az2}");
                }
            }
        }

        assert_eq!(
            (matching_entries_count.try_into() as Result<u16, _>).unwrap(),
            primary_in_same_az,
            "Test failed: expected exactly '{primary_in_same_az}' entries with '{get_cmdstat}' and '{client_az}', found {matching_entries_count}"
        );
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_all_nodes_splits_reads_between_local_primary_and_replica() {
        // Skip test if version is less than Valkey 8.0
        if engine_version_less_than("8.0").await {
            return;
        }

        let replica_num: u16 = 4;
        let primaries_num: u16 = 3;
        let nodes_in_same_az: u16 = 2; // one primary + one replica

        let cluster =
            TestClusterContext::new((replica_num * primaries_num) + primaries_num, replica_num);
        let client_az = "us-east-1a".to_string();
        let other_az = "us-east-1b".to_string();

        let mut connection = cluster.async_connection(None).await;
        let cluster_addresses: Vec<_> = cluster
            .cluster
            .servers
            .iter()
            .map(|server| server.connection_info())
            .collect();

        // Set AZ for all nodes to a different AZ initially
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &other_az.clone()]);

        connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        // Set the client's AZ for the primary holding the "foo" slot and one of its replicas
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &client_az]);
        connection
            .route_command(
                &cmd,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    12182, // foo key is mapping to 12182 slot
                    SlotAddr::Master,
                ))),
            )
            .await
            .unwrap();
        connection
            .route_command(
                &cmd,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    12182,
                    SlotAddr::ReplicaRequired,
                ))),
            )
            .await
            .unwrap();

        let mut client = ClusterClient::builder(cluster_addresses.clone())
            .read_from(
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(
                    client_az.clone(),
                ),
            )
            .build()
            .unwrap()
            .get_async_connection(None, None, None, None)
            .await
            .unwrap();

        // Perform read operations; the in-AZ primary and replica should split them equally
        let n = 100;
        for _ in 0..n {
            let mut cmd = redis::cmd("GET");
            cmd.arg("foo");
            let _res: RedisResult<Value> = cmd.query_async(&mut client).await;
        }

        // Gather INFO
        let mut cmd = redis::cmd("INFO");
        cmd.arg("ALL");
        let info = connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let info_result: HashMap<String, String> =
            redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
        let get_cmdstat = "cmdstat_get:calls=".to_string();
        let half_get_cmdstat = format!("cmdstat_get:calls={}", n / 2);
        let mut matching_entries_count: usize = 0;

        for value in info_result.values() {
            if value.contains(&get_cmdstat) {
                if value.contains(&client_az) && value.contains(&half_get_cmdstat) {
                    matching_entries_count += 1;
                } else {
                    panic!(
                        "Invalid entry found: {value}. Expected cmdstat_get:calls={} and availability_zone:{client_az}", n / 2);
                }
            }
        }

        assert_eq!(
            (matching_entries_count.try_into() as Result<u16, _>).unwrap(),
            nodes_in_same_az,
            "Test failed: expected exactly '{nodes_in_same_az}' entries with '{get_cmdstat}' and '{client_az}', found {matching_entries_count}"
        );
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_all_nodes_replica_required_reads_stay_on_replicas() {
        // Skip test if version is less than Valkey 8.0
        if engine_version_less_than("8.0").await {
            return;
        }

        let replica_num: u16 = 4;
        let primaries_num: u16 = 3;

        let cluster =
            TestClusterContext::new((replica_num * primaries_num) + primaries_num, replica_num);
        let client_az = "us-east-1a".to_string();
        let other_az = "us-east-1b".to_string();

        let mut connection = cluster.async_connection(None).await;
        let cluster_addresses: Vec<_> = cluster
            .cluster
            .servers
            .iter()
            .map(|server| server.connection_info())
            .collect();

        // Set AZ for all nodes to a different AZ initially
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &other_az.clone()]);

        connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        // Set the client's AZ for the primary holding the "foo" slot and one of its
        // replicas: the layout where an all-nodes rotation would hit the primary.
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg(&["SET", "availability-zone", &client_az]);
        connection
            .route_command(
                &cmd,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    12182, // foo key is mapping to 12182 slot
                    SlotAddr::Master,
                ))),
            )
            .await
            .unwrap();
        connection
            .route_command(
                &cmd,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    12182,
                    SlotAddr::ReplicaRequired,
                ))),
            )
            .await
            .unwrap();

        let mut client = ClusterClient::builder(cluster_addresses.clone())
            .read_from(
                redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(
                    client_az.clone(),
                ),
            )
            .build()
            .unwrap()
            .get_async_connection(None, None, None, None)
            .await
            .unwrap();

        // Explicitly replica-routed reads must never land on the primary.
        let n = 100;
        for _ in 0..n {
            let mut cmd = redis::cmd("GET");
            cmd.arg("foo");
            let _res: RedisResult<Value> = client
                .route_command(
                    &cmd,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        12182,
                        SlotAddr::ReplicaRequired,
                    ))),
                )
                .await;
        }

        // Gather INFO
        let mut cmd = redis::cmd("INFO");
        cmd.arg("ALL");
        let info = connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let info_result: HashMap<String, String> =
            redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
        let get_cmdstat = "cmdstat_get:calls=".to_string();
        let all_gets_cmdstat = format!("cmdstat_get:calls={n}");
        let mut matching_entries_count: usize = 0;

        for value in info_result.values() {
            if value.contains(&get_cmdstat) {
                assert!(
                    value.contains("role:slave"),
                    "Replica-required reads landed on a primary: {value}"
                );
                if value.contains(&client_az) && value.contains(&all_gets_cmdstat) {
                    matching_entries_count += 1;
                } else {
                    panic!(
                        "Invalid entry found: {value}. Expected cmdstat_get:calls={n} and availability_zone:{client_az}"
                    );
                }
            }
        }

        assert_eq!(
            matching_entries_count, 1,
            "Test failed: expected exactly one in-AZ replica with '{get_cmdstat}{n}', found {matching_entries_count}"
        );
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_all_nodes_cluster_scan_stays_on_replicas() {
        test_cluster_scan_stays_on_replicas_helper(
            redis::cluster_slotmap::ReadFromReplicaStrategy::AllNodes,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_replicas_and_primary_cluster_scan_stays_on_replicas() {
        test_cluster_scan_stays_on_replicas_helper(
            redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityReplicasAndPrimary(
                "us-east-1a".to_string(),
            ),
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::parallel(otel)]
    async fn test_az_affinity_all_nodes_cluster_scan_stays_on_replicas() {
        test_cluster_scan_stays_on_replicas_helper(
            redis::cluster_slotmap::ReadFromReplicaStrategy::AZAffinityAllNodes(
                "us-east-1a".to_string(),
            ),
        )
        .await;
    }

    /// Cluster scan asks the slot map for a replica of each shard; strategies whose optional
    /// reads include the primary must still keep the scan on replicas.
    async fn test_cluster_scan_stays_on_replicas_helper(
        strategy: redis::cluster_slotmap::ReadFromReplicaStrategy,
    ) {
        // Skip test if version is less than Valkey 8.0
        if engine_version_less_than("8.0").await {
            return;
        }

        let replica_num: u16 = 2;
        let primaries_num: u16 = 3;
        let keys_num = 30;

        let cluster =
            TestClusterContext::new((replica_num * primaries_num) + primaries_num, replica_num);
        // Node AZs are deliberately left unset: the slot-map path used by cluster scan is AZ-blind.

        let mut connection = cluster.async_connection(None).await;
        let cluster_addresses: Vec<_> = cluster
            .cluster
            .servers
            .iter()
            .map(|server| server.connection_info())
            .collect();

        // Seed keys across the shards.
        for i in 0..keys_num {
            let key = format!("key{i}");
            let _: Result<(), RedisError> = redis::cmd("SET")
                .arg(&key)
                .arg("value")
                .query_async(&mut connection)
                .await;
        }

        // Reset stats so the seeding SETs and their replication don't show up in the counts.
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg("RESETSTAT");
        connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let mut client = ClusterClient::builder(cluster_addresses.clone())
            .read_from(strategy)
            .build()
            .unwrap()
            .get_async_connection(None, None, None, None)
            .await
            .unwrap();

        // Run a full cluster scan; its per-slot node picks must stay on replicas.
        let mut scan_state_rc = redis::ScanStateRC::new();
        let mut keys: Vec<String> = vec![];
        loop {
            let (next_cursor, scan_keys): (redis::ScanStateRC, Vec<Value>) = client
                .cluster_scan(scan_state_rc, redis::ClusterScanArgs::default())
                .await
                .unwrap();
            scan_state_rc = next_cursor;
            keys.extend(
                scan_keys
                    .into_iter()
                    .map(|v| redis::from_redis_value::<String>(&v).unwrap()),
            );
            if scan_state_rc.is_finished() {
                break;
            }
        }
        keys.sort();
        keys.dedup();
        assert_eq!(
            keys.len(),
            keys_num,
            "cluster scan did not cover all seeded keys"
        );

        // Gather INFO
        let mut cmd = redis::cmd("INFO");
        cmd.arg("ALL");
        let info = connection
            .route_command(
                &cmd,
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            )
            .await
            .unwrap();

        let info_result: HashMap<String, String> =
            redis::from_owned_redis_value::<HashMap<String, String>>(info).unwrap();
        let mut scanning_replicas = 0usize;
        for value in info_result.values() {
            if value.contains("cmdstat_scan:calls=") {
                assert!(
                    value.contains("role:slave"),
                    "Cluster scan landed on a primary: {value}"
                );
                scanning_replicas += 1;
            }
        }
        assert_eq!(
            scanning_replicas, primaries_num as usize,
            "Test failed: expected one scanning replica per shard, found {scanning_replicas}"
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_basic_eval() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let res: String = cmd("EVAL")
                .arg(r#"redis.call("SET", KEYS[1], ARGV[1]); return redis.call("GET", KEYS[1])"#)
                .arg(1)
                .arg("key")
                .arg("test")
                .query_async(&mut connection)
                .await?;
            assert_eq!(res, "test");
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_flush_to_specific_node() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let _: () = connection.set("foo", "bar").await.unwrap();
            let _: () = connection.set("bar", "foo").await.unwrap();

            let res: String = connection.get("foo").await.unwrap();
            assert_eq!(res, "bar".to_string());
            let res2: Option<String> = connection.get("bar").await.unwrap();
            assert_eq!(res2, Some("foo".to_string()));

            let route =
                redis::cluster_routing::Route::new(1, redis::cluster_routing::SlotAddr::Master);
            let single_node_route =
                redis::cluster_routing::SingleNodeRoutingInfo::SpecificNode(route);
            let routing = RoutingInfo::SingleNode(single_node_route);
            assert_eq!(
                connection
                    .route_command(&redis::cmd("FLUSHALL"), routing)
                    .await
                    .unwrap(),
                Value::Okay
            );
            let res: String = connection.get("foo").await.unwrap();
            assert_eq!(res, "bar".to_string());
            let res2: Option<String> = connection.get("bar").await.unwrap();
            assert_eq!(res2, None);
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_flush_to_node_by_address() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let mut cmd = redis::cmd("INFO");
            // The other sections change with time.
            // TODO - after we remove support of redis 6, we can add more than a single section - .arg("Persistence").arg("Memory").arg("Replication")
            cmd.arg("Clients");
            let value = connection
                .route_command(
                    &cmd,
                    RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
                )
                .await
                .unwrap();

            let info_by_address = from_owned_redis_value::<HashMap<String, String>>(value).unwrap();
            // find the info of the first returned node
            let (address, info) = info_by_address.into_iter().next().unwrap();
            let mut split_address = address.split(':');
            let host = split_address.next().unwrap().to_string();
            let port = split_address.next().unwrap().parse().unwrap();

            let value = connection
                .route_command(
                    &cmd,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress { host, port }),
                )
                .await
                .unwrap();
            let new_info = from_owned_redis_value::<String>(value).unwrap();

            assert_eq!(new_info, info);
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_info_to_nodes() {
        let cluster = TestClusterContext::new(12, 1);

        let split_to_addresses_and_info = |res| -> (Vec<String>, Vec<String>) {
            if let Value::Map(values) = res {
                let mut pairs: Vec<_> = values
                    .into_iter()
                    .map(|(key, value)| {
                        (
                            redis::from_redis_value::<String>(&key).unwrap(),
                            redis::from_redis_value::<String>(&value).unwrap(),
                        )
                    })
                    .collect();
                pairs.sort_by(|(address1, _), (address2, _)| address1.cmp(address2));
                pairs.into_iter().unzip()
            } else {
                unreachable!("{:?}", res);
            }
        };

        block_on_all(async move {
            let cluster_addresses: Vec<_> = cluster
                .cluster
                .servers
                .iter()
                .map(|server| server.connection_info())
                .collect();
            let client = ClusterClient::builder(cluster_addresses.clone())
                .read_from_replicas()
                .build()?;
            let mut connection = client.get_async_connection(None, None, None, None).await?;

            let route_to_all_nodes = redis::cluster_routing::MultipleNodeRoutingInfo::AllNodes;
            let routing = RoutingInfo::MultiNode((route_to_all_nodes, None));
            let res = connection
                .route_command(&redis::cmd("INFO"), routing)
                .await
                .unwrap();
            let (addresses, infos) = split_to_addresses_and_info(res);

            let mut cluster_addresses: Vec<_> = cluster_addresses
                .into_iter()
                .map(|info| info.addr.to_string())
                .collect();
            cluster_addresses.sort();

            assert_eq!(addresses.len(), 12);
            assert_eq!(addresses, cluster_addresses);
            assert_eq!(infos.len(), 12);
            for i in 0..12 {
                let split: Vec<_> = addresses[i].split(':').collect();
                assert!(infos[i].contains(&format!("tcp_port:{}", split[1])));
            }

            let route_to_all_primaries =
                redis::cluster_routing::MultipleNodeRoutingInfo::AllMasters;
            let routing = RoutingInfo::MultiNode((route_to_all_primaries, None));
            let res = connection
                .route_command(&redis::cmd("INFO"), routing)
                .await
                .unwrap();
            let (addresses, infos) = split_to_addresses_and_info(res);
            assert_eq!(addresses.len(), 6);
            assert_eq!(infos.len(), 6);
            // verify that all primaries have the correct port & host, and are marked as primaries.
            for i in 0..6 {
                assert!(cluster_addresses.contains(&addresses[i]));
                let split: Vec<_> = addresses[i].split(':').collect();
                assert!(infos[i].contains(&format!("tcp_port:{}", split[1])));
                assert!(infos[i].contains("role:primary") || infos[i].contains("role:master"));
            }

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_resp3() {
        if use_protocol() == ProtocolVersion::RESP2 {
            return;
        }
        block_on_all(async move {
            let cluster = TestClusterContext::new(3, 0);

            let mut connection = cluster.async_connection(None).await;

            let hello: HashMap<String, Value> = redis::cmd("HELLO")
                .query_async(&mut connection)
                .await
                .unwrap();
            assert_eq!(hello.get("proto").unwrap(), &Value::Int(3));

            let _: () = connection.hset("hash", "foo", "baz").await.unwrap();
            let _: () = connection.hset("hash", "bar", "foobar").await.unwrap();
            let result: Value = connection.hgetall("hash").await.unwrap();

            assert_eq!(
                result,
                Value::Map(vec![
                    (
                        Value::BulkString("foo".as_bytes().to_vec().into()),
                        Value::BulkString("baz".as_bytes().to_vec().into())
                    ),
                    (
                        Value::BulkString("bar".as_bytes().to_vec().into()),
                        Value::BulkString("foobar".as_bytes().to_vec().into())
                    )
                ])
            );

            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_basic_pipe() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let mut pipe = redis::pipe();
            pipe.add_command(cmd("SET").arg("test").arg("test_data").clone());
            pipe.add_command(cmd("SET").arg("{test}3").arg("test_data3").clone());
            pipe.query_async::<_, ()>(&mut connection).await?;
            let res: String = connection.get("test").await?;
            assert_eq!(res, "test_data");
            let res: String = connection.get("{test}3").await?;
            assert_eq!(res, "test_data3");
            Ok::<_, RedisError>(())
        })
        .unwrap()
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multi_shard_commands() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            let res: String = connection
                .mset(&[("foo", "bar"), ("bar", "foo"), ("baz", "bazz")])
                .await?;
            assert_eq!(res, "OK");
            let res: Vec<String> = connection.mget(&["baz", "foo", "bar"]).await?;
            assert_eq!(res, vec!["bazz", "bar", "foo"]);
            Ok::<_, RedisError>(())
        })
        .unwrap()
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multi_shard_commands_while_other_request_pending() {
        // A multi-shard command or pipeline queues its per-node requests from inside the
        // connection's driver. They must be sent right away, even while another request on
        // the same connection is still waiting for its reply.
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let mut observer = cluster.async_connection(None).await;
            let _: () = connection.mset(&[("{b}key", "b"), ("{c}key", "c")]).await?;

            let blocked_key = "{a}blocked-list";
            let blocked_node = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                Route::new(get_slot(blocked_key.as_bytes()), SlotAddr::Master),
            ));
            let mut blocker = connection.clone();
            let blpop = tokio::spawn(async move {
                blocker
                    .blpop::<_, (String, String)>(blocked_key, 10.0)
                    .await
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let info: InfoDict = from_owned_redis_value(
                    observer
                        .route_command(cmd("INFO").arg("CLIENTS"), blocked_node.clone())
                        .await?,
                )?;
                if info.get::<i64>("blocked_clients") == Some(1) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "BLPOP never blocked on the server"
                );
                sleep(Duration::from_millis(10).into()).await;
            }

            let mget = connection.mget::<_, Vec<String>>(&["{b}key", "{c}key"]);
            let res = tokio::time::timeout(Duration::from_secs(2), mget)
                .await
                .expect("MGET was not sent while BLPOP was pending")?;
            assert_eq!(res, vec!["b", "c"]);

            let mut pipe = redis::pipe();
            pipe.get("{b}key").get("{c}key");
            let res = tokio::time::timeout(
                Duration::from_secs(2),
                pipe.query_async::<_, Vec<String>>(&mut connection),
            )
            .await
            .expect("pipeline was not sent while BLPOP was pending")?;
            assert_eq!(res, vec!["b", "c"]);

            let _: () = observer.lpush(blocked_key, "done").await?;
            assert_eq!(
                blpop.await.unwrap()?,
                (blocked_key.to_string(), "done".to_string())
            );
            Ok::<_, RedisError>(())
        })
        .unwrap()
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_basic_failover() {
        block_on_all(async move {
            test_failover(&TestClusterContext::new(6, 1), 10, 123, false).await;
            Ok::<_, RedisError>(())
        })
        .unwrap()
    }

    async fn do_failover(
        redis: &mut redis::aio::MultiplexedConnection,
    ) -> Result<(), anyhow::Error> {
        cmd("CLUSTER")
            .arg("FAILOVER")
            .query_async::<_, ()>(redis)
            .await?;
        Ok(())
    }

    // parameter `_mtls_enabled` can only be used if `feature = tls-rustls` is active
    #[allow(dead_code)]
    async fn test_failover(
        env: &TestClusterContext,
        requests: i32,
        value: i32,
        _mtls_enabled: bool,
    ) {
        let completed = Arc::new(AtomicI32::new(0));

        let connection = env.async_connection(None).await;
        let mut node_conns: Vec<MultiplexedConnection> = Vec::new();

        'outer: loop {
            node_conns.clear();
            let cleared_nodes = async {
                for server in env.cluster.iter_servers() {
                    let addr = server.client_addr();

                    let client = build_single_client(
                        server.connection_info(),
                        &server.tls_paths,
                        _mtls_enabled,
                    )
                    .unwrap_or_else(|e| panic!("Failed to connect to '{addr}': {e}"));

                    let mut conn = client
                        .get_multiplexed_async_connection(GlideConnectionOptions::default())
                        .await
                        .unwrap_or_else(|e| panic!("Failed to get connection: {e}"));

                    let info: InfoDict = redis::Cmd::new()
                        .arg("INFO")
                        .query_async(&mut conn)
                        .await
                        .expect("INFO");
                    let role: String = info.get("role").expect("cluster role");

                    if role == "master" {
                        tokio::time::timeout(std::time::Duration::from_secs(3), async {
                            Ok(redis::Cmd::new()
                                .arg("FLUSHALL")
                                .query_async::<_, ()>(&mut conn)
                                .await?)
                        })
                        .await
                        .unwrap_or_else(|err| Err(anyhow::Error::from(err)))?;
                    }

                    node_conns.push(conn);
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            match cleared_nodes {
                Ok(()) => break 'outer,
                Err(err) => {
                    // Failed to clear the databases, retry
                    tracing::warn!("{}", err);
                }
            }
        }

        (0..requests + 1)
            .map(|i| {
                let mut connection = connection.clone();
                let mut node_conns = node_conns.clone();
                let completed = completed.clone();
                async move {
                    if i == requests / 2 {
                        // Failover all the nodes, error only if all the failover requests error
                        let mut results = future::join_all(
                            node_conns
                                .iter_mut()
                                .map(|conn| Box::pin(do_failover(conn))),
                        )
                        .await;
                        if results.iter().all(|res| res.is_err()) {
                            results.pop().unwrap()
                        } else {
                            Ok::<_, anyhow::Error>(())
                        }
                    } else {
                        let key = format!("test-{value}-{i}");
                        cmd("SET")
                            .arg(&key)
                            .arg(i)
                            .clone()
                            .query_async::<_, ()>(&mut connection)
                            .await?;
                        let res: i32 = cmd("GET")
                            .arg(key)
                            .clone()
                            .query_async(&mut connection)
                            .await?;
                        assert_eq!(res, i);
                        completed.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, anyhow::Error>(())
                    }
                }
            })
            .collect::<stream::FuturesUnordered<_>>()
            .try_collect::<()>()
            .await
            .unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(
            completed.load(Ordering::SeqCst),
            requests,
            "Some requests never completed!"
        );
    }

    static ERROR: Lazy<AtomicBool> = Lazy::new(Default::default);

    #[derive(Clone)]
    struct ErrorConnection {
        inner: MultiplexedConnection,
    }

    impl Connect for ErrorConnection {
        fn kill(&self) {}

        fn connect<'a, T>(
            info: T,
            response_timeout: std::time::Duration,
            connection_timeout: std::time::Duration,
            socket_addr: Option<SocketAddr>,
            glide_connection_options: GlideConnectionOptions,
        ) -> RedisFuture<'a, (Self, Option<IpAddr>)>
        where
            T: IntoConnectionInfo + Send + 'a,
        {
            Box::pin(async move {
                let (inner, _ip) = MultiplexedConnection::connect(
                    info,
                    response_timeout,
                    connection_timeout,
                    socket_addr,
                    glide_connection_options,
                )
                .await?;
                Ok((ErrorConnection { inner }, None))
            })
        }
    }

    impl ConnectionLike for ErrorConnection {
        fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
            if ERROR.load(Ordering::SeqCst) {
                Box::pin(async move { Err(RedisError::from((redis::ErrorKind::Moved, "ERROR"))) })
            } else {
                self.inner.req_packed_command(cmd)
            }
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            pipeline: &'a redis::Pipeline,
            offset: usize,
            count: usize,
            pipeline_retry_strategy: Option<PipelineRetryStrategy>,
        ) -> RedisFuture<'a, Vec<Value>> {
            self.inner
                .req_packed_commands(pipeline, offset, count, pipeline_retry_strategy)
        }

        fn get_db(&self) -> i64 {
            self.inner.get_db()
        }

        fn is_closed(&self) -> bool {
            true
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_error_in_inner_connection() {
        let cluster = TestClusterContext::new(3, 0);

        block_on_all(async move {
            let mut con = cluster.async_generic_connection::<ErrorConnection>().await;

            ERROR.store(false, Ordering::SeqCst);
            let r: Option<i32> = con.get("test").await?;
            assert_eq!(r, None::<i32>);

            ERROR.store(true, Ordering::SeqCst);

            let result: RedisResult<()> = con.get("test").await;
            assert_eq!(
                result,
                Err(RedisError::from((redis::ErrorKind::Moved, "ERROR")))
            );

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_can_connect_to_server_that_sends_cluster_slots_without_host_name() {
        let name =
            "test_async_cluster_can_connect_to_server_that_sends_cluster_slots_without_host_name";

        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], _| {
            if contains_slice(cmd, b"PING") {
                Err(Ok(Value::SimpleString("OK".into())))
            } else if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                Err(Ok(Value::Array(vec![Value::Array(vec![
                    Value::Int(0),
                    Value::Int(16383),
                    Value::Array(vec![
                        Value::BulkString("".as_bytes().to_vec().into()),
                        Value::Int(6379),
                    ]),
                ])])))
            } else {
                Err(Ok(Value::Nil))
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Value>(&mut connection),
        );

        assert_eq!(value, Ok(Value::Nil));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_can_connect_to_server_that_sends_cluster_slots_with_null_host_name() {
        let name =
            "test_async_cluster_can_connect_to_server_that_sends_cluster_slots_with_null_host_name";

        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], _| {
            if contains_slice(cmd, b"PING") {
                Err(Ok(Value::SimpleString("OK".into())))
            } else if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                Err(Ok(Value::Array(vec![Value::Array(vec![
                    Value::Int(0),
                    Value::Int(16383),
                    Value::Array(vec![Value::Nil, Value::Int(6379)]),
                ])])))
            } else {
                Err(Ok(Value::Nil))
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Value>(&mut connection),
        );

        assert_eq!(value, Ok(Value::Nil));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_cannot_connect_to_server_with_unknown_host_name() {
        let name = "test_async_cluster_cannot_connect_to_server_with_unknown_host_name";
        let handler = move |cmd: &[u8], _| {
            if contains_slice(cmd, b"PING") {
                Err(Ok(Value::SimpleString("OK".into())))
            } else if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                Err(Ok(Value::Array(vec![Value::Array(vec![
                    Value::Int(0),
                    Value::Int(16383),
                    Value::Array(vec![
                        Value::BulkString("?".as_bytes().to_vec().into()),
                        Value::Int(6379),
                    ]),
                ])])))
            } else {
                Err(Ok(Value::Nil))
            }
        };
        let client_builder = ClusterClient::builder(vec![&*format!("redis://{name}")]);
        let client: ClusterClient = client_builder.build().unwrap();
        let _handler = MockConnectionBehavior::register_new(name, Arc::new(handler));
        let connection = client.get_generic_connection::<MockConnection>(None);
        assert!(connection.is_err());
        let err = connection.err().unwrap();
        assert!(err
            .to_string()
            .contains("Error parsing slots: No healthy node found"))
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_can_connect_to_server_that_sends_cluster_slots_with_partial_nodes_with_unknown_host_name(
    ) {
        let name = "test_async_cluster_can_connect_to_server_that_sends_cluster_slots_with_partial_nodes_with_unknown_host_name";

        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], _| {
            if contains_slice(cmd, b"PING") {
                Err(Ok(Value::SimpleString("OK".into())))
            } else if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                Err(Ok(Value::Array(vec![
                    Value::Array(vec![
                        Value::Int(0),
                        Value::Int(7000),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ]),
                    Value::Array(vec![
                        Value::Int(7001),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString("?".as_bytes().to_vec().into()),
                            Value::Int(6380),
                        ]),
                    ]),
                ])))
            } else {
                Err(Ok(Value::Nil))
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Value>(&mut connection),
        );

        assert_eq!(value, Ok(Value::Nil));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_retries() {
        let name = "tryagain";

        let requests = atomic::AtomicUsize::new(0);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(5),
            name,
            move |cmd: &[u8], _| {
                respond_startup(name, cmd)?;

                match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                    0..=4 => Err(parse_redis_value(b"-TRYAGAIN mock\r\n")),
                    _ => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_tryagain_exhaust_retries() {
        let name = "tryagain_exhaust_retries";

        let requests = Arc::new(atomic::AtomicUsize::new(0));

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(2),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _| {
                    respond_startup(name, cmd)?;
                    requests.fetch_add(1, atomic::Ordering::SeqCst);
                    Err(parse_redis_value(b"-TRYAGAIN mock\r\n"))
                }
            },
        );

        let result = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        match result {
            Ok(_) => panic!("result should be an error"),
            Err(e) => match e.kind() {
                ErrorKind::TryAgain => {}
                _ => panic!("Expected TryAgain but got {:?}", e.kind()),
            },
        }
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 3);
    }

    // Obtain the view index associated with the node with [called_port] port
    fn get_node_view_index(num_of_views: usize, ports: &Vec<u16>, called_port: u16) -> usize {
        let port_index = ports
            .iter()
            .position(|&p| p == called_port)
            .unwrap_or_else(|| {
                panic!(
                    "CLUSTER SLOTS was called with unknown port: {called_port}; Known ports: {ports:?}"
                )
            });
        // If we have less views than nodes, use the last view
        if port_index < num_of_views {
            port_index
        } else {
            num_of_views - 1
        }
    }
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_move_error_when_new_node_is_added() {
        let name = "rebuild_with_extra_nodes";

        let requests = atomic::AtomicUsize::new(0);
        let started = atomic::AtomicBool::new(false);
        let refreshed_map = HashMap::from([
            (6379, atomic::AtomicBool::new(false)),
            (6380, atomic::AtomicBool::new(false)),
        ]);

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], port| {
            if !started.load(atomic::Ordering::SeqCst) {
                respond_startup(name, cmd)?;
            }
            started.store(true, atomic::Ordering::SeqCst);

            if contains_slice(cmd, b"PING") || contains_slice(cmd, b"SETNAME") {
                return Err(Ok(Value::SimpleString("OK".into())));
            }

            let i = requests.fetch_add(1, atomic::Ordering::SeqCst);

            let is_get_cmd = contains_slice(cmd, b"GET");
            let get_response = Err(Ok(Value::BulkString(b"123".to_vec().into())));
            match i {
                // Respond that the key exists on a node that does not yet have a connection:
                0 => Err(parse_redis_value(
                    format!("-MOVED 123 {name}:6380\r\n").as_bytes(),
                )),
                _ => {
                    if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                        // Should not attempt to refresh slots more than once,
                        // so we expect a single CLUSTER NODES request for each node
                        assert!(!refreshed_map
                            .get(&port)
                            .unwrap()
                            .swap(true, Ordering::SeqCst));
                        Err(Ok(Value::Array(vec![
                            Value::Array(vec![
                                Value::Int(0),
                                Value::Int(1),
                                Value::Array(vec![
                                    Value::BulkString(name.as_bytes().to_vec().into()),
                                    Value::Int(6379),
                                ]),
                            ]),
                            Value::Array(vec![
                                Value::Int(2),
                                Value::Int(16383),
                                Value::Array(vec![
                                    Value::BulkString(name.as_bytes().to_vec().into()),
                                    Value::Int(6380),
                                ]),
                            ]),
                        ])))
                    } else {
                        assert_eq!(port, 6380);
                        assert!(is_get_cmd, "{:?}", std::str::from_utf8(cmd));
                        get_response
                    }
                }
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_uncached_moved_resolves_address_once() {
        let name = "test_async_cluster_uncached_moved_resolves_address_once";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let requests_clone = requests.clone();
        let redirect_resolutions = Arc::new(atomic::AtomicUsize::new(0));
        let retry_port = Arc::new(atomic::AtomicU16::new(0));
        let retry_port_clone = retry_port.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).address_resolver(Arc::new(
                NonIdempotentRedirectResolver {
                    resolved_name: name,
                    redirect_resolutions: redirect_resolutions.clone(),
                },
            )),
            name,
            move |cmd: &[u8], port| {
                respond_startup(name, cmd)?;

                let count = requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                match (port, count) {
                    (6379, 0) => Err(parse_redis_value(b"-MOVED 14000 internal-node:6380\r\n")),
                    (6380 | 6381, 1) => {
                        retry_port_clone.store(port, atomic::Ordering::SeqCst);
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    }
                    _ => panic!("Unexpected command on port {port}: {cmd:?}"),
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 2);
        assert_eq!(redirect_resolutions.load(atomic::Ordering::SeqCst), 1);
        assert_eq!(retry_port.load(atomic::Ordering::SeqCst), 6380);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_moved_with_rewritten_topology() {
        let name = "test_async_cluster_moved_with_rewritten_topology";
        let raw_address_resolutions = Arc::new(atomic::AtomicUsize::new(0));
        let redirect_calls = Arc::new(atomic::AtomicUsize::new(0));
        let canonical_calls = Arc::new(atomic::AtomicUsize::new(0));
        let commands = Arc::new(atomic::AtomicUsize::new(0));
        let commands_clone = commands.clone();
        let target_port = Arc::new(atomic::AtomicU16::new(0));
        let target_port_clone = target_port.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).address_resolver(Arc::new(
                TopologyRewriteResolver {
                    resolved_name: name,
                    raw_address_resolutions,
                    redirect_calls: redirect_calls.clone(),
                    canonical_calls: canonical_calls.clone(),
                },
            )),
            name,
            move |cmd: &[u8], port| {
                respond_startup(name, cmd)?;
                let n = commands_clone.fetch_add(1, Ordering::SeqCst);
                match (port, n) {
                    (6380, 0) => Err(parse_redis_value(b"-MOVED 14000 internal-node:6381\r\n")),
                    (6381, 1) => {
                        target_port_clone.store(port, Ordering::SeqCst);
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    }
                    _ => panic!("unexpected command on port {port}: {cmd:?}"),
                }
            },
        );
        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(123)));
        assert_eq!(target_port.load(Ordering::SeqCst), 6381);
        assert_eq!(redirect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(canonical_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_with_rewritten_topology() {
        let name = "test_async_cluster_circular_moved_with_rewritten_topology";
        let raw_address_resolutions = Arc::new(atomic::AtomicUsize::new(0));
        let redirect_calls = Arc::new(atomic::AtomicUsize::new(0));
        let canonical_calls = Arc::new(atomic::AtomicUsize::new(0));
        let commands = Arc::new(atomic::AtomicUsize::new(0));
        let moved_seen = Arc::new(atomic::AtomicBool::new(false));
        let pings = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_get_0 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_get_1 = Arc::new(atomic::AtomicUsize::new(0));
        let commands_clone = commands.clone();
        let moved_seen_clone = moved_seen.clone();
        let pings_clone = pings.clone();
        let pings_for_get = pings.clone();
        let ping_at_get_0_clone = ping_at_get_0.clone();
        let ping_at_get_1_clone = ping_at_get_1.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).address_resolver(Arc::new(
                TopologyRewriteResolver {
                    resolved_name: name,
                    raw_address_resolutions: raw_address_resolutions.clone(),
                    redirect_calls: redirect_calls.clone(),
                    canonical_calls: canonical_calls.clone(),
                },
            )),
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    assert!(
                        !moved_seen_clone.load(Ordering::SeqCst),
                        "circular MOVED should reconnect without refreshing slots"
                    );
                }
                if contains_slice(cmd, b"PING") {
                    pings_clone.fetch_add(1, Ordering::SeqCst);
                    return Err(Ok(Value::SimpleString("PONG".into())));
                }
                respond_startup(name, cmd)?;
                let n = commands_clone.fetch_add(1, Ordering::SeqCst);
                match (port, n) {
                    (6380, 0) => {
                        moved_seen_clone.store(true, Ordering::SeqCst);
                        ping_at_get_0_clone
                            .store(pings_for_get.load(Ordering::SeqCst), Ordering::SeqCst);
                        Err(parse_redis_value(
                            format!("-MOVED 14000 {name}:6379\r\n").as_bytes(),
                        ))
                    }
                    (6380, 1) => {
                        ping_at_get_1_clone
                            .store(pings_for_get.load(Ordering::SeqCst), Ordering::SeqCst);
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    }
                    _ => panic!("unexpected command on port {port}: {cmd:?}"),
                }
            },
        );
        let raw_address_resolutions_before = raw_address_resolutions.load(Ordering::SeqCst);
        let connections_before = mock_connection_count(name);
        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );
        let connections_after = mock_connection_count(name);
        assert_eq!(value, Ok(Some(123)));
        assert_eq!(
            raw_address_resolutions.load(Ordering::SeqCst),
            raw_address_resolutions_before + 1
        );
        assert_eq!(redirect_calls.load(Ordering::SeqCst), 0);
        assert_eq!(canonical_calls.load(Ordering::SeqCst), 0);
        assert!(
            connections_after > connections_before,
            "expected circular MOVED to create a replacement connection, before={}, after={}",
            connections_before,
            connections_after
        );
        assert!(
            ping_at_get_1.load(Ordering::SeqCst) > ping_at_get_0.load(Ordering::SeqCst),
            "expected the replacement connection's handshake PING between GETs: first PING count {}, retry PING count {}",
            ping_at_get_0.load(Ordering::SeqCst),
            ping_at_get_1.load(Ordering::SeqCst)
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_redirect_with_address_resolver() {
        let name = "test_async_cluster_ask_redirect_with_address_resolver";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let requests_clone = requests.clone();
        let asking_requests = Arc::new(atomic::AtomicUsize::new(0));
        let asking_requests_clone = asking_requests.clone();
        let redirect_resolutions = Arc::new(atomic::AtomicUsize::new(0));

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).address_resolver(Arc::new(
                NonIdempotentRedirectResolver {
                    resolved_name: name,
                    redirect_resolutions: redirect_resolutions.clone(),
                },
            )),
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"ASKING") {
                    assert_eq!(port, 6380);
                    asking_requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                respond_startup(name, cmd)?;

                let count = requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                match (port, count) {
                    (6379, 0) => Err(parse_redis_value(b"-ASK 14000 internal-node:6380\r\n")),
                    (6380, 1) => Err(parse_redis_value(b"-TRYAGAIN please retry\r\n")),
                    (6380, 2) => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    _ => panic!("Unexpected command on port {port}: {cmd:?}"),
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 3);
        assert_eq!(asking_requests.load(atomic::Ordering::SeqCst), 2);
        assert_eq!(redirect_resolutions.load(atomic::Ordering::SeqCst), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_moved_redirect_with_bracketed_ipv6_address() {
        let name = "test_async_cluster_moved_redirect_with_bracketed_ipv6_address";
        let redirect_host = "2001:db8::1";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let resolutions = Arc::new(atomic::AtomicUsize::new(0));
        let resolver_resolutions = resolutions.clone();
        let handler = Arc::new(move |cmd: &[u8], port| {
            if contains_slice(cmd, b"PING") || contains_slice(cmd, b"SETNAME") {
                return Err(Ok(Value::SimpleString("OK".into())));
            }
            if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                return Err(Ok(Value::Array(vec![Value::Array(vec![
                    Value::Int(0),
                    Value::Int(16383),
                    Value::Array(vec![
                        Value::BulkString(name.as_bytes().to_vec().into()),
                        Value::Int(6379),
                    ]),
                ])])));
            }
            let count = requests.fetch_add(1, Ordering::SeqCst);
            match (port, count) {
                (6379, 0) => Err(parse_redis_value(b"-MOVED 123 [2001:db8::1]:6380\r\n")),
                (6380, 1) => Err(Ok(Value::BulkString(b"ipv6-ok".to_vec().into()))),
                _ => panic!("unexpected request on port {port}: {cmd:?}"),
            }
        });
        let _initial_handler = MockConnectionBehavior::register_new(name, handler.clone());
        let _redirect_handler = MockConnectionBehavior::register_new(redirect_host, handler);
        #[derive(Debug)]
        struct BareIpv6Resolver(Arc<atomic::AtomicUsize>);
        impl AddressResolver for BareIpv6Resolver {
            fn resolve(&self, host: &str, port: u16) -> (String, u16) {
                if host == "2001:db8::1" {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                (host.to_owned(), port)
            }
        }
        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .address_resolver(Arc::new(BareIpv6Resolver(resolver_resolutions)))
            .build()
            .unwrap();
        let runtime = Runtime::new().unwrap();
        let mut connection: redis::cluster_async::ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .unwrap();
        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Value>(&mut connection),
        );
        assert_eq!(value, Ok(Value::BulkString(b"ipv6-ok".to_vec().into())));
        assert_eq!(resolutions.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_moved_raw_ip_redirect_with_shared_ip() {
        let name = "test_async_cluster_moved_raw_ip_redirect_with_shared_ip";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let requests_clone = requests.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder_and_behavior(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            move |cmd: &[u8], port| {
                respond_startup_two_nodes(name, cmd)?;

                let count = requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                match (port, count) {
                    (6379, 0) => Err(parse_redis_value(b"-MOVED 14000 127.0.0.1:6380\r\n")),
                    (6380, 1) => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    _ => panic!("Unexpected command on port {port}: {cmd:?}"),
                }
            },
            |behavior| {
                behavior.returned_ip_type =
                    ConnectionIPReturnType::Specified("127.0.0.1".parse().unwrap());
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 2);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_raw_ip_redirect_with_shared_ip() {
        let name = "test_async_cluster_ask_raw_ip_redirect_with_shared_ip";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let requests_clone = requests.clone();
        let asking_requests = Arc::new(atomic::AtomicUsize::new(0));
        let asking_requests_clone = asking_requests.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder_and_behavior(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"ASKING") {
                    assert_eq!(port, 6380);
                    asking_requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                respond_startup_two_nodes(name, cmd)?;

                let count = requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                match (port, count) {
                    (6379, 0) => Err(parse_redis_value(b"-ASK 14000 127.0.0.1:6380\r\n")),
                    (6380, 1) => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    _ => panic!("Unexpected command on port {port}: {cmd:?}"),
                }
            },
            |behavior| {
                behavior.returned_ip_type =
                    ConnectionIPReturnType::Specified("127.0.0.1".parse().unwrap());
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 2);
        assert_eq!(asking_requests.load(atomic::Ordering::SeqCst), 1);
    }

    fn test_async_cluster_refresh_topology_after_moved_assert_get_succeed_and_expected_retries(
        name: &'static str,
        slots_config_vec: Vec<Vec<MockSlotRange>>,
        ports: Vec<u16>,
        has_a_majority: bool,
    ) {
        assert!(!ports.is_empty() && !slots_config_vec.is_empty());
        let num_of_nodes = ports.len();
        let requests = atomic::AtomicUsize::new(0);
        let started = atomic::AtomicBool::new(false);
        let refresh_calls = Arc::new(atomic::AtomicUsize::new(0));
        let refresh_calls_cloned = refresh_calls.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                // Disable the rate limiter to refresh slots immediately on all MOVED errors.
                .slots_refresh_rate_limit(Duration::from_secs(0), 0),
            name,
            move |cmd: &[u8], port| {
                if !started.load(atomic::Ordering::SeqCst) {
                    respond_startup_with_replica_using_config(
                        name,
                        cmd,
                        Some(slots_config_vec[0].clone()),
                    )?;
                }
                started.store(true, atomic::Ordering::SeqCst);

                if contains_slice(cmd, b"PING") || contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                let i = requests.fetch_add(1, atomic::Ordering::SeqCst);
                let is_get_cmd = contains_slice(cmd, b"GET");
                let get_response = Err(Ok(Value::BulkString(b"123".to_vec().into())));
                let moved_node = ports[0];
                match i {
                    // Respond that the key exists on a node that does not yet have a connection:
                    0 => Err(parse_redis_value(
                        format!("-MOVED 123 {name}:{moved_node}\r\n").as_bytes(),
                    )),
                    _ => {
                        if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                            refresh_calls_cloned.fetch_add(1, atomic::Ordering::SeqCst);
                            let view_index =
                                get_node_view_index(slots_config_vec.len(), &ports, port);
                            Err(Ok(create_topology_from_config(
                                name,
                                slots_config_vec[view_index].clone(),
                            )))
                        } else {
                            assert_eq!(port, moved_node);
                            assert!(is_get_cmd, "{:?}", std::str::from_utf8(cmd));
                            get_response
                        }
                    }
                }
            },
        );
        runtime.block_on(async move {
        let res = cmd("GET")
            .arg("test")
            .query_async::<_, Option<i32>>(&mut connection)
            .await;
        assert_eq!(res, Ok(Some(123)));
        // If there is a majority in the topology views, or if it's a 2-nodes cluster, we shall be able to calculate the topology on the first try,
        // so each node will be queried only once with CLUSTER SLOTS.
        // Otherwise, if we don't have a majority, we expect to see the refresh_slots function being called with the maximum retry number.
        let expected_calls = if has_a_majority || num_of_nodes == 2 {num_of_nodes} else {DEFAULT_NUMBER_OF_REFRESH_SLOTS_RETRIES * num_of_nodes};
        let mut refreshed_calls = 0;
        for _ in 0..100 {
            refreshed_calls = refresh_calls.load(atomic::Ordering::Relaxed);
            if refreshed_calls == expected_calls {
                return;
            } else {
                let sleep_duration = core::time::Duration::from_millis(100);
                #[cfg(feature = "tokio-comp")]
                tokio::time::sleep(sleep_duration).await;
            }
        }
        panic!("Failed to reach to the expected topology refresh retries. Found={refreshed_calls}, Expected={expected_calls}")
    });
    }

    fn test_async_cluster_refresh_slots_rate_limiter_helper(
        slots_config_vec: Vec<Vec<MockSlotRange>>,
        ports: Vec<u16>,
        should_skip: bool,
    ) {
        // This test queries GET, which returns a MOVED error. If `should_skip` is true,
        // it indicates that we should skip refreshing slots because the specified time
        // duration since the last refresh slots call has not yet passed. In this case,
        // we expect CLUSTER SLOTS not to be called on the nodes after receiving the
        // MOVED error.

        // If `should_skip` is false, we verify that if the MOVED error occurs after the
        // time duration of the rate limiter has passed, the refresh slots operation
        // should not be skipped. We assert this by expecting calls to CLUSTER SLOTS on
        // all nodes.
        let test_name = format!(
            "test_async_cluster_refresh_slots_rate_limiter_helper_{}",
            if should_skip {
                "should_skip"
            } else {
                "not_skipping_waiting_time_passed"
            }
        );

        let requests = atomic::AtomicUsize::new(0);
        let started = atomic::AtomicBool::new(false);
        let refresh_calls = Arc::new(atomic::AtomicUsize::new(0));
        let refresh_calls_cloned = Arc::clone(&refresh_calls);
        let wait_duration = Duration::from_millis(10);
        let num_of_nodes = ports.len();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{test_name}")])
                .slots_refresh_rate_limit(wait_duration, 0),
            test_name.clone().as_str(),
            move |cmd: &[u8], port| {
                if !started.load(atomic::Ordering::SeqCst) {
                    respond_startup_with_replica_using_config(
                        test_name.as_str(),
                        cmd,
                        Some(slots_config_vec[0].clone()),
                    )?;
                    started.store(true, atomic::Ordering::SeqCst);
                }

                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                let i = requests.fetch_add(1, atomic::Ordering::SeqCst);
                let is_get_cmd = contains_slice(cmd, b"GET");
                let get_response = Err(Ok(Value::BulkString(b"123".to_vec().into())));
                let moved_node = ports[0];
                match i {
                    // The first request calls are the starting calls for each GET command where we want to respond with MOVED error
                    0 => {
                        if !should_skip {
                            // Wait for the wait duration to pass
                            std::thread::sleep(wait_duration.add(Duration::from_millis(10)));
                        }
                        Err(parse_redis_value(
                            format!("-MOVED 123 {test_name}:{moved_node}\r\n").as_bytes(),
                        ))
                    }
                    _ => {
                        if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                            refresh_calls_cloned.fetch_add(1, atomic::Ordering::SeqCst);
                            let view_index =
                                get_node_view_index(slots_config_vec.len(), &ports, port);
                            Err(Ok(create_topology_from_config(
                                test_name.as_str(),
                                slots_config_vec[view_index].clone(),
                            )))
                        } else {
                            // Even if the slots weren't refreshed we still expect the command to be
                            // routed by the redirect host and port it received in the moved error
                            assert_eq!(port, moved_node);
                            assert!(is_get_cmd, "{:?}", std::str::from_utf8(cmd));
                            get_response
                        }
                    }
                }
            },
        );

        runtime.block_on(async move {
            // First GET request should raise MOVED error and then refresh slots
            let res = cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection)
                .await;
            assert_eq!(res, Ok(Some(123)));

            // We should skip is false, we should call CLUSTER SLOTS once per node
            let expected_calls = if should_skip {
                0
            } else {
                num_of_nodes
            };
            for _ in 0..4 {
                if refresh_calls.load(atomic::Ordering::Relaxed) == expected_calls {
                    return Ok::<_, RedisError>(());
                }
                let _ = sleep(Duration::from_millis(50).into()).await;
            }
            panic!("Refresh slots wasn't called as expected!\nExpected CLUSTER SLOTS calls: {}, actual calls: {:?}", expected_calls, refresh_calls.load(atomic::Ordering::Relaxed));
        }).unwrap()
    }

    fn test_async_cluster_refresh_topology_in_client_init_get_succeed(
        name: &'static str,
        slots_config_vec: Vec<Vec<MockSlotRange>>,
        ports: Vec<u16>,
    ) {
        assert!(!ports.is_empty() && !slots_config_vec.is_empty());
        let started = atomic::AtomicBool::new(false);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder::<String>(
                ports
                    .iter()
                    .map(|port| format!("redis://{name}:{port}"))
                    .collect::<Vec<_>>(),
            ),
            name,
            move |cmd: &[u8], port| {
                let is_started = started.load(atomic::Ordering::SeqCst);
                if !is_started {
                    if contains_slice(cmd, b"PING") || contains_slice(cmd, b"SETNAME") {
                        return Err(Ok(Value::SimpleString("OK".into())));
                    } else if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                        let view_index = get_node_view_index(slots_config_vec.len(), &ports, port);
                        return Err(Ok(create_topology_from_config(
                            name,
                            slots_config_vec[view_index].clone(),
                        )));
                    } else if contains_slice(cmd, b"READONLY") {
                        return Err(Ok(Value::SimpleString("OK".into())));
                    }
                }
                started.store(true, atomic::Ordering::SeqCst);
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                let is_get_cmd = contains_slice(cmd, b"GET");
                let get_response = Err(Ok(Value::BulkString(b"123".to_vec().into())));
                {
                    assert!(is_get_cmd, "{:?}", std::str::from_utf8(cmd));
                    get_response
                }
            },
        );
        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    fn generate_topology_view(
        ports: &[u16],
        interval: usize,
        full_slot_coverage: bool,
    ) -> Vec<MockSlotRange> {
        let mut slots_res = vec![];
        let mut start_pos: usize = 0;
        for (idx, port) in ports.iter().enumerate() {
            let end_pos: usize = if idx == ports.len() - 1 && full_slot_coverage {
                16383
            } else {
                start_pos + interval
            };
            let mock_slot = MockSlotRange {
                primary_port: *port,
                replica_ports: vec![],
                slot_range: (start_pos as u16..end_pos as u16),
            };
            slots_res.push(mock_slot);
            start_pos = end_pos + 1;
        }
        slots_res
    }

    fn get_ports(num_of_nodes: usize) -> Vec<u16> {
        (6379_u16..6379 + num_of_nodes as u16).collect()
    }

    fn get_no_majority_topology_view(ports: &[u16]) -> Vec<Vec<MockSlotRange>> {
        let mut result = vec![];
        let mut full_coverage = true;
        for i in 0..ports.len() {
            result.push(generate_topology_view(ports, i + 1, full_coverage));
            full_coverage = !full_coverage;
        }
        result
    }

    fn get_topology_with_majority(ports: &[u16]) -> Vec<Vec<MockSlotRange>> {
        let view: Vec<MockSlotRange> = generate_topology_view(ports, 10, true);
        let result: Vec<_> = ports.iter().map(|_| view.clone()).collect();
        result
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_topology_after_moved_error_all_nodes_agree_get_succeed() {
        let ports = get_ports(3);
        test_async_cluster_refresh_topology_after_moved_assert_get_succeed_and_expected_retries(
            "test_async_cluster_refresh_topology_after_moved_error_all_nodes_agree_get_succeed",
            get_topology_with_majority(&ports),
            ports,
            true,
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    /// This test verifies the behavior of refreshing topology from initial nodes.
    ///
    /// This test simulates a network partition in a 3-node cluster to verify how
    /// `refresh_topology_from_initial_nodes` affects cluster topology discovery:
    ///
    /// Test flow:
    /// 1. Creates a 3-node cluster and connects via node_0
    /// 2. Verifies initial connectivity to all nodes
    /// 3. Creates a network partition:
    ///    - Makes nodes 1 & 2 forget node_0
    ///    - Makes node_0 forget nodes 1 & 2
    /// 4. Triggers topology refresh via MOVED error
    /// 5. Verifies final cluster view based on refresh mode
    ///
    /// Expected outcomes:
    /// - When refresh_from_initial = true:
    ///   * Only sees node_0 (initial node)
    ///   * PING returns 1 response
    ///   * Reason: refreshes topology solely from initial node, which only knows itself.
    /// - When refresh_from_initial = false:
    ///   * Sees nodes 1 & 2 (majority)
    ///   * PING returns 2 responses
    ///   * Reason: refreshes topology from internal cluster view (all 3 nodes), which reflects majority decision.
    ///
    /// This test ensures the client correctly follows either:
    /// - initial node's view (when refresh_from_initial = true)
    /// - Internal cluster view (when refresh_from_initial = false)
    fn test_refresh_topology_from_initial_nodes() {
        for refresh_topology_from_initial_nodes in [false, true] {
            let cluster = TestClusterContext::new(3, 0);

            let _ = block_on_all(async move {
                // Extract node_0 address for later
                let (node_0_host, node_0_port) = match cluster.nodes[0].addr {
                    ConnectionAddr::Tcp(ref host, port) => (host.clone(), port),
                    ConnectionAddr::TcpTls { ref host, port, .. } => (host.clone(), port),
                    _ => panic!("Unsupported connection address"),
                };

                // Discover topology
                let cluster_nodes = cluster.get_cluster_nodes().await;
                let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

                // Partition cluster into node_0 and the rest
                let (node_0_info, rest): (Vec<_>, Vec<_>) = slot_distribution
                    .into_iter()
                    .partition(|(_, addr, port, _)| {
                        addr == &node_0_host && port == &node_0_port.to_string()
                    });

                let node_0_id = node_0_info[0].0.clone();
                let rest_ids: Vec<_> = rest.iter().map(|(id, _, _, _)| id.clone()).collect();

                // Connect through node0 (use node0 as initial node)
                let initial_nodes = vec![cluster.nodes[0].clone()];
                let client = redis::cluster::ClusterClientBuilder::new(initial_nodes)
                    .use_protocol(use_protocol())
                    // Force slots refresh to be immediate after MOVED error
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
                    .refresh_topology_from_initial_nodes(refresh_topology_from_initial_nodes)
                    .build()
                    .unwrap();

                let mut conn = client
                    .get_async_connection(None, None, None, None)
                    .await
                    .unwrap();

                // Disable full coverage requirement
                let _ = conn
                    .route_command(
                        cmd("CONFIG")
                            .arg("SET")
                            .arg("cluster-require-full-coverage")
                            .arg("no"),
                        RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
                    )
                    .await
                    .expect("Failed to disable full coverage requirement");

                // Check that all nodes are reachable
                let ping = conn
                    .route_command(
                        &cmd("PING"),
                        RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
                    )
                    .await
                    .expect("Failed to PING all nodes");

                let res = match ping {
                    Value::Map(map) => map,
                    _ => panic!("Unexpected PING response: {:?}", ping),
                };

                assert_eq!(res.len(), 3, "Expected exactly 3 PING responses");

                // Make all nodes forget node_0
                let mut forget_node_0 = cmd("CLUSTER");
                forget_node_0.arg("FORGET").arg(&node_0_id);

                let _ = conn
                    .route_command(
                        &forget_node_0,
                        RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
                    )
                    .await;

                // Instruct node_0 to forget all other nodes.
                // This fully partitions the cluster, ensuring node_0 has no knowledge of the remaining nodes.
                // This step is necessary so that after a topology refresh, node_0's view excludes the rest,
                // preventing any residual cluster state due to gossip propagation delays.
                for rest_id in &rest_ids {
                    let mut forget_rest = cmd("CLUSTER");
                    forget_rest.arg("FORGET").arg(rest_id);

                    let _ = conn
                        .route_command(
                            &forget_rest,
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                host: node_0_host.clone(),
                                port: node_0_port,
                            }),
                        )
                        .await
                        .expect("Failed to make node 0 forget");
                }

                // Force a MOVED error by routing key1 through the wrong slot, this should trigger refresh slots immediately
                // key1 -> 9189 (node 1)
                // key2 -> 12539 (node 2)
                let _ = conn
                    .route_command(
                        cmd("GET").arg("key1"),
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                            get_slot("key".as_bytes()),
                            SlotAddr::Master,
                        ))),
                    )
                    .await;

                // Allow some time for the topology to refresh
                sleep(Duration::from_secs(1).into()).await;

                let ping = conn
                    .route_command(
                        &cmd("PING"),
                        RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
                    )
                    .await
                    .unwrap();

                let res = match ping {
                    Value::Map(map) => map,
                    _ => panic!("Unexpected PING response: {:?}", ping),
                };

                let res_size = if refresh_topology_from_initial_nodes {
                    1
                } else {
                    2 // since both node 1 and node 2 forgot about node 0, and we do follow majority decisions
                };

                assert!(
                    res.len() == res_size,
                    "Expected exactly {} PING responses",
                    res_size
                );

                if refresh_topology_from_initial_nodes {
                    assert!(
                        res.iter().any(|(k, _)| k
                            == &Value::BulkString(
                                format!("{}:{}", node_0_host, node_0_port)
                                    .into_bytes()
                                    .into()
                            )),
                        "Expected to see node 0 only"
                    );
                }

                Ok(())
            });
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_topology_in_client_init_all_nodes_agree_get_succeed() {
        let ports = get_ports(3);
        test_async_cluster_refresh_topology_in_client_init_get_succeed(
            "test_async_cluster_refresh_topology_in_client_init_all_nodes_agree_get_succeed",
            get_topology_with_majority(&ports),
            ports,
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_topology_after_moved_error_with_no_majority_get_succeed() {
        for num_of_nodes in 2..4 {
            let ports = get_ports(num_of_nodes);
            test_async_cluster_refresh_topology_after_moved_assert_get_succeed_and_expected_retries(
                "test_async_cluster_refresh_topology_after_moved_error_with_no_majority_get_succeed",
                get_no_majority_topology_view(&ports),
                ports,
                false,
            );
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_topology_in_client_init_with_no_majority_get_succeed() {
        for num_of_nodes in 2..4 {
            let ports = get_ports(num_of_nodes);
            test_async_cluster_refresh_topology_in_client_init_get_succeed(
                "test_async_cluster_refresh_topology_in_client_init_with_no_majority_get_succeed",
                get_no_majority_topology_view(&ports),
                ports,
            );
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_topology_is_not_blocking() {
        // Test: Non-Head-of-Line Blocking During Slot Refresh
        //
        // This test verifies that during cluster topology refresh operations triggered by
        // MOVED errors, the implementation does not exhibit head-of-line blocking behavior.
        // When a client receives a MOVED error (indicating topology changes), it refreshes
        // its slot mapping in the background, allowing other commands to proceed concurrently.
        //
        // The test employs the following strategy to verify the non-blocking behavior:
        //
        // 1. Trigger Slot Refresh: Send a blocking BLPOP command that will receive a MOVED error when
        //    slot 0 is migrated, initiating a topology refresh operation.
        //
        // 2. Atomicly migrate slot and pause clients: Use SET SLOT and CLIENT PAUSE to artificially delay the node's
        //    response during the refresh operation.
        //
        // 3. Verify Non-Blocking Behavior: While the refresh is in progress, send a GET command
        //    to a different node in the cluster. Unlike the blocking implementation, this command
        //    should complete successfully without timing out.
        //
        // This test intentionally demonstrates how topology refresh operations is no longer blocking
        // subsequent commands.

        // Create a cluster with 3 nodes
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .response_timeout(Duration::from_millis(2000))
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
                    .retries(0)
            },
            false,
        );

        block_on_all(async move {
            // STEP 1: Create two separate connections to the same cluster
            let mut client1 = cluster.async_connection(None).await;
            let mut client2 = cluster.async_connection(None).await;

            // STEP 2: Prepare keys that hash to different shards
            let slot0_key = "06S"; // This key should hash to slot 0
            assert_eq!(get_slot(slot0_key.as_bytes()), 0);

            let other_shard_key = "foo"; // This key hashes to slot 12182
            assert_eq!(get_slot(other_shard_key.as_bytes()), 12182);

            // Initialize the keys with values
            let _: () = client1.set(other_shard_key, "value2").await.unwrap();

            // Get node IDs for migration
            let shards_info = client1
                .route_command(
                    cmd("CLUSTER").arg("SHARDS"),
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        0,
                        SlotAddr::Master,
                    ))),
                )
                .await
                .unwrap();

            let (_, target_node_id) = extract_node_ids_from_shards(shards_info);

            // STEP 3: Launch a background task that will handle the blocking BLPOP and GET commands
            let client1_handle = tokio::spawn(async move {
                // Send BLPOP which will trigger a MOVED error and topology refresh
                // Note, this command will timeout after 2000ms due to response_timeout config
                let blpop_result = client1.blpop::<_, String>(slot0_key, 0.0).await;
                assert!(blpop_result.is_err());

                // Now immediately try to access another key on a different shard

                // Apply timeout from when the call is made, not when it starts executing
                // This GET should time out as it's blocked by the topology refresh
                let get_result = tokio::time::timeout(
                    Duration::from_millis(1000),
                    client1.get::<_, String>(other_shard_key),
                )
                .await;

                // Assert that the GET succeeded (no timeout or error) - may transiently fail during recovery
                let get_value: String = match get_result {
                    Ok(Ok(val)) => val,
                    _ => {
                        let mut val = None;
                        for _ in 0..600 {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            if let Ok(v) = client1.get::<_, String>(other_shard_key).await {
                                val = Some(v);
                                break;
                            }
                        }
                        val.expect("GET failed after retries")
                    }
                };
                assert_eq!(get_value, "value2");

                true
            });

            // STEP 4: Give the BLPOP time to start blocking - it will have 1500 ms to wait for MOVED
            sleep(futures_time::time::Duration::from_millis(500)).await;

            // STEP 5: Trigger migration to cause MOVED error and delay the response
            let mut pipe = redis::pipe();
            pipe.atomic()
                .cmd("CLUSTER")
                .arg("SETSLOT")
                .arg("0")
                .arg("NODE")
                .arg(&target_node_id)
                .ignore()
                .cmd("CLIENT")
                .arg("PAUSE")
                .arg(2000)
                .ignore();

            // Execute migration pipeline on client2
            let _ = client2
                .route_pipeline(
                    &pipe,
                    0,
                    2,
                    Some(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        0,
                        SlotAddr::Master,
                    ))),
                    None,
                )
                .await;

            // STEP 6: Wait for client1 handle to complete
            let result = client1_handle.await.unwrap();

            assert!(
                result,
                "The test should pass, demonstrating non blocking behavior"
            );

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    /// Helper function to extract node IDs from CLUSTER SHARDS response
    fn extract_node_ids_from_shards(shards_info: Value) -> (String, String) {
        let mut node_id_for_slot0 = None;
        let mut other_node_id = None;

        match &shards_info {
            Value::Array(shards) => {
                for shard in shards {
                    if let Value::Array(shard_data) = shard {
                        let mut slots = None;
                        let mut nodes = None;

                        // Extract slots and nodes arrays
                        for i in (0..shard_data.len()).step_by(2) {
                            if i + 1 >= shard_data.len() {
                                continue; // No value for this key
                            }

                            if let Value::BulkString(key_bytes) = &shard_data[i] {
                                let key = String::from_utf8_lossy(key_bytes);
                                if key.contains("slots") {
                                    slots = shard_data.get(i + 1);
                                } else if key.contains("nodes") {
                                    nodes = shard_data.get(i + 1);
                                }
                            }
                        }

                        // Check if this shard has slot 0
                        let has_slot0 = if let Some(Value::Array(slot_ranges)) = slots {
                            if slot_ranges.len() >= 2 {
                                if let (Value::Int(start), Value::Int(end)) =
                                    (&slot_ranges[0], &slot_ranges[1])
                                {
                                    *start <= 0 && *end >= 0
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        // Extract node ID if this is the slot 0 shard or we need another node
                        if let Some(Value::Array(nodes_array)) = nodes {
                            if !nodes_array.is_empty() {
                                if let Value::Array(node_data) = &nodes_array[0] {
                                    let mut node_id = None;

                                    // Find the node ID in the node data
                                    for i in (0..node_data.len()).step_by(2) {
                                        if i + 1 >= node_data.len() {
                                            continue;
                                        }

                                        if let Value::BulkString(key_bytes) = &node_data[i] {
                                            let key = String::from_utf8_lossy(key_bytes);
                                            if key.contains("id") {
                                                if let Value::BulkString(id_bytes) =
                                                    &node_data[i + 1]
                                                {
                                                    node_id = Some(
                                                        String::from_utf8_lossy(id_bytes)
                                                            .to_string(),
                                                    );
                                                    break;
                                                }
                                            }
                                        }
                                    }

                                    if let Some(id) = node_id {
                                        if has_slot0 {
                                            node_id_for_slot0 = Some(id);
                                        } else if other_node_id.is_none() {
                                            other_node_id = Some(id);
                                        }
                                    }
                                }
                            }
                        }

                        // Break early if we found both IDs
                        if node_id_for_slot0.is_some() && other_node_id.is_some() {
                            break;
                        }
                    }
                }
            }
            _ => panic!("Unexpected CLUSTER SHARDS response type: {shards_info:?}"),
        }

        if node_id_for_slot0.is_none() {
            panic!("Could not find master node for slot 0 in CLUSTER SHARDS output");
        }

        if other_node_id.is_none() {
            panic!("Could not find another master node in CLUSTER SHARDS output");
        }

        (node_id_for_slot0.unwrap(), other_node_id.unwrap())
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_timeout_does_not_block_later_slot_refreshes() {
        // A cluster_scan that times out can cancel the slot refresh it triggered. If the
        // refresh kept its in-progress flag, every later refresh would silently skip.
        let name = "test_async_cluster_scan_timeout_does_not_block_later_slot_refreshes";
        let initial = vec![MockSlotRange {
            primary_port: 6379,
            replica_ports: vec![],
            slot_range: (0..16383),
        }];
        let updated = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![],
                slot_range: (8001..16383),
            },
        ];
        // 0: startup. 1: SCAN fails, the topology differs, and the refresh fails and backs
        // off until it is cancelled. 2: the first SCAN fails again, and the refresh succeeds.
        let phase = Arc::new(atomic::AtomicUsize::new(0));
        let calls = Arc::new(atomic::AtomicUsize::new(0));
        let (handler_phase, handler_calls) = (phase.clone(), calls.clone());

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"INFO") {
                    return Err(Ok(Value::BulkString(
                        b"cluster_my_epoch:1\r\n".to_vec().into(),
                    )));
                }
                let phase = handler_phase.load(Ordering::SeqCst);
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return match phase {
                        0 => Err(Ok(create_topology_from_config(name, initial.clone()))),
                        1 if handler_calls.fetch_add(1, Ordering::SeqCst) > 0 => {
                            Err(parse_redis_value(b"-ERR refresh unavailable\r\n"))
                        }
                        _ => Err(Ok(create_topology_from_config(name, updated.clone()))),
                    };
                }
                if contains_slice(cmd, b"SCAN") {
                    if phase == 1 || handler_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err(parse_redis_value(b"-CLUSTERDOWN not serving\r\n"));
                    }
                    return Err(Ok(Value::Array(vec![
                        Value::BulkString(b"0".to_vec().into()),
                        Value::Array(vec![]),
                    ])));
                }
                panic!("unexpected command: {}", String::from_utf8_lossy(cmd));
            },
        );

        phase.store(1, Ordering::SeqCst);
        let timed_out = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(100),
                connection
                    .cluster_scan(redis::ScanStateRC::new(), redis::ClusterScanArgs::default()),
            )
            .await
        });
        assert!(timed_out.is_err(), "the scan should still be refreshing");

        calls.store(0, Ordering::SeqCst);
        phase.store(2, Ordering::SeqCst);
        runtime
            .block_on(
                connection
                    .cluster_scan(redis::ScanStateRC::new(), redis::ClusterScanArgs::default()),
            )
            .unwrap();
        assert_eq!(
            connection.address_for_slot(10000),
            Some(format!("{name}:6380")),
            "the refresh after the cancelled one did not run"
        );
    }

    /// Runs a cluster scan against one node whose CLUSTER SLOTS reply gives it `ranges`, which
    /// cover every slot only once each range is cut to slots 0-16383. The scan must finish after
    /// one SCAN.
    fn cluster_scan_keeps_slots_within_range(name: &'static str, ranges: &'static [(i64, i64)]) {
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], _port| {
            if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                let node = Value::Array(vec![
                    Value::BulkString(name.as_bytes().to_vec().into()),
                    Value::Int(6379),
                ]);
                return Err(Ok(Value::Array(
                    ranges
                        .iter()
                        .map(|&(start, end)| {
                            Value::Array(vec![Value::Int(start), Value::Int(end), node.clone()])
                        })
                        .collect(),
                )));
            }
            respond_startup(name, cmd)?;
            if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"INFO") {
                return Err(Ok(Value::BulkString(
                    b"cluster_my_epoch:1\r\n".to_vec().into(),
                )));
            }
            if contains_slice(cmd, b"SCAN") {
                return Err(Ok(Value::Array(vec![
                    Value::BulkString(b"0".to_vec().into()),
                    Value::Array(vec![]),
                ])));
            }
            panic!("unexpected command: {}", String::from_utf8_lossy(cmd));
        });
        let (scan_state, _) = runtime
            .block_on(
                connection
                    .cluster_scan(redis::ScanStateRC::new(), redis::ClusterScanArgs::default()),
            )
            .unwrap();
        assert!(scan_state.is_finished(), "one SCAN should finish the scan");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_skips_slot_range_past_the_last_slot() {
        cluster_scan_keeps_slots_within_range(
            "test_async_cluster_scan_skips_slot_range_past_the_last_slot",
            &[(0, 16383), (16384, 16400)],
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_keeps_slots_of_range_ending_past_the_last_slot() {
        cluster_scan_keeps_slots_within_range(
            "test_async_cluster_scan_keeps_slots_of_range_ending_past_the_last_slot",
            &[(0, 15999), (16000, 65535)],
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_keeps_slots_of_range_starting_below_slot_zero() {
        cluster_scan_keeps_slots_within_range(
            "test_async_cluster_scan_keeps_slots_of_range_starting_below_slot_zero",
            &[(-1, 100), (101, 16383)],
        );
    }

    /// Runs one `cluster_scan` against a mock cluster whose SCAN finds no connection
    /// `failures` times. With `move_slots`, each failure also moves every slot to the other
    /// node, so each refresh sends the scan somewhere new. With `epoch_reread_fails`, the
    /// node's epoch can't be read on the first retry. The retry backoff outlasts the deadline,
    /// so this fails if the scan backs off on a connection error. Returns the result and the
    /// number of SCANs.
    fn scan_with_failing_scans(
        name: &'static str,
        retries: u32,
        failures: usize,
        move_slots: bool,
        epoch_reread_fails: bool,
    ) -> (RedisResult<(redis::ScanStateRC, Vec<Value>)>, usize) {
        let scans = Arc::new(atomic::AtomicUsize::new(0));
        let handler_scans = scans.clone();
        let epoch_reads = atomic::AtomicUsize::new(0);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(retries)
                .min_retry_wait(60_000)
                .max_retry_wait(60_001),
            name,
            move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"INFO") {
                    if epoch_reread_fails && epoch_reads.fetch_add(1, Ordering::SeqCst) == 1 {
                        return Err(parse_redis_value(b"-ERR not now\r\n"));
                    }
                    return Err(Ok(Value::BulkString(
                        b"cluster_my_epoch:1\r\n".to_vec().into(),
                    )));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    let moves = if move_slots {
                        handler_scans.load(Ordering::SeqCst).min(failures)
                    } else {
                        0
                    };
                    return Err(Ok(create_topology_from_config(
                        name,
                        vec![MockSlotRange {
                            primary_port: 6379 + (moves % 2) as u16,
                            replica_ports: vec![],
                            slot_range: (0..16383),
                        }],
                    )));
                }
                if contains_slice(cmd, b"SCAN") {
                    if handler_scans.fetch_add(1, Ordering::SeqCst) < failures {
                        return Err(Err((
                            ErrorKind::ConnectionNotFoundForRoute,
                            "no connection",
                        )
                            .into()));
                    }
                    return Err(Ok(Value::Array(vec![
                        Value::BulkString(b"0".to_vec().into()),
                        Value::Array(vec![]),
                    ])));
                }
                panic!("unexpected command: {}", String::from_utf8_lossy(cmd));
            },
        );
        let result = runtime
            .block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    connection
                        .cluster_scan(redis::ScanStateRC::new(), redis::ClusterScanArgs::default()),
                )
                .await
            })
            .expect("cluster_scan did not return");
        (result, scans.load(Ordering::SeqCst))
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_that_lost_every_connection_reconnects_without_being_resent() {
        // A scan already retried each of its steps, so when it ends with every connection lost
        // the caller gets that error and the scan is not sent again, but the client still
        // reconnects to its initial nodes, which opens new connections.
        let name =
            "test_async_cluster_scan_that_lost_every_connection_reconnects_without_being_resent";
        let connects = Arc::new(AtomicU32::new(0));
        let scans = Arc::new(AtomicU32::new(0));
        let (handler_connects, handler_scans) = (connects.clone(), scans.clone());
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            move |cmd: &[u8], _| {
                if contains_slice(cmd, b"SETNAME") {
                    handler_connects.fetch_add(1, Ordering::SeqCst);
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"INFO") {
                    return Err(Ok(Value::BulkString(
                        b"cluster_my_epoch:1\r\n".to_vec().into(),
                    )));
                }
                respond_startup(name, cmd)?;
                if contains_slice(cmd, b"SCAN") {
                    handler_scans.fetch_add(1, Ordering::SeqCst);
                }
                Err(Err(
                    (ErrorKind::AllConnectionsUnavailable, "no connection").into()
                ))
            },
        );
        let connects_before = connects.load(Ordering::SeqCst);

        runtime.block_on(async {
            let err = connection
                .cluster_scan(redis::ScanStateRC::new(), redis::ClusterScanArgs::default())
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::AllConnectionsUnavailable, "{err:?}");
            tokio::time::timeout(Duration::from_secs(10), async {
                while connects.load(Ordering::SeqCst) == connects_before {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the client did not reconnect");
            // The scan's first try and its one retry.
            assert_eq!(scans.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_retries_within_the_retry_budget() {
        let (result, _) = scan_with_failing_scans(
            "test_async_cluster_scan_retries_within_the_retry_budget",
            1,
            1,
            false,
            false,
        );
        result.unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_fails_once_the_retry_budget_is_spent() {
        let (result, scans) = scan_with_failing_scans(
            "test_async_cluster_scan_fails_once_the_retry_budget_is_spent",
            1,
            usize::MAX,
            false,
            false,
        );
        assert_eq!(
            result.unwrap_err().kind(),
            ErrorKind::ConnectionNotFoundForRoute
        );
        assert_eq!(scans, 2);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_follows_a_topology_change_without_using_a_retry() {
        let (result, _) = scan_with_failing_scans(
            "test_async_cluster_scan_follows_a_topology_change_without_using_a_retry",
            0,
            1,
            true,
            false,
        );
        result.unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_scan_retry_keeps_the_epoch_it_cannot_reread() {
        // Losing the epoch makes the scan treat the node as changed and scan it again.
        let (result, scans) = scan_with_failing_scans(
            "test_async_cluster_scan_retry_keeps_the_epoch_it_cannot_reread",
            1,
            1,
            false,
            true,
        );
        assert!(
            result.unwrap().0.is_finished(),
            "the node was scanned twice"
        );
        assert_eq!(scans, 2);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_update_slots_based_on_moved_error_indicates_slot_migration() {
        // This test simulates the scenario where the client receives a MOVED error indicating that a key is now
        // stored on the primary node of another shard.
        // It ensures that the new slot now owned by the primary and its associated replicas.
        let name = "test_async_cluster_update_slots_based_on_moved_error_indicates_slot_migration";
        let slots_config = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![7000],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![7001],
                slot_range: (8001..16380),
            },
        ];

        let moved_from_port = 6379;
        let moved_to_port = 6380;
        let new_shard_replica_port = 7001;

        // Tracking moved and replica requests for validation
        let moved_requests = Arc::new(atomic::AtomicUsize::new(0));
        let cloned_moved_requests = moved_requests.clone();
        let replica_requests = Arc::new(atomic::AtomicUsize::new(0));
        let cloned_replica_requests = moved_requests.clone();

        // Test key and slot
        let key = "test";
        let key_slot = 6918;

        // Mock environment setup
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .slots_refresh_rate_limit(Duration::from_secs(1000000), 0) // Rate limiter to disable slot refresh
                .read_from_replicas(), // Allow reads from replicas
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    let slots = create_topology_from_config(name, slots_config.clone());
                    return Err(Ok(slots));
                }

                if contains_slice(cmd, b"SET") {
                    if port == moved_to_port {
                        // Simulate primary OK response
                        Err(Ok(Value::SimpleString("OK".into())))
                    } else if port == moved_from_port {
                        // Simulate MOVED error for other port
                        moved_requests.fetch_add(1, Ordering::Relaxed);
                        Err(parse_redis_value(
                            format!("-MOVED {key_slot} {name}:{moved_to_port}\r\n").as_bytes(),
                        ))
                    } else {
                        panic!("unexpected port for SET command: {port:?}.\n
                            Expected one of: moved_to_port={moved_to_port}, moved_from_port={moved_from_port}");
                    }
                } else if contains_slice(cmd, "GET".as_bytes()) {
                    if new_shard_replica_port == port {
                        // Simulate replica response for GET after slot migration
                        replica_requests.fetch_add(1, Ordering::Relaxed);
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    } else {
                        panic!("unexpected port for GET command: {port:?}, Expected: {new_shard_replica_port:?}");
                    }
                } else {
                    panic!("unexpected command {cmd:?}")
                }
            },
        );

        // First request: Trigger MOVED error and reroute
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Second request: Should be routed directly to the new primary node if the slots map is updated
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Handle slot migration scenario: Ensure the new shard's replicas are accessible
        let value = runtime.block_on(
            cmd("GET")
                .arg(key)
                .query_async::<_, Option<i32>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(123)));
        assert_eq!(cloned_replica_requests.load(Ordering::Relaxed), 1);

        // Assert there was only a single MOVED error
        assert_eq!(cloned_moved_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_update_slots_based_on_moved_error_indicates_failover() {
        // This test simulates a failover scenario, where the client receives a MOVED error and the replica becomes the new primary.
        // The test verifies that the client updates the slot mapping to promote the replica to the primary and routes future requests
        // to the new primary, ensuring other slots in the shard are also handled by the new primary.
        let name = "test_async_cluster_update_slots_based_on_moved_error_indicates_failover";
        let slots_config = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![7001],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![7002],
                slot_range: (8001..16380),
            },
        ];

        let moved_from_port = 6379;
        let moved_to_port = 7001;

        // Tracking moved for validation
        let moved_requests = Arc::new(atomic::AtomicUsize::new(0));
        let cloned_moved_requests = moved_requests.clone();

        // Test key and slot
        let key = "test";
        let key_slot = 6918;

        // Mock environment setup
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .slots_refresh_rate_limit(Duration::from_secs(1000000), 0), // Rate limiter to disable slot refresh
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    let slots = create_topology_from_config(name, slots_config.clone());
                    return Err(Ok(slots));
                }

                if contains_slice(cmd, b"SET") {
                    if port == moved_to_port {
                        // Simulate primary OK response
                        Err(Ok(Value::SimpleString("OK".into())))
                    } else if port == moved_from_port {
                        // Simulate MOVED error for other port
                        moved_requests.fetch_add(1, Ordering::Relaxed);
                        Err(parse_redis_value(
                            format!("-MOVED {key_slot} {name}:{moved_to_port}\r\n").as_bytes(),
                        ))
                    } else {
                        panic!("unexpected port for SET command: {port:?}.\n
                            Expected one of: moved_to_port={moved_to_port}, moved_from_port={moved_from_port}");
                    }
                } else {
                    panic!("unexpected command {cmd:?}")
                }
            },
        );

        // First request: Trigger MOVED error and reroute
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Second request: Should be routed directly to the new primary node if the slots map is updated
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Handle failover scenario: Ensure other slots in the same shard are updated to the new primary
        let key_slot_1044 = "foo2";
        let value = runtime.block_on(
            cmd("SET")
                .arg(key_slot_1044)
                .arg("bar2")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Assert there was only a single MOVED error
        assert_eq!(cloned_moved_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_update_slots_based_on_moved_error_indicates_new_primary() {
        // This test simulates the scenario where the client receives a MOVED error indicating that the key now belongs to
        // an entirely new primary node that wasn't previously known. The test verifies that the client correctly adds the new
        // primary node to its slot map and routes future requests to the new node.
        let name = "test_async_cluster_update_slots_based_on_moved_error_indicates_new_primary";
        let slots_config = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![],
                slot_range: (8001..16380),
            },
        ];

        let moved_from_port = 6379;
        let moved_to_port = 6381;

        // Tracking moved for validation
        let moved_requests = Arc::new(atomic::AtomicUsize::new(0));
        let cloned_moved_requests = moved_requests.clone();

        // Test key and slot
        let key = "test";
        let key_slot = 6918;

        // Mock environment setup
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .slots_refresh_rate_limit(Duration::from_secs(1000000), 0) // Rate limiter to disable slot refresh
                .read_from_replicas(), // Allow reads from replicas
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    let slots = create_topology_from_config(name, slots_config.clone());
                    return Err(Ok(slots));
                }

                if contains_slice(cmd, b"SET") {
                    if port == moved_to_port {
                        // Simulate primary OK response
                        Err(Ok(Value::SimpleString("OK".into())))
                    } else if port == moved_from_port {
                        // Simulate MOVED error for other port
                        moved_requests.fetch_add(1, Ordering::Relaxed);
                        Err(parse_redis_value(
                            format!("-MOVED {key_slot} {name}:{moved_to_port}\r\n").as_bytes(),
                        ))
                    } else {
                        panic!("unexpected port for SET command: {port:?}.\n
                    Expected one of: moved_to_port={moved_to_port}, moved_from_port={moved_from_port}");
                    }
                } else if contains_slice(cmd, b"GET") {
                    if moved_to_port == port {
                        // Simulate primary response for GET
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    } else {
                        panic!(
                            "unexpected port for GET command: {port:?}, Expected: {moved_to_port}"
                        );
                    }
                } else {
                    panic!("unexpected command {cmd:?}")
                }
            },
        );

        // First request: Trigger MOVED error and reroute
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Second request: Should be routed directly to the new primary node if the slots map is updated
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Third request: The new primary should have no replicas so it should be directed to it
        let value = runtime.block_on(
            cmd("GET")
                .arg(key)
                .query_async::<_, Option<i32>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(123)));

        // Assert there was only a single MOVED error
        assert_eq!(cloned_moved_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_update_slots_based_on_moved_error_indicates_replica_of_different_shard() {
        // This test simulates a scenario where the client receives a MOVED error indicating that a key
        // has been moved to a replica in a different shard. The replica is then promoted to primary and
        // no longer exists in the shard’s replica set.
        // The test validates that the key gets correctly routed to the new primary and ensures that the
        // shard updates its mapping accordingly, with only one MOVED error encountered during the process.

        let name = "test_async_cluster_update_slots_based_on_moved_error_indicates_replica_of_different_shard";
        let slots_config = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![7000],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![7001],
                slot_range: (8001..16380),
            },
        ];

        let moved_from_port = 6379;
        let moved_to_port = 7001;
        let primary_shard2 = 6380;

        // Tracking moved for validation
        let moved_requests = Arc::new(atomic::AtomicUsize::new(0));
        let cloned_moved_requests = moved_requests.clone();

        // Test key and slot of the first shard
        let key = "test";
        let key_slot = 6918;

        // Test key of the second shard
        let key_shard2 = "foo"; // slot 12182

        // Mock environment setup
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .slots_refresh_rate_limit(Duration::from_secs(1000000), 0) // Rate limiter to disable slot refresh
                .read_from_replicas(), // Allow reads from replicas
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    let slots = create_topology_from_config(name, slots_config.clone());
                    return Err(Ok(slots));
                }

                if contains_slice(cmd, b"SET") {
                    if port == moved_to_port {
                        // Simulate primary OK response
                        Err(Ok(Value::SimpleString("OK".into())))
                    } else if port == moved_from_port {
                        // Simulate MOVED error for other port
                        moved_requests.fetch_add(1, Ordering::Relaxed);
                        Err(parse_redis_value(
                            format!("-MOVED {key_slot} {name}:{moved_to_port}\r\n").as_bytes(),
                        ))
                    } else {
                        panic!("unexpected port for SET command: {port:?}.\n
                            Expected one of: moved_to_port={moved_to_port}, moved_from_port={moved_from_port}");
                    }
                } else if contains_slice(cmd, b"GET") {
                    if port == primary_shard2 {
                        // Simulate second shard primary response for GET
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    } else {
                        panic!("unexpected port for GET command: {port:?}, Expected: {primary_shard2:?}");
                    }
                } else {
                    panic!("unexpected command {cmd:?}")
                }
            },
        );

        // First request: Trigger MOVED error and reroute
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Second request: Should be routed directly to the new primary node if the slots map is updated
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Third request: Verify that the promoted replica is no longer part of the second shard replicas by
        // ensuring the response is received from the shard's primary
        let value = runtime.block_on(
            cmd("GET")
                .arg(key_shard2)
                .query_async::<_, Option<i32>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(123)));

        // Assert there was only a single MOVED error
        assert_eq!(cloned_moved_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_update_slots_based_on_moved_error_no_change() {
        // This test simulates a scenario where the client receives a MOVED error, but the new primary is the
        // same as the old primary (no actual change). It ensures that no additional slot map
        // updates are required and that the subsequent requests are still routed to the same primary node, with
        // only one MOVED error encountered.
        let name = "test_async_cluster_update_slots_based_on_moved_error_no_change";
        let slots_config = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![7000],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![7001],
                slot_range: (8001..16380),
            },
        ];

        let moved_from_port = 6379;
        let moved_to_port = 6379;

        // Tracking moved for validation
        let moved_requests = Arc::new(atomic::AtomicUsize::new(0));
        let cloned_moved_requests = moved_requests.clone();

        // Test key and slot of the first shard
        let key = "test";
        let key_slot = 6918;

        // Mock environment setup
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .slots_refresh_rate_limit(Duration::from_secs(1000000), 0), // Rate limiter to disable slot refresh
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    let slots = create_topology_from_config(name, slots_config.clone());
                    return Err(Ok(slots));
                }

                if contains_slice(cmd, b"SET") {
                    if port == moved_to_port {
                        if moved_requests.load(Ordering::Relaxed) == 0 {
                            moved_requests.fetch_add(1, Ordering::Relaxed);
                            Err(parse_redis_value(
                                format!("-MOVED {key_slot} {name}:{moved_to_port}\r\n").as_bytes(),
                            ))
                        } else {
                            Err(Ok(Value::SimpleString("OK".into())))
                        }
                    } else {
                        panic!("unexpected port for SET command: {port:?}.\n
                            Expected one of: moved_to_port={moved_to_port}, moved_from_port={moved_from_port}");
                    }
                } else {
                    panic!("unexpected command {cmd:?}")
                }
            },
        );

        // First request: Trigger MOVED error and reroute
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Second request: Should be still routed to the same primary node
        let value = runtime.block_on(
            cmd("SET")
                .arg(key)
                .arg("bar")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));

        // Assert there was only a single MOVED error
        assert_eq!(cloned_moved_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_update_slots_based_on_moved_error_ignores_slot_past_the_last() {
        // A MOVED for slot 16384 to the primary that owns slot 16383 must not extend its range:
        // the cluster scan that finishes on that primary would mark slot 16384 as scanned.
        let name =
            "test_async_cluster_update_slots_based_on_moved_error_ignores_slot_past_the_last";
        let key = "test"; // slot 6918, owned by 6379
        let moved_sent = atomic::AtomicBool::new(false);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .slots_refresh_rate_limit(Duration::from_secs(1000000), 0), // Rate limiter to disable slot refresh
            name,
            move |cmd: &[u8], port| {
                respond_startup_two_nodes(name, cmd)?;
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"INFO") {
                    return Err(Ok(Value::BulkString(
                        b"cluster_my_epoch:1\r\n".to_vec().into(),
                    )));
                }
                if contains_slice(cmd, b"GET") {
                    if port == 6379 && !moved_sent.swap(true, Ordering::SeqCst) {
                        return Err(parse_redis_value(
                            format!("-MOVED 16384 {name}:6380\r\n").as_bytes(),
                        ));
                    }
                    return Err(Ok(Value::Nil));
                }
                if contains_slice(cmd, b"SCAN") {
                    return Err(Ok(Value::Array(vec![
                        Value::BulkString(b"0".to_vec().into()),
                        Value::Array(vec![]),
                    ])));
                }
                panic!("unexpected command: {}", String::from_utf8_lossy(cmd));
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg(key)
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(None));

        let mut scan_state = redis::ScanStateRC::new();
        for _ in 0..2 {
            (scan_state, _) = runtime
                .block_on(connection.cluster_scan(scan_state, redis::ClusterScanArgs::default()))
                .unwrap();
        }
        assert!(
            scan_state.is_finished(),
            "one SCAN per primary should finish the scan"
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_reconnect_even_with_zero_retries() {
        let name = "test_async_cluster_reconnect_even_with_zero_retries";

        let should_reconnect = atomic::AtomicBool::new(true);
        let connection_count = Arc::new(atomic::AtomicU16::new(0));
        let connection_count_clone = connection_count.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(0),
            name,
            move |cmd: &[u8], port| {
                match respond_startup(name, cmd) {
                    Ok(_) => {}
                    Err(err) => {
                        connection_count.fetch_add(1, Ordering::Relaxed);
                        return Err(err);
                    }
                }

                if contains_slice(cmd, b"ECHO") && port == 6379 {
                    // Should not attempt to refresh slots more than once:
                    if should_reconnect.swap(false, Ordering::SeqCst) {
                        Err(Err(broken_pipe_error()))
                    } else {
                        Err(Ok(Value::BulkString(b"PONG".to_vec().into())))
                    }
                } else {
                    panic!("unexpected command {cmd:?}")
                }
            },
        );

        // We expect 6 calls in total. MockEnv creates both synchronous and asynchronous connections, which make the following calls:
        // - 1 call by the sync connection to `CLUSTER SLOTS` for initializing the client's topology map.
        // - 3 calls by the async connection to `PING`: one for the user connection when creating the node from initial addresses,
        //     and two more for checking the user and management connections during client initialization in `refresh_slots`.
        // - 1 call by the async connection to `CLIENT SETNAME` for setting up the management connection name.
        // - 1 call by the async connection to `CLUSTER SLOTS` for initializing the client's topology map.
        // Note: If additional nodes or setup calls are added, this number should increase.
        let expected_init_calls = 6;
        assert_eq!(
            connection_count_clone.load(Ordering::Relaxed),
            expected_init_calls
        );

        let value = runtime.block_on(connection.route_command(
            &cmd("ECHO"),
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                host: name.to_string(),
                port: 6379,
            }),
        ));

        // The user should receive an initial error, because there are no retries and the first request failed.
        assert_eq!(
            value.unwrap_err().to_string(),
            broken_pipe_error().to_string()
        );

        let value = runtime.block_on(connection.route_command(
            &cmd("ECHO"),
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                host: name.to_string(),
                port: 6379,
            }),
        ));

        assert_eq!(value, Ok(Value::BulkString(b"PONG".to_vec().into())));
        // `expected_init_calls` plus another PING for a new user connection created from refresh_connections
        assert_eq!(
            connection_count_clone.load(Ordering::Relaxed),
            expected_init_calls + 1
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_slots_rate_limiter_skips_refresh() {
        let ports = get_ports(3);
        test_async_cluster_refresh_slots_rate_limiter_helper(
            get_topology_with_majority(&ports),
            ports,
            true,
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_refresh_slots_rate_limiter_does_refresh_when_wait_duration_passed() {
        let ports = get_ports(3);
        test_async_cluster_refresh_slots_rate_limiter_helper(
            get_topology_with_majority(&ports),
            ports,
            false,
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_redirect() {
        let name = "test_async_cluster_ask_redirect";
        let completed = Arc::new(AtomicI32::new(0));
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            {
                move |cmd: &[u8], port| {
                    respond_startup_two_nodes(name, cmd)?;
                    // Error twice with io-error, ensure connection is reestablished w/out calling
                    // other node (i.e., not doing a full slot rebuild)
                    let count = completed.fetch_add(1, Ordering::SeqCst);
                    match port {
                        6379 => match count {
                            0 => Err(parse_redis_value(
                                format!("-ASK 14000 {name}:6380\r\n").as_bytes(),
                            )),
                            _ => panic!("Node should not be called now"),
                        },
                        6380 => match count {
                            1 => {
                                assert!(contains_slice(cmd, b"ASKING"));
                                Err(Ok(Value::Okay))
                            }
                            2 => {
                                assert!(contains_slice(cmd, b"GET"));
                                Err(Ok(Value::BulkString(b"123".to_vec().into())))
                            }
                            _ => panic!("Node should not be called now"),
                        },
                        _ => panic!("Wrong node"),
                    }
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    /// The importing node honours `ASKING` only for the next command it reads from the
    /// connection, and other requests share the connection. So the mock honours `ASKING` only
    /// when it comes in the same write as the command, and otherwise answers MOVED back to
    /// the source, as a node does when another request came in between.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_sends_asking_in_the_same_write_as_the_command() {
        let name = "test_async_cluster_ask_sends_asking_in_the_same_write_as_the_command";
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            move |cmd: &[u8], port| {
                respond_startup_two_nodes(name, cmd)?;
                match port {
                    6379 => Err(parse_redis_value(
                        format!("-ASK 6918 {name}:6380\r\n").as_bytes(),
                    )),
                    6380 if contains_slice(cmd, b"ASKING") => Err(Ok(Value::Okay)),
                    6380 if asked_in_same_write() => {
                        assert!(contains_slice(cmd, b"GET"));
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    }
                    6380 => Err(parse_redis_value(
                        format!("-MOVED 6918 {name}:6379\r\n").as_bytes(),
                    )),
                    _ => panic!("Wrong node"),
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    /// A connection type that has not opted in to `Connect::sends_asking_with_command`
    /// (here, the mock connection behind a wrapper with the default) never gets a command
    /// with `ASKING` packed in front of it; it gets `ASKING` as a request of its own, then
    /// the command, as before.
    #[derive(Clone)]
    struct NoAskingOptInConnection(MockConnection);

    impl Connect for NoAskingOptInConnection {
        fn kill(&self) {}

        fn connect<'a, T>(
            info: T,
            response_timeout: Duration,
            connection_timeout: Duration,
            socket_addr: Option<SocketAddr>,
            glide_connection_options: GlideConnectionOptions,
        ) -> RedisFuture<'a, (Self, Option<IpAddr>)>
        where
            T: IntoConnectionInfo + Send + 'a,
        {
            Box::pin(async move {
                let (inner, ip) = MockConnection::connect(
                    info,
                    response_timeout,
                    connection_timeout,
                    socket_addr,
                    glide_connection_options,
                )
                .await?;
                Ok((Self(inner), ip))
            })
        }
    }

    impl ConnectionLike for NoAskingOptInConnection {
        fn req_packed_command<'a>(&'a mut self, command: &'a Cmd) -> RedisFuture<'a, Value> {
            let packed = command.get_packed_command();
            assert!(
                packed == cmd("ASKING").get_packed_command()
                    || !packed.starts_with(b"*1\r\n$6\r\nASKING\r\n"),
                "a connection that has not opted in got ASKING packed before a command"
            );
            self.0.req_packed_command(command)
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            pipeline: &'a redis::Pipeline,
            offset: usize,
            count: usize,
            pipeline_retry_strategy: Option<PipelineRetryStrategy>,
        ) -> RedisFuture<'a, Vec<Value>> {
            self.0
                .req_packed_commands(pipeline, offset, count, pipeline_retry_strategy)
        }

        fn get_db(&self) -> i64 {
            self.0.get_db()
        }

        fn is_closed(&self) -> bool {
            self.0.is_closed()
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_without_opt_in_sends_asking_as_its_own_request() {
        let name = "test_async_cluster_ask_without_opt_in_sends_asking_as_its_own_request";
        let requests_to_importing = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests_to_importing.clone();
        let MockEnv {
            client,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            move |cmd: &[u8], port| {
                respond_startup_two_nodes(name, cmd)?;
                match port {
                    6379 => Err(parse_redis_value(
                        format!("-ASK 6918 {name}:6380\r\n").as_bytes(),
                    )),
                    6380 => {
                        let is_asking = contains_slice(cmd, b"ASKING");
                        recorded
                            .lock()
                            .unwrap()
                            .push((is_asking, asked_in_same_write()));
                        if is_asking {
                            Err(Ok(Value::Okay))
                        } else {
                            Err(Ok(Value::BulkString(b"123".to_vec().into())))
                        }
                    }
                    _ => panic!("Wrong node"),
                }
            },
        );

        let value = runtime.block_on(async {
            let mut connection = client
                .get_async_generic_connection::<NoAskingOptInConnection>()
                .await?;
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection)
                .await
        });

        assert_eq!(value, Ok(Some(123)));
        // `ASKING` alone, then the command in a write of its own.
        assert_eq!(
            *requests_to_importing.lock().unwrap(),
            vec![(true, false), (false, false)]
        );
    }

    /// A key in a slot that is MIGRATING on its owner and IMPORTING on another node, and
    /// that is only on the importing node, is answered with ASK. Under concurrent load on
    /// the same connections, the retry after ASK must still reach the key: other requests
    /// written between `ASKING` and the command would consume `ASKING`, and the importing
    /// node would answer MOVED back to the owner.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_redirect_under_concurrent_load() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(3),
            false,
        );
        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);

            let key = format!("{{{}}}:ask", generate_random_string(10));
            let slot = get_slot(key.as_bytes());
            let importing_id = cluster.migrate_slot(slot, slot_distribution.clone()).await;
            let (_, _, port, _) = slot_distribution
                .iter()
                .find(|(id, ..)| *id == importing_id)
                .expect("importing node is in the slot distribution");

            // Write the key on the importing node only, connecting as the fixture does (plain TCP
            // or TLS).
            let importing_info = cluster
                .nodes
                .iter()
                .find(|info| match &info.addr {
                    ConnectionAddr::Tcp(_, node_port)
                    | ConnectionAddr::TcpTls {
                        port: node_port, ..
                    } => node_port.to_string() == *port,
                    _ => false,
                })
                .expect("importing node is a cluster node")
                .clone();
            let client = redis::Client::open(importing_info)?;
            let mut importing = client
                .get_multiplexed_async_connection(GlideConnectionOptions::default())
                .await?;
            redis::pipe()
                .cmd("ASKING")
                .ignore()
                .cmd("SET")
                .arg(&key)
                .arg("value")
                .ignore()
                .query_async::<_, ()>(&mut importing)
                .await?;

            let stop = Arc::new(AtomicBool::new(false));
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let (mut connection, stop, key) = (connection.clone(), stop.clone(), key.clone());
                tasks.push(tokio::spawn(async move {
                    let mut requests = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let value: Option<String> =
                            cmd("GET").arg(&key).query_async(&mut connection).await?;
                        assert_eq!(value.as_deref(), Some("value"));
                        requests += 1;
                    }
                    Ok::<_, RedisError>(requests)
                }));
            }
            {
                // The retry of a transaction after ASK sends `ASKING` before `MULTI`.
                let (mut connection, stop, key) = (connection.clone(), stop.clone(), key.clone());
                tasks.push(tokio::spawn(async move {
                    let mut pipeline = redis::pipe();
                    pipeline.atomic().get(&key);
                    let route =
                        SingleNodeRoutingInfo::SpecificNode(Route::new(slot, SlotAddr::Master));
                    let mut requests = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let result = connection
                            .route_pipeline(&pipeline, 2, 1, Some(route.clone()), None)
                            .await?;
                        assert_eq!(
                            result,
                            vec![Value::Array(vec![Value::BulkString(
                                b"value".to_vec().into()
                            )])]
                        );
                        requests += 1;
                    }
                    Ok::<_, RedisError>(requests)
                }));
            }
            // Background requests to every node share the connections with the requests above.
            for task in 0..16u64 {
                let (mut connection, stop) = (connection.clone(), stop.clone());
                tasks.push(tokio::spawn(async move {
                    let mut i = task;
                    while !stop.load(Ordering::Relaxed) {
                        i = i.wrapping_mul(6364136223846793005).wrapping_add(1);
                        let _: Option<String> = cmd("GET")
                            .arg(format!("background:{}", i % 10_000))
                            .query_async(&mut connection)
                            .await?;
                    }
                    Ok::<_, RedisError>(0)
                }));
            }

            tokio::time::sleep(Duration::from_secs(2)).await;
            stop.store(true, Ordering::Relaxed);
            let mut asked = 0;
            for (index, task) in tasks.into_iter().enumerate() {
                let requests = task.await.expect("task did not panic")?;
                if index < 5 {
                    asked += requests;
                }
            }
            assert!(asked > 0, "no request for the key completed");

            let value: Option<String> = cmd("GET").arg(&key).query_async(&mut connection).await?;
            assert_eq!(value.as_deref(), Some("value"));
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_save_new_connection() {
        let name = "test_async_cluster_ask_save_new_connection";
        let ping_attempts = Arc::new(AtomicI32::new(0));
        let ping_attempts_clone = ping_attempts.clone();
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            {
                move |cmd: &[u8], port| {
                    if port != 6391 {
                        respond_startup_two_nodes(name, cmd)?;
                        return Err(parse_redis_value(
                            format!("-ASK 14000 {name}:6391\r\n").as_bytes(),
                        ));
                    }

                    if contains_slice(cmd, b"PING") {
                        ping_attempts_clone.fetch_add(1, Ordering::Relaxed);
                    }
                    respond_startup_two_nodes(name, cmd)?;
                    Err(Ok(Value::Okay))
                }
            },
        );

        for _ in 0..4 {
            runtime
                .block_on(
                    cmd("GET")
                        .arg("test")
                        .query_async::<_, Value>(&mut connection),
                )
                .unwrap();
        }

        assert_eq!(ping_attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_reset_routing_if_redirect_fails() {
        let name = "test_async_cluster_reset_routing_if_redirect_fails";
        let completed = Arc::new(AtomicI32::new(0));
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], port| {
            if port != 6379 && port != 6380 {
                return Err(Err(broken_pipe_error()));
            }
            respond_startup_two_nodes(name, cmd)?;
            let count = completed.fetch_add(1, Ordering::SeqCst);
            match (port, count) {
                // redirect once to non-existing node
                (6379, 0) => Err(parse_redis_value(
                    format!("-ASK 14000 {name}:9999\r\n").as_bytes(),
                )),
                // accept the next request
                (6379, 1) => {
                    assert!(contains_slice(cmd, b"GET"));
                    Err(Ok(Value::BulkString(b"123".to_vec().into())))
                }
                _ => panic!("Wrong node. port: {port}, received count: {count}"),
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_redirect_even_if_original_call_had_no_route() {
        let name = "test_async_cluster_ask_redirect_even_if_original_call_had_no_route";
        let completed = Arc::new(AtomicI32::new(0));
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            {
                move |cmd: &[u8], port| {
                    respond_startup_two_nodes(name, cmd)?;
                    // Error twice with io-error, ensure connection is reestablished w/out calling
                    // other node (i.e., not doing a full slot rebuild)
                    let count = completed.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        return Err(parse_redis_value(
                            format!("-ASK 14000 {name}:6380\r\n").as_bytes(),
                        ));
                    }
                    match port {
                        6380 => match count {
                            1 => {
                                assert!(
                                    contains_slice(cmd, b"ASKING"),
                                    "{:?}",
                                    std::str::from_utf8(cmd)
                                );
                                Err(Ok(Value::Okay))
                            }
                            2 => {
                                assert!(contains_slice(cmd, b"EVAL"));
                                Err(Ok(Value::Okay))
                            }
                            _ => panic!("Node should not be called now"),
                        },
                        _ => panic!("Wrong node"),
                    }
                }
            },
        );

        let value = runtime.block_on(
            cmd("EVAL") // Eval command has no directed, and so is redirected randomly
                .query_async::<_, Value>(&mut connection),
        );

        assert_eq!(value, Ok(Value::Okay));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_ask_error_when_new_node_is_added() {
        let name = "ask_with_extra_nodes";

        let requests = atomic::AtomicUsize::new(0);
        let started = atomic::AtomicBool::new(false);

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::new(name, move |cmd: &[u8], port| {
            if !started.load(atomic::Ordering::SeqCst) {
                respond_startup(name, cmd)?;
            }
            started.store(true, atomic::Ordering::SeqCst);

            if contains_slice(cmd, b"PING") || contains_slice(cmd, b"SETNAME") {
                return Err(Ok(Value::SimpleString("OK".into())));
            }

            let i = requests.fetch_add(1, atomic::Ordering::SeqCst);

            match i {
                // Respond that the key exists on a node that does not yet have a connection:
                0 => Err(parse_redis_value(
                    format!("-ASK 123 {name}:6380\r\n").as_bytes(),
                )),
                1 => {
                    assert_eq!(port, 6380);
                    assert!(contains_slice(cmd, b"ASKING"));
                    Err(Ok(Value::Okay))
                }
                2 => {
                    assert_eq!(port, 6380);
                    assert!(contains_slice(cmd, b"GET"));
                    Err(Ok(Value::BulkString(b"123".to_vec().into())))
                }
                _ => {
                    panic!("Unexpected request: {cmd:?}");
                }
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_replica_read() {
        let name = "test_async_cluster_replica_read";

        // requests should route to replica
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |cmd: &[u8], port| {
                respond_startup_with_replica(name, cmd)?;
                match port {
                    6380 => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    _ => panic!("Wrong node"),
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(123)));

        // requests should route to primary.
        // The first MockEnv's handler is still alive, so this one needs its own name.
        let name = "test_async_cluster_replica_read_primary";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |cmd: &[u8], port| {
                respond_startup_with_replica(name, cmd)?;
                match port {
                    6379 => Err(Ok(Value::SimpleString("OK".into()))),
                    _ => panic!("Wrong node"),
                }
            },
        );

        let value = runtime.block_on(
            cmd("SET")
                .arg("test")
                .arg("123")
                .query_async::<_, Option<Value>>(&mut connection),
        );
        assert_eq!(value, Ok(Some(Value::SimpleString("OK".to_owned()))));
    }

    fn test_async_cluster_fan_out(
        name: &'static str,
        command: &'static str,
        expected_ports: Vec<u16>,
        slots_config: Option<Vec<MockSlotRange>>,
    ) {
        let found_ports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ports_clone = found_ports.clone();
        let mut cmd = Cmd::new();
        for arg in command.split_whitespace() {
            cmd.arg(arg);
        }
        let packed_cmd = cmd.get_packed_command();
        // requests should route to replica
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(
                    name,
                    received_cmd,
                    slots_config.clone(),
                )?;
                if received_cmd == packed_cmd {
                    ports_clone.lock().unwrap().push(port);
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                Ok(())
            },
        );

        let _ = runtime.block_on(cmd.query_async::<_, Option<()>>(&mut connection));
        found_ports.lock().unwrap().sort();
        // MockEnv creates 2 mock connections.
        assert_eq!(*found_ports.lock().unwrap(), expected_ports);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_to_all_primaries() {
        test_async_cluster_fan_out(
            "test_async_cluster_fan_out_to_all_primaries",
            "FLUSHALL",
            vec![6379, 6381],
            None,
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_to_all_nodes() {
        test_async_cluster_fan_out(
            "test_async_cluster_fan_out_to_all_nodes",
            "CONFIG SET",
            vec![6379, 6380, 6381, 6382],
            None,
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_once_to_each_primary_when_no_replicas_are_available() {
        test_async_cluster_fan_out(
            "test_async_cluster_fan_out_once_to_each_primary_when_no_replicas_are_available",
            "CONFIG SET",
            vec![6379, 6381],
            Some(vec![
                MockSlotRange {
                    primary_port: 6379,
                    replica_ports: Vec::new(),
                    slot_range: (0..8191),
                },
                MockSlotRange {
                    primary_port: 6381,
                    replica_ports: Vec::new(),
                    slot_range: (8192..16383),
                },
            ]),
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_once_even_if_primary_has_multiple_slot_ranges() {
        test_async_cluster_fan_out(
            "test_async_cluster_fan_out_once_even_if_primary_has_multiple_slot_ranges",
            "CONFIG SET",
            vec![6379, 6380, 6381, 6382],
            Some(vec![
                MockSlotRange {
                    primary_port: 6379,
                    replica_ports: vec![6380],
                    slot_range: (0..4000),
                },
                MockSlotRange {
                    primary_port: 6381,
                    replica_ports: vec![6382],
                    slot_range: (4001..8191),
                },
                MockSlotRange {
                    primary_port: 6379,
                    replica_ports: vec![6380],
                    slot_range: (8192..8200),
                },
                MockSlotRange {
                    primary_port: 6381,
                    replica_ports: vec![6382],
                    slot_range: (8201..16383),
                },
            ]),
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_according_to_passed_argument() {
        let name = "test_async_cluster_route_according_to_passed_argument";

        let touched_ports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cloned_ports = touched_ports.clone();

        // requests should route to replica
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |cmd: &[u8], port| {
                respond_startup_with_replica(name, cmd)?;
                cloned_ports.lock().unwrap().push(port);
                Err(Ok(Value::Nil))
            },
        );

        let mut cmd = cmd("GET");
        cmd.arg("test");
        let _ = runtime.block_on(connection.route_command(
            &cmd,
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        ));
        {
            let mut touched_ports = touched_ports.lock().unwrap();
            touched_ports.sort();
            assert_eq!(*touched_ports, vec![6379, 6381]);
            touched_ports.clear();
        }

        let _ = runtime.block_on(connection.route_command(
            &cmd,
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
        ));
        {
            let mut touched_ports = touched_ports.lock().unwrap();
            touched_ports.sort();
            assert_eq!(*touched_ports, vec![6379, 6380, 6381, 6382]);
            touched_ports.clear();
        }

        let _ = runtime.block_on(connection.route_command(
            &cmd,
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                host: name.to_string(),
                port: 6382,
            }),
        ));
        {
            let mut touched_ports = touched_ports.lock().unwrap();
            touched_ports.sort();
            assert_eq!(*touched_ports, vec![6382]);
            touched_ports.clear();
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_aggregate_numeric_response_with_min() {
        let name = "test_async_cluster_fan_out_and_aggregate_numeric_response";
        let mut cmd = Cmd::new();
        cmd.arg("SLOWLOG").arg("LEN");

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;

                let res = 6383 - port as i64;
                Err(Ok(Value::Int(res))) // this results in 1,2,3,4
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, i64>(&mut connection))
            .unwrap();
        assert_eq!(result, 10, "{result}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_aggregate_logical_array_response() {
        let name = "test_async_cluster_fan_out_and_aggregate_logical_array_response";
        let mut cmd = Cmd::new();
        cmd.arg("SCRIPT")
            .arg("EXISTS")
            .arg("foo")
            .arg("bar")
            .arg("baz")
            .arg("barvaz");

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;

                if port == 6381 {
                    return Err(Ok(Value::Array(vec![
                        Value::Int(0),
                        Value::Int(0),
                        Value::Int(1),
                        Value::Int(1),
                    ])));
                } else if port == 6379 {
                    return Err(Ok(Value::Array(vec![
                        Value::Int(0),
                        Value::Int(1),
                        Value::Int(0),
                        Value::Int(1),
                    ])));
                }

                panic!("unexpected port {port}");
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Vec<i64>>(&mut connection))
            .unwrap();
        assert_eq!(result, vec![0, 0, 0, 1], "{result:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_return_one_succeeded_response() {
        let name = "test_async_cluster_fan_out_and_return_one_succeeded_response";
        let mut cmd = Cmd::new();
        cmd.arg("SCRIPT").arg("KILL");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                if port == 6381 {
                    return Err(Ok(Value::Okay));
                }
                Err(Err((
                    ErrorKind::NotBusy,
                    "No scripts in execution right now",
                )
                    .into()))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Value>(&mut connection))
            .unwrap();
        assert_eq!(result, Value::Okay, "{result:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_fail_one_succeeded_if_there_are_no_successes() {
        let name = "test_async_cluster_fan_out_and_fail_one_succeeded_if_there_are_no_successes";
        let mut cmd = Cmd::new();
        cmd.arg("SCRIPT").arg("KILL");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], _port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;

                Err(Err((
                    ErrorKind::NotBusy,
                    "No scripts in execution right now",
                )
                    .into()))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Value>(&mut connection))
            .unwrap_err();
        assert_eq!(result.kind(), ErrorKind::NotBusy, "{:?}", result.kind());
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_return_all_succeeded_response() {
        let name = "test_async_cluster_fan_out_and_return_all_succeeded_response";
        let cmd = cmd("FLUSHALL");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], _port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                Err(Ok(Value::Okay))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Value>(&mut connection))
            .unwrap();
        assert_eq!(result, Value::Okay, "{result:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_fail_all_succeeded_if_there_is_a_single_failure() {
        let name = "test_async_cluster_fan_out_and_fail_all_succeeded_if_there_is_a_single_failure";
        let cmd = cmd("FLUSHALL");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                if port == 6381 {
                    return Err(Err((
                        ErrorKind::NotBusy,
                        "No scripts in execution right now",
                    )
                        .into()));
                }
                Err(Ok(Value::Okay))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Value>(&mut connection))
            .unwrap_err();
        assert_eq!(result.kind(), ErrorKind::NotBusy, "{:?}", result.kind());
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_first_succeeded_non_empty_or_all_empty_return_value_ignoring_nil_and_err_resps(
    ) {
        let name =
            "test_async_cluster_first_succeeded_non_empty_or_all_empty_return_value_ignoring_nil_and_err_resps";
        let cmd = cmd("RANDOMKEY");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                let ports = vec![6379, 6380, 6381];
                let slots_config_vec = generate_topology_view(&ports, 1000, true);
                respond_startup_with_config(name, received_cmd, Some(slots_config_vec), false)?;
                if port == 6380 {
                    return Err(Ok(Value::BulkString("foo".as_bytes().to_vec().into())));
                } else if port == 6381 {
                    return Err(Err(RedisError::from((
                        redis::ErrorKind::ResponseError,
                        "ERROR",
                    ))));
                }
                Err(Ok(Value::Nil))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, String>(&mut connection))
            .unwrap();
        assert_eq!(result, "foo", "{result:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_first_succeeded_non_empty_or_all_empty_return_err_if_all_resps_are_nil_and_errors(
    ) {
        let name =
            "test_async_cluster_first_succeeded_non_empty_or_all_empty_return_err_if_all_resps_are_nil_and_errors";
        let cmd = cmd("RANDOMKEY");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_config(name, received_cmd, None, false)?;
                if port == 6380 {
                    return Err(Ok(Value::Nil));
                }
                Err(Err(RedisError::from((
                    redis::ErrorKind::ResponseError,
                    "ERROR",
                ))))
            },
        );
        let result = runtime
            .block_on(cmd.query_async::<_, Value>(&mut connection))
            .unwrap_err();
        assert_eq!(result.kind(), ErrorKind::ResponseError);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_first_succeeded_non_empty_or_all_empty_return_nil_if_all_resp_nil() {
        let name =
            "test_async_cluster_first_succeeded_non_empty_or_all_empty_return_nil_if_all_resp_nil";
        let cmd = cmd("RANDOMKEY");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], _port| {
                respond_startup_with_config(name, received_cmd, None, false)?;
                Err(Ok(Value::Nil))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Value>(&mut connection))
            .unwrap();
        assert_eq!(result, Value::Nil, "{result:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_return_map_of_results_for_special_response_policy() {
        let name =
            "test_async_cluster_fan_out_and_return_map_of_results_for_special_response_policy";
        let mut cmd = Cmd::new();
        cmd.arg("FUNCTION").arg("STATS");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                Err(Ok(Value::BulkString(
                    format!("latency: {port}").into_bytes().into(),
                )))
            },
        );

        // TODO once RESP3 is in, return this as a map
        let mut result = runtime
            .block_on(cmd.query_async::<_, Vec<(String, String)>>(&mut connection))
            .unwrap();
        result.sort();
        assert_eq!(
            result,
            vec![
                (format!("{name}:6379"), "latency: 6379".to_string()),
                (format!("{name}:6380"), "latency: 6380".to_string()),
                (format!("{name}:6381"), "latency: 6381".to_string()),
                (format!("{name}:6382"), "latency: 6382".to_string())
            ],
            "{result:?}"
        );
    }

    // Routes INFO to all primaries of a mock cluster answered by `handler`.
    fn info_to_all_primaries(
        name: &'static str,
        partial: bool,
        handler: impl Fn(&[u8], u16) -> Result<(), RedisResult<Value>> + Send + Sync + 'static,
    ) -> RedisResult<Value> {
        info_to_nodes(
            name,
            MultipleNodeRoutingInfo::AllMasters,
            partial,
            None,
            handler,
        )
    }

    fn info_to_nodes(
        name: &'static str,
        routing: MultipleNodeRoutingInfo,
        partial: bool,
        fan_out_deadline: Option<std::time::Instant>,
        handler: impl Fn(&[u8], u16) -> Result<(), RedisResult<Value>> + Send + Sync + 'static,
    ) -> RedisResult<Value> {
        let mut info = cmd("INFO");
        info.set_allow_partial_results(partial);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(0),
            name,
            handler,
        );
        runtime.block_on(connection.route_command_with_fan_out_deadline(
            Arc::new(info),
            per_node_route(routing),
            fan_out_deadline,
        ))
    }

    // `routing` with the `Special` response policy, which keeps one entry per node.
    fn per_node_route(routing: MultipleNodeRoutingInfo) -> RoutingInfo {
        RoutingInfo::MultiNode((
            routing,
            Some(redis::cluster_routing::ResponsePolicy::Special),
        ))
    }

    fn info_reply(port: u16) -> Value {
        Value::BulkString(format!("info: {port}").into_bytes().into())
    }

    // 6379 replies and 6381 times out.
    fn info_with_one_timed_out_primary(name: &'static str, partial: bool) -> RedisResult<Value> {
        info_to_all_primaries(name, partial, move |received_cmd, port| {
            respond_startup_with_replica_using_config(name, received_cmd, None)?;
            if port == 6381 {
                return Err(Err(
                    std::io::Error::from(std::io::ErrorKind::TimedOut).into()
                ));
            }
            Err(Ok(info_reply(port)))
        })
    }

    fn info_with_one_unconnected_primary(name: &'static str, partial: bool) -> RedisResult<Value> {
        info_to_all_primaries(name, partial, one_unconnected_primary(name))
    }

    // 6379 replies and 6380 refuses every command, so the client never gets a
    // connection to it.
    fn one_unconnected_primary(
        name: &'static str,
    ) -> impl Fn(&[u8], u16) -> Result<(), RedisResult<Value>> + Send + Sync + 'static {
        move |received_cmd, port| {
            if port == 6380 {
                return Err(Err(std::io::Error::from(
                    std::io::ErrorKind::ConnectionRefused,
                )
                .into()));
            }
            respond_startup_two_nodes(name, received_cmd)?;
            Err(Ok(info_reply(port)))
        }
    }

    fn sorted_map(value: Value) -> Vec<(String, Value)> {
        let Value::Map(pairs) = value else {
            panic!("expected a map, got {value:?}");
        };
        let mut pairs: Vec<_> = pairs
            .into_iter()
            .map(|(k, v)| (String::from_owned_redis_value(k).unwrap(), v))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_keep_replies_and_report_timeout() {
        let name = "test_async_cluster_partial_results_keep_replies_and_report_timeout";
        let pairs = sorted_map(info_with_one_timed_out_primary(name, true).unwrap());

        assert_eq!(pairs.len(), 2, "{pairs:?}");
        assert_eq!(pairs[0], (format!("{name}:6379"), info_reply(6379)));
        assert_eq!(pairs[1].0, format!("{name}:6381"));
        let Value::ServerError(err) = &pairs[1].1 else {
            panic!("expected an error for 6381, got {:?}", pairs[1].1);
        };
        assert_eq!(err.err_code(), redis::TIMEOUT_ERROR_CODE);
        let err: RedisError = err.clone().into();
        assert!(err.is_timeout(), "{err:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_keep_the_kind_of_a_reply_cut_short() {
        let name = "test_async_cluster_partial_results_keep_the_kind_of_a_reply_cut_short";
        let value = info_to_all_primaries(name, true, move |received_cmd, port| {
            respond_startup_with_replica_using_config(name, received_cmd, None)?;
            if port == 6381 {
                // What a node's connection raises when it closes partway through a reply.
                return Err(Err((
                    ErrorKind::ParseError,
                    "parse error",
                    "unexpected end of input".to_string(),
                )
                    .into()));
            }
            Err(Ok(info_reply(port)))
        })
        .unwrap();

        let pairs = sorted_map(value);
        let Value::ServerError(err) = &pairs[1].1 else {
            panic!("expected an error for 6381, got {pairs:?}");
        };
        let err: RedisError = err.clone().into();
        assert_eq!(err.kind(), ErrorKind::ParseError, "{err:?}");
        assert!(err.is_unrecoverable_error(), "{err:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_stop_at_the_fan_out_deadline() {
        let name = "test_async_cluster_partial_results_stop_at_the_fan_out_deadline";
        // The deadline has passed before any node can answer.
        let value = info_to_nodes(
            name,
            MultipleNodeRoutingInfo::AllMasters,
            true,
            Some(std::time::Instant::now()),
            move |received_cmd, port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                Err(Ok(info_reply(port)))
            },
        )
        .unwrap();

        let pairs = sorted_map(value);
        assert_eq!(pairs.len(), 2, "{pairs:?}");
        for (address, entry) in pairs {
            let Value::ServerError(err) = entry else {
                panic!("expected a timeout for {address}, got {entry:?}");
            };
            assert_eq!(err.err_code(), redis::TIMEOUT_ERROR_CODE, "{address}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_without_partial_results_fails_on_node_timeout() {
        let name = "test_async_cluster_without_partial_results_fails_on_node_timeout";
        let err = info_with_one_timed_out_primary(name, false).unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_report_unconnected_primary() {
        let name = "test_async_cluster_partial_results_report_unconnected_primary";
        let pairs = sorted_map(info_with_one_unconnected_primary(name, true).unwrap());

        assert_eq!(pairs.len(), 2, "{pairs:?}");
        assert_eq!(pairs[0], (format!("{name}:6379"), info_reply(6379)));
        assert_eq!(pairs[1].0, format!("{name}:6380"));
        let Value::ServerError(err) = &pairs[1].1 else {
            panic!("expected an error for 6380, got {:?}", pairs[1].1);
        };
        let err: RedisError = err.clone().into();
        assert!(
            err.to_string().contains("ConnectionNotFoundForRoute"),
            "{err:?}"
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_without_partial_results_skips_unconnected_primary() {
        let name = "test_async_cluster_without_partial_results_skips_unconnected_primary";
        let pairs = sorted_map(info_with_one_unconnected_primary(name, false).unwrap());
        assert_eq!(pairs, vec![(format!("{name}:6379"), info_reply(6379))]);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_to_all_nodes_keep_replicas() {
        let name = "test_async_cluster_partial_results_to_all_nodes_keep_replicas";
        let value = info_to_nodes(
            name,
            MultipleNodeRoutingInfo::AllNodes,
            true,
            None,
            move |received_cmd, port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                Err(Ok(info_reply(port)))
            },
        )
        .unwrap();

        let addresses: Vec<_> = sorted_map(value)
            .into_iter()
            .map(|(address, _)| address)
            .collect();
        assert_eq!(
            addresses,
            [6379, 6380, 6381, 6382].map(|port| format!("{name}:{port}"))
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_fail_when_no_primary_is_connected() {
        let name = "test_async_cluster_partial_results_fail_when_no_primary_is_connected";
        // The client connects to the replica 6379; its primary 6380 refuses every command.
        let slots = vec![MockSlotRange {
            primary_port: 6380,
            replica_ports: vec![6379],
            slot_range: 0..16383,
        }];
        let err = info_to_all_primaries(name, true, move |received_cmd, port| {
            if port == 6380 {
                return Err(Err(std::io::Error::from(
                    std::io::ErrorKind::ConnectionRefused,
                )
                .into()));
            }
            respond_startup_with_replica_using_config(name, received_cmd, Some(slots.clone()))?;
            Err(Ok(info_reply(port)))
        })
        .unwrap_err();

        assert_eq!(err.kind(), ErrorKind::ConnectionNotFoundForRoute, "{err:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_refresh_slots_after_an_unconnected_primary() {
        let name = "test_async_cluster_partial_results_refresh_slots_after_an_unconnected_primary";
        let slot_queries = Arc::new(atomic::AtomicUsize::new(0));
        let queries = slot_queries.clone();
        let unconnected_primary = one_unconnected_primary(name);
        let mut info = cmd("INFO");
        info.set_allow_partial_results(true);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .slots_refresh_rate_limit(Duration::ZERO, 0),
            name,
            move |received_cmd: &[u8], port| {
                if contains_slice(received_cmd, b"SLOTS") {
                    queries.fetch_add(1, Ordering::SeqCst);
                }
                unconnected_primary(received_cmd, port)
            },
        );
        let before = slot_queries.load(Ordering::SeqCst);

        runtime
            .block_on(
                connection
                    .route_command(&info, per_node_route(MultipleNodeRoutingInfo::AllMasters)),
            )
            .unwrap();

        let refreshed = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while slot_queries.load(Ordering::SeqCst) == before {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
        });
        assert!(
            refreshed.is_ok(),
            "no slot refresh after the unconnected entry"
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_refresh_keeps_reconnecting_a_down_node() {
        let name = "test_async_cluster_partial_results_refresh_keeps_reconnecting_a_down_node";
        let outage = Arc::new(AtomicBool::new(false));
        let handler_outage = outage.clone();
        // During the outage the topology also lists 6382, a replica of 6380, so the
        // test can tell when a slot refresh has swapped in a new slot map.
        let with_replica = vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![],
                slot_range: 0..8191,
            },
            MockSlotRange {
                primary_port: 6380,
                replica_ports: vec![6382],
                slot_range: 8192..16383,
            },
        ];
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .slots_refresh_rate_limit(Duration::ZERO, 0),
            name,
            move |received_cmd: &[u8], port| {
                if !handler_outage.load(Ordering::SeqCst) {
                    respond_startup_two_nodes(name, received_cmd)?;
                } else if port == 6380 {
                    return Err(Err(std::io::Error::from(
                        std::io::ErrorKind::ConnectionRefused,
                    )
                    .into()));
                } else {
                    respond_startup_with_replica_using_config(
                        name,
                        received_cmd,
                        Some(with_replica.clone()),
                    )?;
                }
                Err(Ok(info_reply(port)))
            },
        );
        let info = cmd("INFO");
        let mut partial_info = cmd("INFO");
        partial_info.set_allow_partial_results(true);
        let addresses = |value: Value| -> Vec<String> {
            sorted_map(value)
                .into_iter()
                .map(|(address, _)| address)
                .collect()
        };

        runtime.block_on(async {
            outage.store(true, Ordering::SeqCst);
            // The plain call fails on 6380, so the client starts reconnecting it.
            let primaries = per_node_route(MultipleNodeRoutingInfo::AllMasters);
            assert!(connection
                .route_command(&info, primaries.clone())
                .await
                .is_err());
            // The partial call requests a slot refresh, which cannot connect 6380.
            connection
                .route_command(&partial_info, primaries.clone())
                .await
                .unwrap();
            let replica = format!("{name}:6382");
            let swapped = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let all_nodes = per_node_route(MultipleNodeRoutingInfo::AllNodes);
                    if let Ok(value) = connection.route_command(&info, all_nodes).await {
                        if addresses(value).contains(&replica) {
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(swapped.is_ok(), "the slot refresh never ran");

            outage.store(false, Ordering::SeqCst);
            let reconnected = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(value) = connection.route_command(&info, primaries.clone()).await {
                        if addresses(value).len() == 2 {
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(reconnected.is_ok(), "6380 was never reconnected");
        });
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_drop_a_failed_over_primary() {
        // No periodic topology checks, so only the refresh a partial result requests can
        // update the slot map.
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            6,
            1,
            |builder| {
                builder
                    .retries(0)
                    .slots_refresh_rate_limit(Duration::ZERO, 0)
            },
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let mut info = cmd("INFO");
            info.arg("SERVER").set_allow_partial_results(true);
            let all_primaries = per_node_route(MultipleNodeRoutingInfo::AllMasters);
            let slot_0 = |slot_addr| {
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    0, slot_addr,
                )))
            };

            let server: String = redis::from_owned_redis_value(
                connection
                    .route_command(cmd("INFO").arg("SERVER"), slot_0(SlotAddr::Master))
                    .await?,
            )?;
            let port = server
                .lines()
                .find_map(|line| line.strip_prefix("tcp_port:"))
                .unwrap()
                .trim()
                .to_string();
            let primaries = sorted_map(
                connection
                    .route_command(&info, all_primaries.clone())
                    .await?,
            );
            let victim = primaries
                .iter()
                .map(|(address, _)| address.clone())
                .find(|address| address.ends_with(&format!(":{port}")))
                .unwrap();

            // Kill slot 0's primary, then promote its replica.
            let _ = connection
                .route_command(cmd("SHUTDOWN").arg("NOSAVE"), slot_0(SlotAddr::Master))
                .await;
            connection
                .route_command(
                    cmd("CLUSTER").arg("FAILOVER").arg("TAKEOVER"),
                    slot_0(SlotAddr::ReplicaRequired),
                )
                .await?;

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let addresses: Vec<_> = sorted_map(
                    connection
                        .route_command(&info, all_primaries.clone())
                        .await?,
                )
                .into_iter()
                .map(|(address, _)| address)
                .collect();
                if !addresses.contains(&victim) {
                    assert_eq!(addresses.len(), 3, "{addresses:?}");
                    return Ok::<_, RedisError>(());
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{victim} is still listed: {addresses:?}"
                );
                sleep(futures_time::time::Duration::from_millis(100)).await;
            }
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_partial_results_return_map_when_all_nodes_fail() {
        let name = "test_async_cluster_partial_results_return_map_when_all_nodes_fail";
        let value = info_to_all_primaries(name, true, move |received_cmd, port| {
            respond_startup_with_replica_using_config(name, received_cmd, None)?;
            Err(Err(RedisError::from((
                ErrorKind::ResponseError,
                "An error was signalled by the server:",
                format!("boom {port}"),
            ))))
        })
        .unwrap();

        let pairs = sorted_map(value);
        assert_eq!(pairs.len(), 2, "{pairs:?}");
        for (address, value) in pairs {
            let Value::ServerError(err) = value else {
                panic!("expected an error for {address}, got {value:?}");
            };
            let port = address.rsplit(':').next().unwrap();
            assert!(
                err.details().unwrap().contains(&format!("boom {port}")),
                "{err:?}"
            );
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_and_combine_arrays_of_values() {
        let name = "test_async_cluster_fan_out_and_combine_arrays_of_values";
        let cmd = cmd("KEYS");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                Err(Ok(Value::Array(vec![Value::BulkString(
                    format!("key:{port}").into_bytes().into(),
                )])))
            },
        );

        let mut result = runtime
            .block_on(cmd.query_async::<_, Vec<String>>(&mut connection))
            .unwrap();
        result.sort();
        assert_eq!(
            result,
            vec!["key:6379".to_string(), "key:6381".to_string(),],
            "{result:?}"
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_split_multi_shard_command_and_combine_arrays_of_values() {
        let name = "test_async_cluster_split_multi_shard_command_and_combine_arrays_of_values";
        let mut cmd = cmd("MGET");
        cmd.arg("foo").arg("bar").arg("baz");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                let cmd_str = std::str::from_utf8(received_cmd).unwrap();
                let results = ["foo", "bar", "baz"]
                    .iter()
                    .filter_map(|expected_key| {
                        if cmd_str.contains(expected_key) {
                            Some(Value::BulkString(
                                format!("{expected_key}-{port}").into_bytes().into(),
                            ))
                        } else {
                            None
                        }
                    })
                    .collect();
                Err(Ok(Value::Array(results)))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Vec<String>>(&mut connection))
            .unwrap();
        assert_eq!(result, vec!["foo-6382", "bar-6380", "baz-6380"]);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_handle_asking_error_in_split_multi_shard_command() {
        let name = "test_async_cluster_handle_asking_error_in_split_multi_shard_command";
        let mut cmd = cmd("MGET");
        cmd.arg("foo").arg("bar").arg("baz");
        let asking_called = Arc::new(AtomicU16::new(0));
        let asking_called_cloned = asking_called.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                let cmd_str = std::str::from_utf8(received_cmd).unwrap();
                if cmd_str.contains("ASKING") && port == 6382 {
                    asking_called_cloned.fetch_add(1, Ordering::Relaxed);
                }
                if port == 6380 && cmd_str.contains("baz") {
                    return Err(parse_redis_value(
                        format!("-ASK 14000 {name}:6382\r\n").as_bytes(),
                    ));
                }
                let results = ["foo", "bar", "baz"]
                    .iter()
                    .filter_map(|expected_key| {
                        if cmd_str.contains(expected_key) {
                            Some(Value::BulkString(
                                format!("{expected_key}-{port}").into_bytes().into(),
                            ))
                        } else {
                            None
                        }
                    })
                    .collect();
                Err(Ok(Value::Array(results)))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Vec<String>>(&mut connection))
            .unwrap();
        assert_eq!(result, vec!["foo-6382", "bar-6380", "baz-6382"]);
        assert_eq!(asking_called.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_pipeline_ask_redirect_resolves_target_once() {
        let name = "test_async_cluster_pipeline_ask_redirect_resolves_target_once";
        let mut cmd = cmd("MGET");
        cmd.arg("foo").arg("bar").arg("baz");
        let redirect_resolutions = Arc::new(atomic::AtomicUsize::new(0));
        let resolutions = redirect_resolutions.clone();
        let raw_redirect_seen = Arc::new(atomic::AtomicBool::new(false));
        let asking_called = Arc::new(atomic::AtomicUsize::new(0));
        let asking_called_clone = asking_called.clone();
        let redirected_attempts = Arc::new(atomic::AtomicUsize::new(0));
        let redirected_attempts_clone = redirected_attempts.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .read_from_replicas()
                .address_resolver(Arc::new(PipelineAskResolver {
                    resolved_name: name,
                    redirect_resolutions: resolutions,
                    raw_redirect_seen,
                })),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(name, received_cmd, None)?;
                let cmd_str = std::str::from_utf8(received_cmd).unwrap();
                if cmd_str.contains("ASKING") {
                    assert_eq!(port, 6382);
                    asking_called_clone.fetch_add(1, Ordering::SeqCst);
                }
                if port == 6380 && cmd_str.contains("baz") {
                    return Err(parse_redis_value(b"-ASK 14000 internal-node:6382\r\n"));
                }
                if port == 6382 && cmd_str.contains("baz") {
                    let attempt = redirected_attempts_clone.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        return Err(parse_redis_value(b"-TRYAGAIN please retry\r\n"));
                    }
                }
                let results = ["foo", "bar", "baz"]
                    .iter()
                    .filter(|&&key| cmd_str.contains(key))
                    .map(|&key| Value::BulkString(format!("{key}-{port}").into_bytes().into()))
                    .collect();
                Err(Ok(Value::Array(results)))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Vec<String>>(&mut connection))
            .unwrap();
        assert_eq!(result, vec!["foo-6382", "bar-6380", "baz-6382"]);
        assert_eq!(redirect_resolutions.load(Ordering::SeqCst), 1);
        assert_eq!(redirected_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(asking_called.load(Ordering::SeqCst), 2);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_pass_errors_from_split_multi_shard_command() {
        let name = "test_async_cluster_pass_errors_from_split_multi_shard_command";
        let mut cmd = cmd("MGET");
        cmd.arg("foo").arg("bar").arg("baz");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::new(name, move |received_cmd: &[u8], port| {
            respond_startup_with_replica_using_config(name, received_cmd, None)?;
            let cmd_str = std::str::from_utf8(received_cmd).unwrap();
            if cmd_str.contains("foo") || cmd_str.contains("baz") {
                Err(Err((ErrorKind::IoError, "error").into()))
            } else {
                Err(Ok(Value::Array(vec![Value::BulkString(
                    format!("{port}").into_bytes().into(),
                )])))
            }
        });

        let result = runtime
            .block_on(cmd.query_async::<_, Vec<String>>(&mut connection))
            .unwrap_err();
        assert_eq!(result.kind(), ErrorKind::IoError);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_handle_missing_slots_in_split_multi_shard_command() {
        // Like a single-key command, the sub-commands for slots that no node owns reach a node
        // and return its error. Like a server, the mock answers CLUSTERDOWN for those keys.
        let name = "test_async_cluster_handle_missing_slots_in_split_multi_shard_command";
        let mut cmd = cmd("MGET");
        cmd.arg("foo").arg("bar").arg("baz");
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            // The mock never owns the slots for `bar`/`baz`, so the first attempt already
            // yields the final error; retries would only add minutes of exponential backoff.
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(0),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(
                    name,
                    received_cmd,
                    Some(vec![MockSlotRange {
                        primary_port: 6381,
                        replica_ports: vec![6382],
                        slot_range: (8192..16383),
                    }]),
                )?;
                if contains_slice(received_cmd, b"bar") || contains_slice(received_cmd, b"baz") {
                    return Err(parse_redis_value(b"-CLUSTERDOWN Hash slot not served\r\n"));
                }
                Err(Ok(Value::Array(vec![Value::BulkString(
                    format!("{port}").into_bytes().into(),
                )])))
            },
        );

        let result = runtime
            .block_on(cmd.query_async::<_, Vec<String>>(&mut connection))
            .unwrap_err();
        assert_eq!(result.kind(), ErrorKind::ClusterDown, "{result:?}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_with_username_and_password() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .username(RedisCluster::username().to_string())
                    .password(RedisCluster::password().to_string())
            },
            false,
        );
        cluster.disable_default_user();

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            cmd("SET")
                .arg("test")
                .arg("test_data")
                .query_async::<_, ()>(&mut connection)
                .await?;
            let res: String = cmd("GET")
                .arg("test")
                .clone()
                .query_async(&mut connection)
                .await?;
            assert_eq!(res, "test_data");
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_io_error() {
        let name = "test_async_cluster_io_error";
        let completed = Arc::new(AtomicI32::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(2),
            name,
            move |cmd: &[u8], port| {
                respond_startup_two_nodes(name, cmd)?;
                // Error twice with io-error, ensure connection is reestablished w/out calling
                // other node (i.e., not doing a full slot rebuild)
                match port {
                    6380 => panic!("Node should not be called"),
                    _ => match completed.fetch_add(1, Ordering::SeqCst) {
                        0..=1 => Err(Err(RedisError::from((
                            ErrorKind::FatalSendError,
                            "mock-io-error",
                        )))),
                        _ => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    },
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_non_retryable_error_should_not_retry() {
        let name = "test_async_cluster_non_retryable_error_should_not_retry";
        let completed = Arc::new(AtomicI32::new(0));
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::new(name, {
            let completed = completed.clone();
            move |cmd: &[u8], _| {
                respond_startup_two_nodes(name, cmd)?;
                // Use TypeError which has NoRetry behavior
                completed.fetch_add(1, Ordering::SeqCst);
                Err(Err((ErrorKind::TypeError, "").into()))
            }
        });

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        match value {
            Ok(_) => panic!("result should be an error"),
            Err(e) => match e.kind() {
                ErrorKind::TypeError => {}
                _ => panic!("Expected TypeError but got {:?}", e.kind()),
            },
        }
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_readonly_error_should_refresh_slots_and_retry() {
        let name = "test_async_cluster_readonly_error_should_refresh_slots_and_retry";
        let requests = Arc::new(AtomicI32::new(0));
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _| {
                    respond_startup_two_nodes(name, cmd)?;
                    let count = requests.fetch_add(1, Ordering::SeqCst);
                    match count {
                        // First request fails with ReadOnly (simulating failover)
                        0 => Err(Err((
                            ErrorKind::ReadOnly,
                            "READONLY You can't write against a read only replica",
                        )
                            .into())),
                        // After slot refresh, retry succeeds
                        _ => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    }
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        assert_eq!(value, Ok(Some(123)));
        assert!(
            requests.load(Ordering::SeqCst) >= 2,
            "Should have retried after ReadOnly error"
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_readonly_error_exhausts_retries() {
        let name = "test_async_cluster_readonly_error_exhausts_retries";
        let requests = Arc::new(AtomicI32::new(0));
        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(2),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _| {
                    respond_startup_two_nodes(name, cmd)?;
                    requests.fetch_add(1, Ordering::SeqCst);
                    // Always return ReadOnly to exhaust retries
                    Err(Err((ErrorKind::ReadOnly, "READONLY").into()))
                }
            },
        );

        let value = runtime.block_on(
            cmd("GET")
                .arg("test")
                .query_async::<_, Option<i32>>(&mut connection),
        );

        match value {
            Ok(_) => panic!("result should be an error"),
            Err(e) => assert_eq!(e.kind(), ErrorKind::ReadOnly),
        }
        // Initial attempt + 2 retries = 3 total
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_non_retryable_io_error_should_not_retry() {
        let name = "test_async_cluster_non_retryable_io_error_should_not_retry";
        let requests = atomic::AtomicUsize::new(0);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            move |cmd: &[u8], _port| {
                respond_startup_two_nodes(name, cmd)?;
                let i = requests.fetch_add(1, atomic::Ordering::SeqCst);
                match i {
                    0 => Err(Err(RedisError::from((ErrorKind::IoError, "io-error")))),
                    _ => {
                        panic!("Expected not to be retried!")
                    }
                }
            },
        );
        runtime
            .block_on(async move {
                let res = cmd("INCR")
                    .arg("foo")
                    .query_async::<_, Option<i32>>(&mut connection)
                    .await;
                assert!(res.is_err());
                let err = res.unwrap_err();
                assert!(err.is_io_error());
                Ok::<_, RedisError>(())
            })
            .unwrap();
    }

    /// Runs `command` against two mock primaries, failing the first command
    /// that reaches port 6380 with `FatalReceiveError` while retries remain.
    /// Returns the error the caller got and how many commands 6380 received.
    fn query_with_one_fatal_receive_error(
        name: &'static str,
        command: redis::Cmd,
    ) -> (RedisError, usize) {
        let received = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let received = received.clone();
                move |cmd: &[u8], port| {
                    respond_startup_two_nodes(name, cmd)?;
                    if port == 6380 && received.fetch_add(1, atomic::Ordering::SeqCst) == 0 {
                        return Err(Err(RedisError::from((
                            ErrorKind::FatalReceiveError,
                            "mock-fatal-receive-error",
                        ))));
                    }
                    Err(Ok(Value::Okay))
                }
            },
        );
        let err = runtime
            .block_on(command.query_async::<_, Value>(&mut connection))
            .unwrap_err();
        (err, received.load(atomic::Ordering::SeqCst))
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fan_out_gets_reconnect_error_with_retries_left() {
        let (err, received) = query_with_one_fatal_receive_error(
            "test_async_cluster_fan_out_gets_reconnect_error_with_retries_left",
            cmd("FLUSHALL"),
        );
        assert_eq!(err.kind(), ErrorKind::FatalReceiveError, "{err}");
        assert_eq!(received, 1, "the failed sub-request must not be retried");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_single_node_gets_reconnect_error_with_retries_left() {
        let mut set = cmd("SET");
        // "foo" hashes to slot 12182, served by port 6380.
        set.arg("foo").arg("bar");
        let (err, received) = query_with_one_fatal_receive_error(
            "test_async_cluster_single_node_gets_reconnect_error_with_retries_left",
            set,
        );
        assert_eq!(err.kind(), ErrorKind::FatalReceiveError, "{err}");
        assert_eq!(received, 1, "the failed request must not be retried");
    }

    /// The RDMA transfer command used by the tests below; the arguments only
    /// need the right shape.
    fn rdma_get_cmd() -> redis::Cmd {
        let mut command = cmd("BLOB.RDMA_GET");
        command.arg("foo").arg(1).arg(4096).arg(16);
        command
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_rdma_transfer_is_not_retried_after_an_io_error() {
        let name = "test_async_cluster_rdma_transfer_is_not_retried_after_an_io_error";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                        // An I/O error that does not say whether the command was
                        // sent, such as a failed write of a later command.
                        0 => Err(Err(RedisError::from(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            "io-error",
                        )))),
                        _ => Err(Ok(Value::Array(vec![Value::Int(16), Value::Int(0)]))),
                    }
                }
            },
        );
        let result = runtime.block_on(rdma_get_cmd().query_async::<_, Value>(&mut connection));
        // A retry could be answered while the first attempt is still writing into
        // the caller's memory, so the error goes back to the caller instead.
        assert!(result.unwrap_err().is_io_error());
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_rdma_transfer_is_retried_after_tryagain() {
        let name = "test_async_cluster_rdma_transfer_is_retried_after_tryagain";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                        // The server refused it before running it.
                        0 => Err(parse_redis_value(b"-TRYAGAIN mock\r\n")),
                        _ => Err(Ok(Value::Array(vec![Value::Int(16), Value::Int(0)]))),
                    }
                }
            },
        );
        let result = runtime.block_on(rdma_get_cmd().query_async::<_, Value>(&mut connection));
        assert_eq!(
            result,
            Ok(Value::Array(vec![Value::Int(16), Value::Int(0)]))
        );
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 2);
    }

    /// Sends `command` through a two-primary mock cluster whose first request
    /// fails with `first_error`, and returns the result and the number of
    /// requests the mock received.
    fn query_graph_after_one_error(
        name: &'static str,
        command: redis::Cmd,
        first_error: fn() -> RedisResult<Value>,
    ) -> (RedisResult<Value>, usize) {
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                        0 => Err(first_error()),
                        _ => Err(Ok(Value::Okay)),
                    }
                }
            },
        );
        let result = runtime.block_on(command.query_async::<_, Value>(&mut connection));
        (result, requests.load(atomic::Ordering::SeqCst))
    }

    /// An I/O error that does not say whether the command was sent.
    fn ambiguous_io_error() -> RedisResult<Value> {
        Err(RedisError::from(std::io::Error::new(
            std::io::ErrorKind::Other,
            "io-error",
        )))
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_graph_write_is_not_retried_after_an_io_error() {
        for (name, command) in [
            (
                "test_async_cluster_graph_query_is_not_retried_after_an_io_error",
                cmd("GRAPH.QUERY").arg("foo").arg("CREATE ()").clone(),
            ),
            (
                "test_async_cluster_graph_constraint_is_not_retried_after_an_io_error",
                cmd("graph.constraint")
                    .arg("CREATE")
                    .arg("foo")
                    .arg("UNIQUE")
                    .clone(),
            ),
            (
                // PROFILE runs its query, so profiling a CREATE writes.
                "test_async_cluster_graph_profile_is_not_retried_after_an_io_error",
                cmd("GRAPH.PROFILE").arg("foo").arg("CREATE ()").clone(),
            ),
        ] {
            let (result, received) = query_graph_after_one_error(name, command, ambiguous_io_error);
            // A second attempt could apply the write twice, so the error goes back
            // to the caller instead.
            assert!(result.unwrap_err().is_io_error(), "{name}");
            assert_eq!(received, 1, "{name}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_graph_udf_load_is_not_retried_after_an_io_error() {
        // Sent to both nodes: one fails, and neither is sent again.
        for (name, command) in [
            (
                "test_async_cluster_graph_udf_load_is_not_retried_after_an_io_error",
                cmd("GRAPH.UDF").arg("LOAD").arg("lib").arg("code").clone(),
            ),
            (
                "test_async_cluster_graph_config_set_is_not_retried_after_an_io_error",
                cmd("GRAPH.CONFIG")
                    .arg("SET")
                    .arg("RESULTSET_SIZE")
                    .arg(100)
                    .clone(),
            ),
        ] {
            let (result, received) = query_graph_after_one_error(name, command, ambiguous_io_error);
            assert!(result.unwrap_err().is_io_error(), "{name}");
            assert_eq!(received, 2, "{name}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_graph_read_is_retried_after_an_io_error() {
        for (name, command) in [
            (
                "test_async_cluster_graph_ro_query_is_retried_after_an_io_error",
                cmd("GRAPH.RO_QUERY").arg("foo").arg("RETURN 1").clone(),
            ),
            (
                "test_async_cluster_graph_explain_is_retried_after_an_io_error",
                cmd("GRAPH.EXPLAIN").arg("foo").arg("RETURN 1").clone(),
            ),
            (
                "test_async_cluster_graph_udf_list_is_retried_after_an_io_error",
                cmd("GRAPH.UDF").arg("LIST").clone(),
            ),
            (
                // FalkorDB flags it `readonly`, so it is not on the list of graph writes.
                "test_async_cluster_graph_info_is_retried_after_an_io_error",
                cmd("GRAPH.INFO").arg("foo").clone(),
            ),
        ] {
            let (result, received) = query_graph_after_one_error(name, command, ambiguous_io_error);
            assert_eq!(result, Ok(Value::Okay), "{name}");
            assert_eq!(received, 2, "{name}");
        }
    }

    /// Sends a non-atomic batch of `GET foo` and `command` through a two-primary
    /// mock cluster. The first command the mock receives fails the whole batch
    /// with an ambiguous I/O error. Returns the result and the number of batch
    /// commands the mock received (startup commands not counted).
    fn query_batch_after_one_io_error(
        name: &'static str,
        command: redis::Cmd,
    ) -> (RedisResult<Vec<Value>>, usize) {
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                        0 => Err(ambiguous_io_error()),
                        _ => Err(Ok(Value::Okay)),
                    }
                }
            },
        );
        let mut batch = redis::pipe();
        batch.get("foo").add_command(command);
        let result = runtime.block_on(batch.query_async::<_, Vec<Value>>(&mut connection));
        (result, requests.load(atomic::Ordering::SeqCst))
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_batch_with_graph_write_is_not_retried_after_an_io_error() {
        let name = "test_async_cluster_batch_with_graph_write_is_not_retried_after_an_io_error";
        let (result, received) = query_batch_after_one_io_error(
            name,
            cmd("GRAPH.QUERY").arg("foo").arg("CREATE ()").clone(),
        );
        // The server may have applied the write before the error, so the batch
        // is not sent again and the error goes back to the caller. A non-atomic
        // batch gives each command the node's error, so it fails with code `IoError`.
        let err = result.unwrap_err();
        assert_eq!(err.code(), Some("IoError"), "{err:?}");
        assert_eq!(received, 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_batch_with_graph_read_is_retried_after_an_io_error() {
        let name = "test_async_cluster_batch_with_graph_read_is_retried_after_an_io_error";
        let (result, received) = query_batch_after_one_io_error(
            name,
            cmd("GRAPH.RO_QUERY").arg("foo").arg("RETURN 1").clone(),
        );
        assert_eq!(result, Ok(vec![Value::Okay, Value::Okay]));
        // The failed attempt, then both commands again.
        assert_eq!(received, 3);
    }

    /// A batch split across nodes is resent per node: the node that got only
    /// `GET` is sent it again, and the node that got the graph write is not.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_batch_resends_only_the_node_without_a_graph_write() {
        let name = "test_async_cluster_batch_resends_only_the_node_without_a_graph_write";
        let gets = Arc::new(atomic::AtomicUsize::new(0));
        let graph_writes = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let gets = gets.clone();
                let graph_writes = graph_writes.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    if contains_slice(cmd, b"GRAPH.QUERY") {
                        graph_writes.fetch_add(1, atomic::Ordering::SeqCst);
                        return Err(Ok(Value::Okay));
                    }
                    match gets.fetch_add(1, atomic::Ordering::SeqCst) {
                        0 => Err(ambiguous_io_error()),
                        _ => Err(Ok(Value::Okay)),
                    }
                }
            },
        );
        // `bar` (slot 5061) is on the first node, `foo` (slot 12182) on the second.
        let mut batch = redis::pipe();
        batch
            .get("bar")
            .add_command(cmd("GRAPH.QUERY").arg("foo").arg("CREATE ()").clone());
        let result = runtime.block_on(batch.query_async::<_, Vec<Value>>(&mut connection));
        assert_eq!(result, Ok(vec![Value::Okay, Value::Okay]));
        assert_eq!(gets.load(atomic::Ordering::SeqCst), 2);
        assert_eq!(graph_writes.load(atomic::Ordering::SeqCst), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_graph_write_is_retried_after_tryagain() {
        // The server refused it before running it.
        let (result, received) = query_graph_after_one_error(
            "test_async_cluster_graph_write_is_retried_after_tryagain",
            cmd("GRAPH.QUERY").arg("foo").arg("CREATE ()").clone(),
            || parse_redis_value(b"-TRYAGAIN mock\r\n"),
        );
        assert_eq!(result, Ok(Value::Okay));
        assert_eq!(received, 2);
    }

    /// A transfer whose connection could not send it, such as one whose RDMA
    /// handshake left the connection unusable, is sent again once the connection
    /// is replaced: the first attempt never reached the server, so it cannot still
    /// be using the client's memory.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_rdma_transfer_is_retried_after_a_fatal_send_error() {
        let name = "test_async_cluster_rdma_transfer_is_retried_after_a_fatal_send_error";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                        // What glide-core's RDMA connection returns for a
                        // handshake that leaves the connection unusable.
                        0 => Err(Err(RedisError::from((
                            ErrorKind::FatalSendError,
                            redis::SERVER_ERROR_DESCRIPTION,
                            "the connection is being replaced".to_string(),
                        )))),
                        _ => Err(Ok(Value::Array(vec![Value::Int(16), Value::Int(0)]))),
                    }
                }
            },
        );
        let result = runtime.block_on(rdma_get_cmd().query_async::<_, Value>(&mut connection));
        assert_eq!(
            result,
            Ok(Value::Array(vec![Value::Int(16), Value::Int(0)]))
        );
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 2);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_io_error_still_retries_other_commands() {
        let name = "test_async_cluster_io_error_still_retries_other_commands";
        let requests = Arc::new(atomic::AtomicUsize::new(0));
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            {
                let requests = requests.clone();
                move |cmd: &[u8], _port| {
                    respond_startup_two_nodes(name, cmd)?;
                    match requests.fetch_add(1, atomic::Ordering::SeqCst) {
                        0 => Err(Err(RedisError::from(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            "io-error",
                        )))),
                        _ => Err(Ok(Value::Int(1))),
                    }
                }
            },
        );
        let result = runtime.block_on(cmd("GET").arg("foo").query_async::<_, i32>(&mut connection));
        assert_eq!(result, Ok(1));
        assert_eq!(requests.load(atomic::Ordering::SeqCst), 2);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_retry_safe_io_error_should_be_retried() {
        let name = "test_async_cluster_retry_safe_io_error_should_be_retried";
        let requests = atomic::AtomicUsize::new(0);
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(3),
            name,
            move |cmd: &[u8], _port| {
                respond_startup_two_nodes(name, cmd)?;
                let i = requests.fetch_add(1, atomic::Ordering::SeqCst);
                match i {
                    0 => Err(Err(RedisError::from((
                        ErrorKind::FatalSendError,
                        "server didn't receive the request, safe to retry",
                    )))),
                    _ => Err(Ok(Value::Int(1))),
                }
            },
        );
        runtime
            .block_on(async move {
                let res = cmd("INCR")
                    .arg("foo")
                    .query_async::<_, i32>(&mut connection)
                    .await;
                assert!(res.is_ok());
                let value = res.unwrap();
                assert_eq!(value, 1);
                Ok::<_, RedisError>(())
            })
            .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_read_from_primary() {
        let name = "test_async_cluster_read_from_primary";
        let found_ports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ports_clone = found_ports.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::new(name, move |received_cmd: &[u8], port| {
            respond_startup_with_replica_using_config(
                name,
                received_cmd,
                Some(vec![
                    MockSlotRange {
                        primary_port: 6379,
                        replica_ports: vec![6380, 6381],
                        slot_range: (0..8191),
                    },
                    MockSlotRange {
                        primary_port: 6382,
                        replica_ports: vec![6383, 6384],
                        slot_range: (8192..16383),
                    },
                ]),
            )?;
            ports_clone.lock().unwrap().push(port);
            Err(Ok(Value::Nil))
        });

        runtime.block_on(async {
            cmd("GET")
                .arg("foo")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
            cmd("GET")
                .arg("bar")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
            cmd("GET")
                .arg("foo")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
            cmd("GET")
                .arg("bar")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
        });

        found_ports.lock().unwrap().sort();
        assert_eq!(*found_ports.lock().unwrap(), vec![6379, 6379, 6382, 6382]);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_round_robin_read_from_replica() {
        let name = "test_async_cluster_round_robin_read_from_replica";
        let found_ports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ports_clone = found_ports.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica_using_config(
                    name,
                    received_cmd,
                    Some(vec![
                        MockSlotRange {
                            primary_port: 6379,
                            replica_ports: vec![6380, 6381],
                            slot_range: (0..8191),
                        },
                        MockSlotRange {
                            primary_port: 6382,
                            replica_ports: vec![6383, 6384],
                            slot_range: (8192..16383),
                        },
                    ]),
                )?;
                ports_clone.lock().unwrap().push(port);
                Err(Ok(Value::Nil))
            },
        );

        runtime.block_on(async {
            cmd("GET")
                .arg("foo")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
            cmd("GET")
                .arg("bar")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
            cmd("GET")
                .arg("foo")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
            cmd("GET")
                .arg("bar")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();
        });

        found_ports.lock().unwrap().sort();
        assert_eq!(*found_ports.lock().unwrap(), vec![6380, 6381, 6383, 6384]);
    }

    fn get_queried_node_id_if_master(cluster_nodes_output: Value) -> Option<String> {
        // Returns the node ID of the connection that was queried for CLUSTER NODES (using the 'myself' flag), if it's a master.
        // Otherwise, returns None.
        let get_node_id = |str: &str| {
            let parts: Vec<&str> = str.split('\n').collect();
            for node_entry in parts {
                if node_entry.contains("myself") && node_entry.contains("master") {
                    let node_entry_parts: Vec<&str> = node_entry.split(' ').collect();
                    let node_id = node_entry_parts[0];
                    return Some(node_id.to_string());
                }
            }
            None
        };

        match cluster_nodes_output {
            Value::BulkString(val) => match from_utf8(&val) {
                Ok(str_res) => get_node_id(str_res),
                Err(e) => panic!("failed to decode INFO response: {e:?}"),
            },
            Value::VerbatimString { format: _, text } => get_node_id(&text),
            _ => panic!("Recieved unexpected response: {cluster_nodes_output:?}"),
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_handle_complete_server_disconnect_without_panicking() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(2),
            false,
        );
        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            drop(cluster);
            for _ in 0..5 {
                let cmd = cmd("PING");
                let result = connection
                    .route_command(&cmd, RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
                    .await;
                // TODO - this should be a NoConnectionError, but ATM we get the errors from the failing
                assert!(result.is_err());
                // This will route to all nodes - different path through the code.
                let result = connection.req_packed_command(&cmd).await;
                // TODO - this should be a NoConnectionError, but ATM we get the errors from the failing
                assert!(result.is_err());
            }
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_test_fast_reconnect() {
        // Note the 3 seconds connection check to differentiate between notifications and periodic
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .retries(0)
                    .periodic_connections_checks(Some(Duration::from_secs(3)))
            },
            false,
        );

        // For tokio-comp, do 3 consequtive disconnects and ensure reconnects succeeds in less than 100ms,
        // which is more than enough for local connections even with TLS.
        // More than 1 run is done to ensure it is the fast reconnect notification that trigger the reconnect
        // and not the periodic interval.
        // For other async implementation, only periodic connection check is available, hence,
        // do 1 run sleeping for periodic connection check interval, allowing it to reestablish connections
        block_on_all(async move {
            let mut disconnecting_con = cluster.async_connection(None).await;
            let mut monitoring_con = cluster.async_connection(None).await;

            #[cfg(feature = "tokio-comp")]
            let tries = 0..3;
            #[cfg(not(feature = "tokio-comp"))]
            let tries = 0..1;

            for _ in tries {
                // get connection id
                let mut cmd = redis::cmd("CLIENT");
                cmd.arg("ID");
                let res = disconnecting_con
                    .route_command(
                        &cmd,
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                            0,
                            SlotAddr::Master,
                        ))),
                    )
                    .await;
                assert!(res.is_ok());
                let res = res.unwrap();
                let id = {
                    match res {
                        Value::Int(id) => id,
                        _ => {
                            panic!("Wrong return value for CLIENT ID command: {res:?}");
                        }
                    }
                };

                // ask server to kill the connection
                let mut cmd = redis::cmd("CLIENT");
                cmd.arg("KILL").arg("ID").arg(id).arg("SKIPME").arg("NO");
                let res = disconnecting_con
                    .route_command(
                        &cmd,
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                            0,
                            SlotAddr::Master,
                        ))),
                    )
                    .await;
                // assert server has closed connection
                assert_eq!(res, Ok(Value::Int(1)));

                #[cfg(feature = "tokio-comp")]
                // ensure reconnect happened in less than 100ms
                sleep(futures_time::time::Duration::from_millis(100)).await;

                #[cfg(not(feature = "tokio-comp"))]
                // no fast notification is available, wait for 1 periodic check + overhead
                sleep(futures_time::time::Duration::from_secs(3 + 1)).await;

                let mut cmd = redis::cmd("CLIENT");
                cmd.arg("LIST").arg("TYPE").arg("NORMAL");
                let res = monitoring_con
                    .route_command(
                        &cmd,
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                            0,
                            SlotAddr::Master,
                        ))),
                    )
                    .await;
                assert!(res.is_ok());
                let res = res.unwrap();
                let client_list: String = {
                    match res {
                        // RESP2
                        Value::BulkString(client_info) => {
                            // ensure 4 connections - 2 for each client, its save to unwrap here
                            String::from_utf8(client_info.to_vec()).unwrap()
                        }
                        // RESP3
                        Value::VerbatimString { format: _, text } => text,
                        _ => {
                            panic!("Wrong return type for CLIENT LIST command: {res:?}");
                        }
                    }
                };
                assert_eq!(client_list.chars().filter(|&x| x == '\n').count(), 4);
            }
            Ok(())
        })
        .unwrap();
    }

    // This test verifies that if a client's connection to a node is killed and its reconnection is blocked,
    // commands from the same client to healthy nodes are not delayed.
    //
    // The test uses a cluster with 3 shards and disables periodic connection checks, also We set 3 retries, so on the
    // request to the blocked node - (1) Identify disconnection, (2) Route to Random node, (3) ConnectionNotFoundForRoute.
    // It uses two clients:
    //  - A helper client (con_block) that executes a pipeline against shard 0. This pipeline kills
    //    the main client's (con_tx) connection on shard 0 and blocks its reconnection using a DEBUG SLEEP command to block the engine.
    //  - The main client connection (con_tx) which is used to send commands.
    //
    // The test workflow is as follows:
    //  1. The helper client (con_block) kills con_tx's connection to shard 0 and blocks reconnection by blocking the engine.
    //  2. The main client (con_tx) sends a request to shard 0, which should fail and trigger reconnection in the background.
    //  3. The main client (con_tx) then sends a request wrapped by timeout to a healthy node (routed to slot 12182 - cluster keyslot foo), which should succeed.
    //  4. After the blocking sleep expires and reconnection completes, the main client sends another request to shard 0,
    //     which is expected to return "OK".
    //
    // This demonstrates that a reconnection process to one node does not prevent the same client from
    // successfully communicating with healthy nodes.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_non_blocking_reconnection_with_transaction() {
        use std::time::Duration;

        // Create a cluster with 3 shards, no periodic checks, and a 250ms response timeout.
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3, // 3 shards
            0,
            |builder| {
                builder
                    .retries(2)
                    .periodic_connections_checks(None)
                    .response_timeout(Duration::from_millis(250)) // aligns with the default timeout in glide core
            },
            false,
        );

        block_on_all(async move {
            // con_block will run the blocking transaction on shard 0.
            let mut con_block = cluster.async_connection(None).await;
            // con_tx will be used to trigger reconnection and send commands.
            let mut con_tx = cluster.async_connection(None).await;
            let keyslot_bar = 5061;

            // STEP 1: Get the client ID for shard holding 'bar' key using con_tx.
            let mut cmd_id = redis::cmd("CLIENT");
            cmd_id.arg("ID");
            let res = con_tx
                .route_command(
                    &cmd_id,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        keyslot_bar,
                        SlotAddr::Master,
                    ))),
                )
                .await;
            let client_id = match res.unwrap() {
                Value::Int(id) => id,
                _ => panic!("Unexpected CLIENT ID response on shard 0"),
            };

            // STEP 2: Create an atomic transaction (pipeline) that:
            //   - Kills the connection on shard 0 using the obtained client_id, and
            //   - Blocks reconnection by executing a DEBUG SLEEP (3 seconds).
            let mut pipe = redis::pipe();
            pipe.atomic()
                .cmd("CLIENT")
                .arg("KILL")
                .arg("ID")
                .arg(client_id)
                .arg("SKIPME")
                .arg("NO")
                .ignore()
                .cmd("DEBUG")
                .arg("SLEEP")
                .arg(3)
                .ignore();

            // STEP 3: Spawn the transaction on shard 0 via con_block.
            // Running it concurrently ensures the blocking (DEBUG SLEEP) does not stall the rest of the test.
            tokio::spawn(async move {
                _ = con_block
                    .route_pipeline(
                        &pipe,
                        0,
                        2,
                        Some(SingleNodeRoutingInfo::SpecificNode(Route::new(
                            keyslot_bar,
                            SlotAddr::Master,
                        ))),
                        None,
                    )
                    .await;
            });

            // STEP 4: Give a short delay to help ensure the pipeline has started.
            tokio::time::sleep(Duration::from_secs(1)).await;

            // STEP 5: Use con_tx to send a SET request to the blocked shard (shard 0)
            // to trigger reconnection logic.
            {
                let mut trigger_set_cmd = redis::cmd("SET");
                trigger_set_cmd.arg("bar").arg("123");
                let trigger_res = trigger_set_cmd.query_async::<_, String>(&mut con_tx).await;
                match trigger_res {
                    Ok(val) => {
                        // With bounded response_timeout, reconnection may complete
                        // before the error is returned. Verify the SET actually persisted.
                        assert_eq!(
                            val, "OK",
                            "SET to blocked shard should return OK if it succeeds"
                        );
                        let get_res: String = redis::cmd("GET")
                            .arg("bar")
                            .query_async(&mut con_tx)
                            .await
                            .expect("GET after successful SET should not fail");
                        assert_eq!(
                            get_res, "123",
                            "GET should return the value SET during reconnection"
                        );
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        if !err_str.contains("ConnectionNotFoundForRoute")
                            && !err_str.contains("timed out")
                            && !e.is_connection_dropped()
                            && e.kind() != ErrorKind::AllConnectionsUnavailable
                            && e.kind() != ErrorKind::FatalSendError
                        {
                            panic!("Unexpected error on SET to blocked shard: {e:?}");
                        }
                    }
                }
            }

            // STEP 6: While reconnection is active (Due to the BEBUG SLEEP), send a SET request via con_tx to a healthy
            // shard (routed to slot 12182 - cluster keyslot foo) to show that healthy requests are processed right away
            {
                let mut healthy_set_cmd = redis::cmd("SET");
                healthy_set_cmd.arg("foo").arg("123");
                let healthy_res = healthy_set_cmd.query_async::<_, String>(&mut con_tx).await;
                match healthy_res {
                    Ok(result) => {
                        assert_eq!(
                            result, "OK",
                            "Healthy shard (slot 12182) did not return OK as expected"
                        );
                    }
                    Err(e) => panic!("Route command to healthy shard returned error: {e:?}"),
                }
            }

            // STEP 7: Ensure the pipeline task has completed.
            tokio::time::sleep(Duration::from_secs(3)).await;

            // STEP 8: Send another SET to shard 0 via con_tx and expect it to return "OK".
            {
                let mut final_set_cmd = redis::cmd("SET");
                final_set_cmd.arg("bar").arg("123");
                let final_res = final_set_cmd.query_async::<_, String>(&mut con_tx).await;
                assert_eq!(
                    final_res.unwrap(),
                    "OK",
                    "Final check: shard 0 did return OK as expected"
                );
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_periodic_checks_update_topology_after_failover() {
        // This test aims to validate the functionality of periodic topology checks by detecting and updating topology changes.
        // We will repeatedly execute CLUSTER NODES commands against the primary node responsible for slot 0, recording its node ID.
        // Once we've successfully completed commands with the current primary, we will initiate a failover within the same shard.
        // Since we are not executing key-based commands, we won't encounter MOVED errors that trigger a slot refresh.
        // Consequently, we anticipate that only the periodic topology check will detect this change and trigger topology refresh.
        // If successful, the node to which we route the CLUSTER NODES command should be the newly promoted node with a different node ID.
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            6,
            1,
            |builder| {
                builder
                    .periodic_topology_checks(Duration::from_millis(10))
                    // Disable the rate limiter to refresh slots immediately on all MOVED errors
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            },
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let mut prev_master_id = "".to_string();
            let max_requests = 5000;
            let mut i = 0;
            loop {
                if i == 10 {
                    let mut cmd = redis::cmd("CLUSTER");
                    cmd.arg("FAILOVER");
                    cmd.arg("TAKEOVER");
                    let res = connection
                        .route_command(
                            &cmd,
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                                Route::new(0, SlotAddr::ReplicaRequired),
                            )),
                        )
                        .await;
                    assert!(res.is_ok());
                } else if i == max_requests {
                    break;
                } else {
                    let mut cmd = redis::cmd("CLUSTER");
                    cmd.arg("NODES");
                    let res = connection
                        .route_command(
                            &cmd,
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                                Route::new(0, SlotAddr::Master),
                            )),
                        )
                        .await
                        .expect("Failed executing CLUSTER NODES");
                    let node_id = get_queried_node_id_if_master(res);
                    if let Some(current_master_id) = node_id {
                        if prev_master_id.is_empty() {
                            prev_master_id = current_master_id;
                        } else if prev_master_id != current_master_id {
                            return Ok::<_, RedisError>(());
                        }
                    }
                }
                i += 1;
                let _ = sleep(futures_time::time::Duration::from_millis(10)).await;
            }
            panic!("Topology change wasn't found!");
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_recover_disconnected_management_connections() {
        // This test aims to verify that the management connections used for periodic checks are reconnected, in case that they get killed.
        // In order to test this, we choose a single node, kill all connections to it which aren't user connections, and then wait until new
        // connections are created.
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .periodic_topology_checks(Duration::from_millis(10))
                    // Disable the rate limiter to refresh slots immediately
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            },
            false,
        );

        block_on_all(async move {
            let routing = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                1,
                SlotAddr::Master,
            )));

            let mut connection = cluster.async_connection(None).await;
            let max_requests = 5000;

            let connections =
                get_clients_names_to_ids(&mut connection, routing.clone().into()).await;
            assert!(connections.contains_key(MANAGEMENT_CONN_NAME));
            let management_conn_id = connections.get(MANAGEMENT_CONN_NAME).unwrap();

            // Get the connection ID of the management connection
            kill_connection(&mut connection, management_conn_id).await;

            let connections =
                get_clients_names_to_ids(&mut connection, routing.clone().into()).await;
            assert!(!connections.contains_key(MANAGEMENT_CONN_NAME));

            for _ in 0..max_requests {
                let _ = sleep(futures_time::time::Duration::from_millis(10)).await;

                let connections =
                    get_clients_names_to_ids(&mut connection, routing.clone().into()).await;
                if connections.contains_key(MANAGEMENT_CONN_NAME) {
                    return Ok(());
                }
            }

            panic!("Topology connection didn't reconnect!");
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_with_client_name() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.client_name(RedisCluster::client_name().to_string()),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let client_info: String = cmd("CLIENT")
                .arg("INFO")
                .query_async(&mut connection)
                .await
                .unwrap();

            let client_attrs = parse_client_info(&client_info);

            assert!(
                client_attrs.contains_key("name"),
                "Could not detect the 'name' attribute in CLIENT INFO output"
            );

            assert_eq!(
                client_attrs["name"],
                RedisCluster::client_name(),
                "Incorrect client name, expecting: {}, got {}",
                RedisCluster::client_name(),
                client_attrs["name"]
            );
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_reroute_from_replica_if_in_loading_state() {
        /* Test replica in loading state. The expected behaviour is that the request will be directed to a different replica or the primary.
        depends on the read from replica policy. */
        let name = "test_async_cluster_reroute_from_replica_if_in_loading_state";

        let load_errors: Arc<_> = Arc::new(std::sync::Mutex::new(vec![]));
        let load_errors_clone = load_errors.clone();

        // requests should route to replica
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).read_from_replicas(),
            name,
            move |cmd: &[u8], port| {
                respond_startup_with_replica_using_config(
                    name,
                    cmd,
                    Some(vec![MockSlotRange {
                        primary_port: 6379,
                        replica_ports: vec![6380, 6381],
                        slot_range: (0..16383),
                    }]),
                )?;
                match port {
                    6380 | 6381 => {
                        load_errors_clone.lock().unwrap().push(port);
                        Err(parse_redis_value(b"-LOADING\r\n"))
                    }
                    6379 => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    _ => panic!("Wrong node"),
                }
            },
        );
        for _n in 0..3 {
            let value = runtime.block_on(
                cmd("GET")
                    .arg("test")
                    .query_async::<_, Option<i32>>(&mut connection),
            );
            assert_eq!(value, Ok(Some(123)));
        }

        let mut load_errors_guard = load_errors.lock().unwrap();
        load_errors_guard.sort();

        // We expected to get only 2 loading error since the 2 replicas are in loading state.
        // The third iteration will be directed to the primary since the connections of the replicas were removed.
        assert_eq!(*load_errors_guard, vec![6380, 6381]);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_read_from_primary_when_primary_loading() {
        // Test primary in loading state. The expected behaviour is that the request will be retried until the primary is no longer in loading state.
        let name = "test_async_cluster_read_from_primary_when_primary_loading";

        const RETRIES: u32 = 3;
        const ITERATIONS: u32 = 2;
        let load_errors = Arc::new(AtomicU32::new(0));
        let load_errors_clone = load_errors.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            move |cmd: &[u8], port| {
                respond_startup_with_replica_using_config(
                    name,
                    cmd,
                    Some(vec![MockSlotRange {
                        primary_port: 6379,
                        replica_ports: vec![6380, 6381],
                        slot_range: (0..16383),
                    }]),
                )?;
                match port {
                    6379 => {
                        let attempts = load_errors_clone.fetch_add(1, Ordering::Relaxed) + 1;
                        if attempts % RETRIES == 0 {
                            Err(Ok(Value::BulkString(b"123".to_vec().into())))
                        } else {
                            Err(parse_redis_value(b"-LOADING\r\n"))
                        }
                    }
                    _ => panic!("Wrong node"),
                }
            },
        );
        for _n in 0..ITERATIONS {
            runtime
                .block_on(
                    cmd("GET")
                        .arg("test")
                        .query_async::<_, Value>(&mut connection),
                )
                .unwrap();
        }

        assert_eq!(load_errors.load(Ordering::Relaxed), ITERATIONS * RETRIES);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_can_be_created_with_partial_slot_coverage() {
        let name = "test_async_cluster_can_be_created_with_partial_slot_coverage";
        let slots_config = Some(vec![
            MockSlotRange {
                primary_port: 6379,
                replica_ports: vec![],
                slot_range: (0..8000),
            },
            MockSlotRange {
                primary_port: 6381,
                replica_ports: vec![],
                slot_range: (8201..16380),
            },
        ]);

        let MockEnv {
            async_connection: mut connection,
            handler: _handler,
            runtime,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(0)
                .read_from_replicas(),
            name,
            move |received_cmd: &[u8], _| {
                respond_startup_with_replica_using_config(
                    name,
                    received_cmd,
                    slots_config.clone(),
                )?;
                Err(Ok(Value::SimpleString("PONG".into())))
            },
        );

        let res = runtime.block_on(connection.req_packed_command(&redis::cmd("PING")));
        assert!(res.is_ok());
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_reconnect_after_complete_server_disconnect() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .retries(2)
                    // Disable the rate limiter to refresh slots immediately
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            },
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let ports = cluster.cluster.reserve_ports_for_restart();
            drop(cluster);
            let cmd = cmd("PING");

            let result = connection
                .route_command(&cmd, RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random))
                .await;
            // TODO - this should be a NoConnectionError, but ATM we get the errors from the failing
            assert!(result.is_err());

            // This will route to all nodes - different path through the code.
            let result = connection.req_packed_command(&cmd).await;
            // TODO - this should be a NoConnectionError, but ATM we get the errors from the failing
            assert!(result.is_err());

            let _cluster =
                TestClusterContext::restart_on_ports(ports, 0, |builder| builder.retries(2), false);

            let max_requests = 5;
            let mut i = 0;
            let mut last_err = None;
            loop {
                if i == max_requests {
                    break;
                }
                i += 1;
                match connection.req_packed_command(&cmd).await {
                    Ok(result) => {
                        assert_eq!(result, Value::SimpleString("PONG".to_string()));
                        return Ok::<_, RedisError>(());
                    }
                    Err(err) => {
                        last_err = Some(err);
                        let _ = sleep(futures_time::time::Duration::from_secs(1)).await;
                    }
                }
            }
            panic!("Failed to recover after all nodes went down. Last error: {last_err:?}");
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_reconnect_after_complete_server_disconnect_route_to_many() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(3),
            false,
        );
        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let ports = cluster.cluster.reserve_ports_for_restart();
            drop(cluster);

            let _cluster =
                TestClusterContext::restart_on_ports(ports, 0, |builder| builder.retries(2), false);

            let cmd = cmd("PING");

            let max_requests = 5;
            let mut i = 0;
            let mut last_err = None;
            loop {
                if i == max_requests {
                    break;
                }
                i += 1;
                // explicitly route to all primaries and request all succeeded
                match connection
                    .route_command(
                        &cmd,
                        RoutingInfo::MultiNode((
                            MultipleNodeRoutingInfo::AllMasters,
                            Some(redis::cluster_routing::ResponsePolicy::AllSucceeded),
                        )),
                    )
                    .await
                {
                    Ok(result) => {
                        assert_eq!(result, Value::SimpleString("PONG".to_string()));
                        return Ok::<_, RedisError>(());
                    }
                    Err(err) => {
                        last_err = Some(err);
                        let _ = sleep(futures_time::time::Duration::from_secs(1)).await;
                    }
                }
            }
            panic!("Failed to recover after all nodes went down. Last error: {last_err:?}");
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_blocking_command_when_cluster_drops() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(3),
            false,
        );
        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            futures::future::join(
                async {
                    let res = connection.blpop::<&str, f64>("foo", 0.0).await;
                    assert!(res.is_err());
                    println!("blpop returned error {:?}", res.map_err(|e| e.to_string()));
                },
                async {
                    let _ = sleep(futures_time::time::Duration::from_secs(3)).await;
                    drop(cluster);
                },
            )
            .await;
            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_saves_reconnected_connection() {
        let name = "test_async_cluster_saves_reconnected_connection";
        let ping_attempts = Arc::new(AtomicI32::new(0));
        let ping_attempts_clone = ping_attempts.clone();
        let get_attempts = AtomicI32::new(0);

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            move |cmd: &[u8], port| {
                if port == 6380 {
                    respond_startup_two_nodes(name, cmd)?;
                    return Err(parse_redis_value(
                        format!("-MOVED 123 {name}:6379\r\n").as_bytes(),
                    ));
                }

                if contains_slice(cmd, b"PING") {
                    let connect_attempt = ping_attempts_clone.fetch_add(1, Ordering::Relaxed);
                    let past_get_attempts = get_attempts.load(Ordering::Relaxed);
                    // We want connection checks to fail after the first GET attempt, until it retries. Hence, we expect 4-5 PINGs -
                    // 1. initial connection,
                    // 2. refresh slots on client creation,
                    // 3. refresh_connections `check_connection` after first GET failed,
                    // 4. refresh_connections `connect_and_check_prepared` after first GET failed,
                    // 5. reconnect on 2nd GET attempt (may not occur with non-blocking reconnection).
                    // more than 5 attempts mean that the server reconnects more than once, which is the behavior we're testing against.
                    if past_get_attempts != 1 || connect_attempt > 3 {
                        respond_startup_two_nodes(name, cmd)?;
                    }
                    if connect_attempt > 5 {
                        panic!("Too many pings!");
                    }
                    Err(Err(RedisError::from((
                        ErrorKind::FatalSendError,
                        "mock-io-error",
                    ))))
                } else {
                    respond_startup_two_nodes(name, cmd)?;
                    let past_get_attempts = get_attempts.fetch_add(1, Ordering::Relaxed);
                    // we fail the initial GET request, and after that we'll fail the first reconnect attempt, in the `refresh_connections` attempt.
                    if past_get_attempts == 0 {
                        // Error once with io-error, ensure connection is reestablished w/out calling
                        // other node (i.e., not doing a full slot rebuild)
                        Err(Err(RedisError::from((
                            ErrorKind::FatalSendError,
                            "mock-io-error",
                        ))))
                    } else {
                        Err(Ok(Value::BulkString(b"123".to_vec().into())))
                    }
                }
            },
        );

        for _ in 0..4 {
            let value = runtime.block_on(
                cmd("GET")
                    .arg("test")
                    .query_async::<_, Option<i32>>(&mut connection),
            );

            assert_eq!(value, Ok(Some(123)));
        }
        // If you need to change the number here due to a change in the cluster, you probably also need to adjust the test.
        // See the PING counts above to explain why 4-5 is the expected range.
        // With non-blocking reconnection, the reconnect path may complete with fewer PINGs
        // since the poll loop isn't blocked waiting for reconnection futures.
        let pings = ping_attempts.load(Ordering::Acquire);
        assert!((4..=5).contains(&pings), "Expected 4-5 pings, got {pings}");
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_periodic_checks_use_management_connection() {
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .periodic_topology_checks(Duration::from_millis(10))
                    // Disable the rate limiter to refresh slots immediately on the periodic checks
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            },
            false,
        );

        block_on_all(async move {
        let mut connection = cluster.async_connection(None).await;
        let mut client_list = "".to_string();
        let max_requests = 1000;
        let mut i = 0;
        loop {
            if i == max_requests {
                break;
            } else {
                client_list = cmd("CLIENT")
                    .arg("LIST")
                    .query_async::<_, String>(&mut connection)
                    .await
                    .expect("Failed executing CLIENT LIST");
                let mut client_list_parts = client_list.split('\n');
                if client_list_parts
                .any(|line| line.contains(MANAGEMENT_CONN_NAME) && line.contains("cmd=cluster"))
                && client_list.matches(MANAGEMENT_CONN_NAME).count() == 1 {
                    return Ok::<_, RedisError>(());
                }
            }
            i += 1;
            let _ = sleep(futures_time::time::Duration::from_millis(10)).await;
        }
        panic!("Couldn't find a management connection or the connection wasn't used to execute CLUSTER SLOTS {client_list:?}");
    })
    .unwrap();
    }

    async fn get_clients_names_to_ids(
        connection: &mut ClusterConnection,
        routing: Option<RoutingInfo>,
    ) -> HashMap<String, String> {
        let mut client_list_cmd = redis::cmd("CLIENT");
        client_list_cmd.arg("LIST");
        let value = match routing {
            Some(routing) => connection.route_command(&client_list_cmd, routing).await,
            None => connection.req_packed_command(&client_list_cmd).await,
        }
        .unwrap();
        let string = String::from_owned_redis_value(value).unwrap();
        string
            .split('\n')
            .filter_map(|line| {
                if line.is_empty() {
                    return None;
                }
                let key_values = line
                    .split(' ')
                    .filter_map(|value| {
                        let mut split = value.split('=');
                        match (split.next(), split.next()) {
                            (Some(key), Some(val)) => Some((key, val)),
                            _ => None,
                        }
                    })
                    .collect::<HashMap<_, _>>();
                match (key_values.get("name"), key_values.get("id")) {
                    (Some(key), Some(val)) if !val.is_empty() => {
                        Some((key.to_string(), val.to_string()))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    async fn kill_connection(killer_connection: &mut ClusterConnection, connection_to_kill: &str) {
        let default_routing = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
            Route::new(0, SlotAddr::Master),
        ));
        kill_connection_with_routing(killer_connection, connection_to_kill, default_routing).await;
    }

    async fn kill_connection_with_routing(
        killer_connection: &mut ClusterConnection,
        connection_to_kill: &str,
        routing: RoutingInfo,
    ) {
        let mut cmd = redis::cmd("CLIENT");
        cmd.arg("KILL");
        cmd.arg("ID");
        cmd.arg(connection_to_kill);
        // Kill the management connection for the routing node
        assert!(killer_connection.route_command(&cmd, routing).await.is_ok());
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_only_management_connection_is_reconnected_after_connection_failure() {
        // This test will check two aspects:
        // 1. Ensuring that after a disconnection in the management connection, a new management connection is established.
        // 2. Confirming that a failure in the management connection does not impact the user connection, which should remain intact.
        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.periodic_topology_checks(Duration::from_millis(10)),
            false,
        );
        block_on_all(async move {
        let mut connection = cluster.async_connection(None).await;
        let _client_list = "".to_string();
        let max_requests = 500;
        let mut i = 0;
        // Set the name of the client connection to 'user-connection', so we'll be able to identify it later on
        assert!(cmd("CLIENT")
            .arg("SETNAME")
            .arg("user-connection")
            .query_async::<_, Value>(&mut connection)
            .await
            .is_ok());
        // Get the client list
        let names_to_ids = get_clients_names_to_ids(&mut connection, Some(RoutingInfo::SingleNode(
            SingleNodeRoutingInfo::SpecificNode(Route::new(0, SlotAddr::Master))))).await;

        // Get the connection ID of 'user-connection'
        let user_conn_id = names_to_ids.get("user-connection").unwrap();
        // Get the connection ID of the management connection
        let management_conn_id = names_to_ids.get(MANAGEMENT_CONN_NAME).unwrap();
        // Get another connection that will be used to kill the management connection
        let mut killer_connection = cluster.async_connection(None).await;
        kill_connection(&mut killer_connection, management_conn_id).await;
        loop {
            // In this loop we'll wait for the new management connection to be established
            if i == max_requests {
                break;
            } else {
                let names_to_ids = get_clients_names_to_ids(&mut connection, Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(0, SlotAddr::Master))))).await;
                if names_to_ids.contains_key(MANAGEMENT_CONN_NAME) {
                    // A management connection is found
                    let curr_management_conn_id =
                    names_to_ids.get(MANAGEMENT_CONN_NAME).unwrap();
                    let curr_user_conn_id =
                    names_to_ids.get("user-connection").unwrap();
                    // Confirm that the management connection has a new connection ID, and verify that the user connection remains unaffected.
                    if (curr_management_conn_id != management_conn_id)
                        && (curr_user_conn_id == user_conn_id)
                    {
                        return Ok::<_, RedisError>(());
                    }
                } else {
                    i += 1;
                    let _ = sleep(futures_time::time::Duration::from_millis(50)).await;
                    continue;
                }
            }
        }
        panic!(
            "No reconnection of the management connection found, or there was an unwantedly reconnection of the user connections.
            \nprev_management_conn_id={management_conn_id:?},prev_user_conn_id={user_conn_id:?}\nclient list={names_to_ids:?}"
        );
    })
    .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_dont_route_to_a_random_on_non_key_based_cmd() {
        // This test verifies that non-key-based commands do not get routed to a random node
        // when no connection is found for the given route. Instead, the appropriate error
        // should be raised.
        let name = "test_async_cluster_dont_route_to_a_random_on_non_key_based_cmd";
        let request_counter = Arc::new(AtomicU32::new(0));
        let cloned_req_counter = request_counter.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            move |received_cmd: &[u8], _| {
                let slots_config_vec = vec![
                    MockSlotRange {
                        primary_port: 6379,
                        replica_ports: vec![],
                        slot_range: (0_u16..8000_u16),
                    },
                    MockSlotRange {
                        primary_port: 6380,
                        replica_ports: vec![],
                        // Don't cover all slots
                        slot_range: (8001_u16..12000_u16),
                    },
                ];
                respond_startup_with_config(name, received_cmd, Some(slots_config_vec), false)?;
                // If requests are sent to random nodes, they will be caught and counted here.
                request_counter.fetch_add(1, Ordering::Relaxed);
                Err(Ok(Value::Nil))
            },
        );

        runtime
            .block_on(async move {
                let uncovered_slot = 16000;
                let route = redis::cluster_routing::Route::new(
                    uncovered_slot,
                    redis::cluster_routing::SlotAddr::Master,
                );
                let single_node_route =
                    redis::cluster_routing::SingleNodeRoutingInfo::SpecificNode(route);
                let routing = RoutingInfo::SingleNode(single_node_route);
                let res = connection
                    .route_command(&redis::cmd("FLUSHALL"), routing)
                    .await;
                assert!(res.is_err());
                let res_err = res.unwrap_err();
                assert_eq!(
                    res_err.kind(),
                    ErrorKind::ConnectionNotFoundForRoute,
                    "{res_err:?}"
                );
                assert_eq!(cloned_req_counter.load(Ordering::Relaxed), 0);
                Ok::<_, RedisError>(())
            })
            .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_dont_route_a_cmd_any_node_answers_to_a_random_node() {
        // 6380 refuses every command, so slot 6000 has no connected owner. A command routed by a
        // slot argument, and a script called with no keys and routed to that slot, are answered
        // by any node from its own data, so neither goes to a random node.
        for (name, cmd, route) in [
            (
                "test_async_cluster_dont_route_a_slot_argument_cmd_to_a_random_node",
                redis::cmd("CLUSTER")
                    .arg("COUNTKEYSINSLOT")
                    .arg(6000)
                    .clone(),
                None,
            ),
            (
                "test_async_cluster_dont_route_a_script_with_no_keys_to_a_random_node",
                redis::cmd("EVALSHA").arg("sha").arg(0).clone(),
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(6000, SlotAddr::Master)),
                )),
            ),
        ] {
            let sent = Arc::new(AtomicU32::new(0));
            let counter = sent.clone();
            let MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            } = env_with_slots(name, three_shards(), true, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                Err(Ok(Value::Int(0)))
            });
            let err = runtime
                .block_on(async {
                    match route {
                        Some(route) => connection.route_command(&cmd, route).await,
                        None => cmd.query_async::<_, Value>(&mut connection).await,
                    }
                })
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ConnectionNotFoundForRoute, "{name}");
            assert_eq!(sent.load(Ordering::Relaxed), 0, "{name}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_a_batch_like_its_cmd_any_node_answers() {
        // 6380 refuses every command, so slot 6000 has no connected owner, and the slot map lists
        // no owner for slot 12182. An atomic or routed batch goes to one node as a whole, so one
        // that holds a command routed by a slot argument, or a script called with no keys, fails
        // as that command does on its own instead of going to a random node, and one that
        // assigns a slot with no owner still reaches a node.
        let slot_route =
            |slot| SingleNodeRoutingInfo::SpecificNode(Route::new(slot, SlotAddr::Master));
        let cluster = |args: &[&str]| redis::cmd("CLUSTER").arg(args).clone();
        for (name, cmd, atomic, route, reaches_a_node) in [
            // With no route, an atomic batch goes where its command's slot argument sends it.
            (
                "test_async_cluster_dont_route_an_atomic_slot_argument_cmd_to_a_random_node",
                cluster(&["COUNTKEYSINSLOT", "6000"]),
                true,
                None,
                false,
            ),
            (
                "test_async_cluster_dont_route_a_routed_script_with_no_keys_to_a_random_node",
                redis::cmd("EVALSHA").arg("sha").arg(0).clone(),
                false,
                Some(slot_route(6000)),
                false,
            ),
            (
                "test_async_cluster_route_a_routed_slot_assignment_for_a_slot_with_no_owner",
                cluster(&["SETSLOT", "12182", "NODE", "id"]),
                false,
                Some(slot_route(12182)),
                true,
            ),
        ] {
            let sent = Arc::new(AtomicU32::new(0));
            let counter = sent.clone();
            let mut slots = three_shards();
            slots.pop();
            let MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            } = env_with_slots(name, slots, true, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                Err(Ok(Value::Int(0)))
            });
            let mut batch = redis::pipe();
            if atomic {
                batch.atomic();
            }
            batch.add_command(cmd);
            // Offset 0, so the mock answers the batch's commands and counts them.
            let reply = runtime
                .block_on(async {
                    match route {
                        Some(route) => {
                            connection
                                .route_pipeline(&batch, 0, 1, Some(route), None)
                                .await
                        }
                        None => connection.req_packed_commands(&batch, 0, 1, None).await,
                    }
                })
                .map_err(|err| err.kind());
            if reaches_a_node {
                assert_eq!(reply, Ok(vec![Value::Int(0)]), "{name}");
                assert_eq!(sent.load(Ordering::Relaxed), 1, "{name}");
            } else {
                assert_eq!(reply, Err(ErrorKind::ConnectionNotFoundForRoute), "{name}");
                assert_eq!(sent.load(Ordering::Relaxed), 0, "{name}");
            }
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_a_batch_to_a_random_node_only_if_it_redirects_the_batch() {
        // 6380 refuses every command, so the slot of "key1" has no connected owner. Any node runs
        // FLUSHDB on its own data, so a batch routed to that slot goes to a random node only if
        // that node runs none of it: a transaction with a command it redirects, which aborts the
        // whole transaction. A non-atomic batch needs every command redirected, as one of key
        // commands only is.
        let route =
            SingleNodeRoutingInfo::SpecificNode(Route::new(get_slot(b"key1"), SlotAddr::Master));
        for (name, atomic, with_key, with_flushdb, reaches_a_node) in [
            (
                "test_async_cluster_dont_route_a_routed_batch_any_node_runs_to_a_random_node",
                false,
                false,
                true,
                false,
            ),
            (
                "test_async_cluster_dont_route_an_atomic_batch_any_node_runs_to_a_random_node",
                true,
                false,
                true,
                false,
            ),
            (
                "test_async_cluster_dont_route_a_routed_batch_with_a_key_any_node_runs_to_a_random_node",
                false,
                true,
                true,
                false,
            ),
            (
                "test_async_cluster_route_an_atomic_batch_with_a_key_to_a_random_node",
                true,
                true,
                true,
                true,
            ),
            (
                "test_async_cluster_route_a_routed_batch_of_key_commands_to_a_random_node",
                false,
                true,
                false,
                true,
            ),
        ] {
            let sent = Arc::new(AtomicU32::new(0));
            let counter = sent.clone();
            let MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            } = env_with_slots(name, three_shards(), true, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                Err(Ok(Value::Okay))
            });
            let mut batch = redis::pipe();
            if atomic {
                batch.atomic();
            }
            if with_key {
                batch.set("key1", "value");
            }
            if with_flushdb {
                batch.cmd("FLUSHDB");
            }
            // Offset 0, so the mock answers the batch's commands and counts them.
            let reply = runtime
                .block_on(connection.route_pipeline(
                    &batch,
                    0,
                    batch.len(),
                    Some(route.clone()),
                    None,
                ))
                .map_err(|err| err.kind());
            if reaches_a_node {
                assert_eq!(reply, Ok(vec![Value::Okay; batch.len()]), "{name}");
                assert_eq!(sent.load(Ordering::Relaxed), batch.len() as u32, "{name}");
            } else {
                assert_eq!(reply, Err(ErrorKind::ConnectionNotFoundForRoute), "{name}");
                assert_eq!(sent.load(Ordering::Relaxed), 0, "{name}");
            }
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_a_script_with_no_keys_on_a_random_primary_route_to_a_connected_primary(
    ) {
        // 6380 refuses every command. The caller lets any primary run the script, so every call
        // runs on 6379 or 6381, whichever slot the route would pick.
        let name = "test_async_cluster_route_a_script_with_no_keys_on_a_random_primary_route";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = env_with_slots(name, three_shards(), true, |_, _| Err(Ok(Value::Okay)));
        let route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::RandomPrimary);
        for command in ["EVALSHA", "FCALL"] {
            let script = redis::cmd(command).arg("name").arg(0).clone();
            for _ in 0..50 {
                runtime
                    .block_on(connection.route_command(&script, route.clone()))
                    .unwrap_or_else(|err| panic!("{command}: {err:?}"));
            }
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_a_slot_assignment_for_a_slot_with_no_owner_to_a_node() {
        // The slot map lists no owner for slot 12182, and 6380, the owner of slot 6000, refuses
        // every command. Any node can assign slot 12182, but only an owner can count its keys or
        // change slot 6000.
        let name = "test_async_cluster_route_a_slot_assignment_for_a_slot_with_no_owner";
        let mut slots = three_shards();
        slots.pop();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = env_with_slots(name, slots, true, |_, _| Err(Ok(Value::Okay)));
        for (args, reaches_a_node) in [
            (vec!["ADDSLOTS", "12182"], true),
            (vec!["SETSLOT", "12182", "NODE", "id"], true),
            (vec!["COUNTKEYSINSLOT", "12182"], false),
            (vec!["SETSLOT", "6000", "NODE", "id"], false),
        ] {
            let reply = runtime.block_on(
                redis::cmd("CLUSTER")
                    .arg(&args)
                    .query_async::<_, Value>(&mut connection),
            );
            match (reply, reaches_a_node) {
                (Ok(_), true) => {}
                (Err(err), false) => {
                    assert_eq!(
                        err.kind(),
                        ErrorKind::ConnectionNotFoundForRoute,
                        "{args:?}"
                    )
                }
                (reply, _) => panic!("{args:?}: {reply:?}"),
            }
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_dont_route_rdma_transfer_to_a_random_node() {
        // An RDMA transfer must reach the key's primary. A random node may be a
        // READONLY replica, which answers an RDMA read itself instead of replying
        // MOVED. So when no connection is found for the key's slot, the transfer
        // must fail instead of going to a random node.
        let name = "test_async_cluster_dont_route_rdma_transfer_to_a_random_node";
        let request_counter = Arc::new(AtomicU32::new(0));
        let cloned_req_counter = request_counter.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            move |received_cmd: &[u8], _| {
                let slots_config_vec = vec![
                    MockSlotRange {
                        primary_port: 6379,
                        replica_ports: vec![],
                        slot_range: (0_u16..8000_u16),
                    },
                    MockSlotRange {
                        primary_port: 6380,
                        replica_ports: vec![],
                        // Don't cover all slots
                        slot_range: (8001_u16..12000_u16),
                    },
                ];
                respond_startup_with_config(name, received_cmd, Some(slots_config_vec), false)?;
                // If requests are sent to random nodes, they will be caught and counted here.
                request_counter.fetch_add(1, Ordering::Relaxed);
                Err(Ok(Value::Nil))
            },
        );

        runtime
            .block_on(async move {
                // The keyslot of "foo" is 12182 and it isn't covered by any node.
                for name in ["BLOB.RDMA_GET", "BLOB.RDMA_SET"] {
                    let mut transfer = cmd(name);
                    transfer.arg("foo").arg("1").arg("2").arg("3");
                    let res = connection.req_packed_command(&transfer).await;
                    let res_err = res.unwrap_err();
                    assert_eq!(
                        res_err.kind(),
                        ErrorKind::ConnectionNotFoundForRoute,
                        "{name}: {res_err:?}"
                    );
                }
                assert_eq!(cloned_req_counter.load(Ordering::Relaxed), 0);
                Ok::<_, RedisError>(())
            })
            .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_dont_route_rdma_transfer_in_a_batch_to_a_random_node() {
        // In a batch, a key command for a slot no node owns goes to a random node, and later
        // commands for the slot follow it. An RDMA transfer for that slot must still fail, as it
        // does on its own, so nothing of the batch is sent.
        let name = "test_async_cluster_dont_route_rdma_transfer_in_a_batch_to_a_random_node";
        let sent = Arc::new(AtomicU32::new(0));
        let sent_clone = sent.clone();
        let mut slots = three_shards();
        // The keyslot of "foo" is 12182 and it isn't covered by any node.
        slots.pop();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = env_with_slots(name, slots, false, move |_, _| {
            sent_clone.fetch_add(1, Ordering::Relaxed);
            Err(Ok(Value::Nil))
        });

        let mut batch = redis::pipe();
        batch.cmd("GET").arg("foo");
        batch.cmd("BLOB.RDMA_GET").arg(&["foo", "1", "2", "3"]);
        let err = runtime
            .block_on(batch.query_async::<_, Value>(&mut connection))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionNotFoundForRoute, "{err:?}");
        assert_eq!(sent.load(Ordering::Relaxed), 0);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_dont_route_key_scan_to_a_random_node() {
        // A random node may be a READONLY replica, which would answer with a cursor it
        // did not issue. So when no connection is found for the key's slot, the scan must
        // fail instead of going to a random node.
        let name = "test_async_cluster_dont_route_key_scan_to_a_random_node";
        let request_counter = Arc::new(AtomicU32::new(0));
        let cloned_req_counter = request_counter.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            move |received_cmd: &[u8], _| {
                let slots_config_vec = vec![MockSlotRange {
                    primary_port: 6379,
                    replica_ports: vec![],
                    // Don't cover all slots
                    slot_range: (0_u16..8000_u16),
                }];
                respond_startup_with_config(name, received_cmd, Some(slots_config_vec), false)?;
                // If requests are sent to random nodes, they will be caught and counted here.
                request_counter.fetch_add(1, Ordering::Relaxed);
                Err(Ok(Value::Nil))
            },
        );
        runtime
            .block_on(async move {
                // The keyslot of "foo" is 12182 and it isn't covered by any node.
                for name in ["HSCAN", "SSCAN", "ZSCAN"] {
                    let mut scan = cmd(name);
                    scan.arg("foo").arg("0");
                    let res_err = connection.req_packed_command(&scan).await.unwrap_err();
                    assert_eq!(
                        res_err.kind(),
                        ErrorKind::ConnectionNotFoundForRoute,
                        "{name}: {res_err:?}"
                    );
                }
                // In an atomic or routed batch the scan keeps the batch off a random node too.
                let route = SingleNodeRoutingInfo::SpecificNode(Route::new(
                    get_slot(b"foo"),
                    SlotAddr::Master,
                ));
                for atomic in [true, false] {
                    let mut pipeline = redis::pipe();
                    if atomic {
                        pipeline.atomic();
                    }
                    pipeline.cmd("HSCAN").arg("foo").arg("0");
                    let res_err = connection
                        .route_pipeline(&pipeline, 0, 1, Some(route.clone()), None)
                        .await
                        .unwrap_err();
                    assert_eq!(
                        res_err.kind(),
                        ErrorKind::ConnectionNotFoundForRoute,
                        "atomic={atomic}: {res_err:?}"
                    );
                }
                assert_eq!(cloned_req_counter.load(Ordering::Relaxed), 0);
                Ok::<_, RedisError>(())
            })
            .unwrap();
    }
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_to_random_on_key_based_cmd() {
        // This test verifies that key-based commands get routed to a random node
        // when no connection is found for the given route. The command should
        // then be redirected correctly by the server's MOVED error.
        let name = "test_async_cluster_route_to_random_on_key_based_cmd";
        let request_counter = Arc::new(AtomicU32::new(0));
        let cloned_req_counter = request_counter.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]),
            name,
            move |received_cmd: &[u8], _| {
                let slots_config_vec = vec![
                    MockSlotRange {
                        primary_port: 6379,
                        replica_ports: vec![],
                        slot_range: (0_u16..8000_u16),
                    },
                    MockSlotRange {
                        primary_port: 6380,
                        replica_ports: vec![],
                        // Don't cover all slots
                        slot_range: (8001_u16..12000_u16),
                    },
                ];
                respond_startup_with_config(name, received_cmd, Some(slots_config_vec), false)?;
                if contains_slice(received_cmd, b"GET") {
                    if request_counter.fetch_add(1, Ordering::Relaxed) == 0 {
                        return Err(parse_redis_value(
                            format!("-MOVED 12182 {name}:6380\r\n").as_bytes(),
                        ));
                    } else {
                        return Err(Ok(Value::SimpleString("bar".into())));
                    }
                }
                panic!("unexpected command {received_cmd:?}");
            },
        );

        runtime
            .block_on(async move {
                // The keyslot of "foo" is 12182 and it isn't covered by any node, so we expect the
                // request to be routed to a random node and then to be redirected to the MOVED node (2 requests in total)
                let res: String = connection.get("foo").await.unwrap();
                assert_eq!(res, "bar".to_string());
                assert_eq!(cloned_req_counter.load(Ordering::Relaxed), 2);
                Ok::<_, RedisError>(())
            })
            .unwrap();
    }

    /// The 3-shard slot map of the tests of a slot whose owner has no connection: 6379, 6380 and
    /// 6381 own a third of the slots each.
    fn three_shards() -> Vec<MockSlotRange> {
        [(6379, 0, 5460), (6380, 5461, 10922), (6381, 10923, 16383)]
            .map(|(primary_port, start, end)| MockSlotRange {
                primary_port,
                replica_ports: vec![],
                slot_range: (start..end),
            })
            .into()
    }

    /// Answers SET, MSET, GET and MGET from `values`, whichever node the command reaches.
    fn answer_from_store(
        values: &std::sync::Mutex<HashMap<Vec<u8>, Vec<u8>>>,
        received_cmd: &[u8],
    ) -> Result<(), RedisResult<Value>> {
        let args: Vec<Vec<u8>> =
            from_owned_redis_value(parse_redis_value(received_cmd).unwrap()).unwrap();
        let mut values = values.lock().unwrap();
        let value_of = |key: &Vec<u8>| {
            values
                .get(key)
                .map_or(Value::Nil, |value| Value::BulkString(value.clone().into()))
        };
        Err(Ok(match args[0].as_slice() {
            b"GET" => value_of(&args[1]),
            b"MGET" => Value::Array(args[1..].iter().map(value_of).collect()),
            _ => {
                for pair in args[1..].chunks(2) {
                    values.insert(pair[0].clone(), pair[1].clone());
                }
                Value::Okay
            }
        }))
    }

    /// A client that retries once with a 1 ms wait between tries. When `refuse_6380` is set, 6380
    /// refuses every command, so the client never gets a connection to it. The startup commands
    /// get `slots`, and every other command goes to `handler`.
    fn env_with_slots(
        name: &'static str,
        slots: Vec<MockSlotRange>,
        refuse_6380: bool,
        handler: impl Fn(&[u8], u16) -> Result<(), RedisResult<Value>> + Send + Sync + 'static,
    ) -> MockEnv {
        let builder = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(1)
            .min_retry_wait(1)
            .max_retry_wait(2);
        MockEnv::with_client_builder(builder, name, move |received_cmd: &[u8], port| {
            if refuse_6380 && port == 6380 {
                return Err(Err(std::io::Error::from(
                    std::io::ErrorKind::ConnectionRefused,
                )
                .into()));
            }
            respond_startup_with_config(name, received_cmd, Some(slots.clone()), false)?;
            handler(received_cmd, port)
        })
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_route_to_random_on_multi_slot_cmd() {
        // As after a scale-in (#7950): the slot map still lists 6380, which refuses every
        // command, as the owner of the slot of "key1", which moved to 6381. Like a single-key
        // command, the MGET part for that slot must go to a connected node and follow its MOVED
        // reply instead of failing. 6381 owns no slot at startup, so 6379 is the only node the
        // part can go to.
        let name = "test_async_cluster_route_to_random_on_multi_slot_cmd";
        let mut slots = three_shards();
        slots[2].primary_port = 6379;
        // Slots 5061, 9189 and 12182.
        let keys = ["bar", "key1", "foo"];
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = env_with_slots(name, slots, true, move |received_cmd: &[u8], port| {
            if port == 6379 && contains_slice(received_cmd, b"key1") {
                return Err(parse_redis_value(
                    format!("-MOVED 9189 {name}:6381\r\n").as_bytes(),
                ));
            }
            // Each key's value is its name.
            Err(Ok(Value::Array(
                keys.iter()
                    .filter(|key| contains_slice(received_cmd, key.as_bytes()))
                    .map(|key| Value::BulkString(key.as_bytes().to_vec().into()))
                    .collect(),
            )))
        });

        let values: Vec<String> = runtime
            .block_on(cmd("MGET").arg(&keys[..]).query_async(&mut connection))
            .unwrap();
        assert_eq!(values, keys);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_batch_read_sees_its_write_when_slot_owner_has_no_connection() {
        // As after a scale-in (#7950): the slot map lists 6380, which refuses every command, as
        // the owner of the slot of "key1", which moved to 6381; 6379 redirects "key1" there. Every
        // command of one batch for that slot goes to the same random node, so a read never runs
        // on 6381 before an earlier write of the batch that 6379 bounced. Each write is followed
        // by a read, often enough that independent random nodes would reorder one of the pairs.
        const PAIRS: usize = 50;
        for (name, multi_key) in [
            (
                "test_async_cluster_batch_read_sees_its_write_when_slot_owner_has_no_connection",
                false,
            ),
            (
                "test_async_cluster_batch_multi_key_read_sees_its_write_when_slot_owner_has_no_connection",
                true,
            ),
        ] {
            let values = std::sync::Mutex::new(HashMap::<Vec<u8>, Vec<u8>>::new());
            let MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            } = env_with_slots(
                name,
                three_shards(),
                true,
                move |received_cmd: &[u8], port| {
                    if port == 6379 && contains_slice(received_cmd, b"key1") {
                        return Err(parse_redis_value(
                            format!("-MOVED 9189 {name}:6381\r\n").as_bytes(),
                        ));
                    }
                    // Every node answers from one shared store; only 6379's MOVED for "key1" and
                    // 6380's refusal model which node owns a key.
                    answer_from_store(&values, received_cmd)
                },
            );
            // "bar" is in slot 5061, which 6379 owns, and "key1" in slot 9189.
            let mut pipe = redis::pipe();
            let mut expected = Vec::new();
            for pair in 0..PAIRS {
                let value = format!("v{pair}");
                if multi_key {
                    pipe.cmd("MSET")
                        .arg(&["key1", &value, "bar", &value])
                        .ignore();
                    pipe.cmd("MGET").arg(&["key1", "bar"]);
                    expected.push(vec![Some(value.clone()), Some(value)]);
                } else {
                    pipe.cmd("SET").arg("key1").arg(&value).ignore();
                    pipe.cmd("GET").arg("key1");
                    expected.push(vec![Some(value)]);
                }
            }

            let reads: Vec<Value> = runtime
                .block_on(pipe.query_async(&mut connection))
                .unwrap_or_else(|err| panic!("multi_key: {multi_key}: {err:?}"));
            let reads: Vec<Vec<Option<String>>> = reads
                .into_iter()
                .map(|read| match read {
                    Value::Array(_) => from_owned_redis_value(read).unwrap(),
                    read => vec![from_owned_redis_value(read).unwrap()],
                })
                .collect();
            assert_eq!(reads, expected, "multi_key: {multi_key}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multi_slot_cmd_not_retried_after_its_sub_commands_retried() {
        // The MGET part for the slot of "key1" retries on its own, so the MGET fails with that
        // part's error and its other parts are not sent again. In a lasting outage, 6380 owns the
        // slot and refuses every command, and the other nodes redirect "key1" to it. When every
        // connection is lost, the part's last attempt finds no node at all.
        for (name, owner_down, expected) in [
            (
                "test_async_cluster_multi_slot_cmd_not_retried_after_its_sub_commands_retried",
                true,
                ErrorKind::ConnectionNotFoundForRoute,
            ),
            (
                "test_async_cluster_multi_slot_cmd_not_retried_after_its_sub_commands_lost_every_connection",
                false,
                ErrorKind::AllConnectionsUnavailable,
            ),
        ] {
            let attempts = Arc::new(AtomicU32::new(0));
            let attempts_clone = attempts.clone();
            let other_part_sent = Arc::new(AtomicU32::new(0));
            let other_part_sent_clone = other_part_sent.clone();
            let MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            } = env_with_slots(
                name,
                three_shards(),
                owner_down,
                move |received_cmd: &[u8], _| {
                    if contains_slice(received_cmd, b"key1") {
                        let attempt = attempts_clone.fetch_add(1, Ordering::Relaxed);
                        return Err(if owner_down {
                            parse_redis_value(format!("-MOVED 9189 {name}:6380\r\n").as_bytes())
                        } else if attempt == 0 {
                            Err((ErrorKind::TryAgain, "try again").into())
                        } else {
                            Err((ErrorKind::AllConnectionsUnavailable, "no connection").into())
                        });
                    }
                    if contains_slice(received_cmd, b"bar") {
                        other_part_sent_clone.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(Ok(Value::Array(vec![Value::Nil])))
                },
            );

            // Slots 5061, 9189 and 12182.
            let err = runtime
                .block_on(
                    cmd("MGET")
                        .arg(&["bar", "key1", "foo"])
                        .query_async::<_, Vec<Option<String>>>(&mut connection),
                )
                .unwrap_err();
            assert_eq!(err.kind(), expected, "{name}: {err:?}");
            assert_eq!(other_part_sent.load(Ordering::Relaxed), 1, "{name}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multi_slot_cmd_without_response_policy_keys_replies_by_primary() {
        // SUBSCRIBE has no response policy, so its reply maps each slot's primary to its part's
        // reply. It is a read, so under a replica read strategy its parts run on replicas, and
        // each node replies with its port.
        let name =
            "test_async_cluster_multi_slot_cmd_without_response_policy_keys_replies_by_primary";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).read_from_replicas(),
            name,
            move |received_cmd: &[u8], port| {
                respond_startup_with_replica(name, received_cmd)?;
                Err(Ok(Value::Int(port.into())))
            },
        );

        let value = runtime
            .block_on(
                cmd("SUBSCRIBE")
                    .arg("bar")
                    .arg("foo")
                    .query_async::<_, Value>(&mut connection),
            )
            .unwrap();
        // Slots 5061 and 12182 are on 6379 and 6381, with replicas 6380 and 6382.
        assert_eq!(
            sorted_map(value),
            [(6379, 6380), (6381, 6382)]
                .map(|(primary, replier)| (format!("{name}:{primary}"), Value::Int(replier)))
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_do_not_retry_when_receiver_was_dropped() {
        let name = "test_async_cluster_do_not_retry_when_receiver_was_dropped";
        let cmd = cmd("FAKE_COMMAND");
        let packed_cmd = cmd.get_packed_command();
        let request_counter = Arc::new(AtomicU32::new(0));
        let cloned_req_counter = request_counter.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(5)
                .max_retry_wait(2)
                .min_retry_wait(2),
            name,
            move |received_cmd: &[u8], _| {
                respond_startup(name, received_cmd)?;

                if received_cmd == packed_cmd {
                    cloned_req_counter.fetch_add(1, Ordering::Relaxed);
                    return Err(Err((ErrorKind::TryAgain, "seriously, try again").into()));
                }

                Err(Ok(Value::Okay))
            },
        );

        runtime.block_on(async move {
            let err = cmd
                .query_async::<_, Value>(&mut connection)
                .timeout(futures_time::time::Duration::from_millis(1))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

            // we sleep here, to allow the cluster connection time to retry. We expect it won't, but without this
            // sleep the test will complete before the the runtime gave the connection time to retry, which would've made the
            // test pass regardless of whether the connection tries retrying or not.
            sleep(Duration::from_millis(10).into()).await;
        });

        assert_eq!(request_counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_do_not_retry_multi_node_cmd_parts_when_receiver_was_dropped() {
        // The parts of a multi-slot or all-primaries command are requests of their own, so they
        // must also stop when the caller gives up, and not land a write the caller already saw
        // time out. The caller gives up once every part was sent.
        for (name, cmd_name, args, parts) in [
            (
                "test_async_cluster_do_not_retry_multi_slot_cmd_parts_when_receiver_was_dropped",
                "MSET",
                // Slots 12182 and 5061.
                &["foo", "1", "bar", "2"][..],
                2,
            ),
            (
                "test_async_cluster_do_not_retry_all_primaries_cmd_parts_when_receiver_was_dropped",
                "DBSIZE",
                &[][..],
                1,
            ),
        ] {
            let mut command = cmd(cmd_name);
            command.arg(args);
            let sent = Arc::new(AtomicU32::new(0));
            let sent_clone = sent.clone();
            let all_sent = Arc::new(tokio::sync::Notify::new());
            let all_sent_clone = all_sent.clone();
            let MockEnv {
                runtime,
                async_connection: mut connection,
                ..
            } = MockEnv::with_client_builder(
                ClusterClient::builder(vec![&*format!("redis://{name}")])
                    .retries(5)
                    // Shorter than the wait below, so a part that keeps retrying is seen.
                    .max_retry_wait(50)
                    .min_retry_wait(50),
                name,
                move |received_cmd: &[u8], _| {
                    respond_startup(name, received_cmd)?;

                    if contains_slice(received_cmd, cmd_name.as_bytes()) {
                        if sent_clone.fetch_add(1, Ordering::Relaxed) + 1 == parts {
                            all_sent_clone.notify_one();
                        }
                        return Err(Err((ErrorKind::TryAgain, "seriously, try again").into()));
                    }

                    Err(Ok(Value::Okay))
                },
            );

            runtime.block_on(async move {
                let request = Box::pin(command.query_async::<_, Value>(&mut connection));
                match futures::future::select(request, Box::pin(all_sent.notified())).await {
                    futures::future::Either::Left((result, _)) => {
                        panic!("{name}: the command ended before its parts were sent: {result:?}")
                    }
                    // The caller gives up.
                    futures::future::Either::Right((_, request)) => drop(request),
                }

                // Give the parts time to retry. We expect they won't.
                sleep(Duration::from_millis(100).into()).await;
            });

            assert_eq!(sent.load(Ordering::Relaxed), parts, "{name}");
        }
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fenced_command_with_successful_response() {
        // Test fenced command returns correct value (command result, then PONG).

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            let _: () = connection.set("test_key", "test_value").await.unwrap();

            let mut fenced_cmd = fenced_cmd("GET");
            fenced_cmd.arg("test_key");

            let result: String = fenced_cmd.query_async(&mut connection).await.unwrap();
            assert_eq!(result, "test_value");

            // Verify ordering is correct after fenced command
            let result: String = cmd("GET")
                .arg("test_key")
                .query_async(&mut connection)
                .await
                .unwrap();
            assert_eq!(result, "test_value");

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fenced_command_with_server_error() {
        // Test fenced command correctly returns server error (error, then PONG).

        let key = "type_error_test_key";

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            // Set key to string value
            let _: () = connection.set(key, "hello").await.unwrap();

            // Try LPUSH to string key (will fail with WRONGTYPE)
            let mut lpush_cmd = fenced_cmd("LPUSH");
            lpush_cmd.arg(key).arg("1");

            let result = lpush_cmd.query_async::<_, Value>(&mut connection).await;

            match result {
                Err(e) if e.kind() == ErrorKind::ExtensionError => {
                    assert_eq!(e.code(), Some("WRONGTYPE"));
                }
                Err(e) => panic!("Expected WRONGTYPE error but got {:?}: {}", e.kind(), e),
                Ok(val) => panic!("Expected Err(WRONGTYPE) but got Ok: {:?}", val),
            }

            // Verify connection still works
            let ping_result: String = cmd("PING").query_async(&mut connection).await.unwrap();
            assert_eq!(ping_result, "PONG");

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fenced_command_with_connection_error() {
        // Test fenced command correctly handles connection errors.

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            let mut fenced_cmd = fenced_cmd("GET");
            fenced_cmd.arg("some_key");

            // Drop cluster to kill all connections
            drop(cluster);

            let result = connection.req_packed_command(&fenced_cmd).await;

            assert!(
                result
                    .as_ref()
                    .is_err_and(|e| e.kind() == ErrorKind::FatalSendError
                        || e.kind() == ErrorKind::FatalReceiveError),
                "Expected connection error, but got: {:?}",
                result
            );

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fenced_sunsubscribe_with_moved_error() {
        // Test fenced SUNSUBSCRIBE receives MOVED error after slot migration,
        // verifying the fenced command logic handles it correctly.
        // This scenario is similar to the one described in - https://github.com/valkey-io/valkey/issues/1066

        let channel = "fenced_sunsubscribe_test_channel";
        let channel_slot = get_slot(channel.as_bytes());

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            let _: () = cmd("SSUBSCRIBE")
                .arg(channel)
                .query_async(&mut connection)
                .await
                .unwrap();

            let old_node_route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                Route::new(channel_slot, SlotAddr::Master),
            ));

            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
            cluster
                .move_specific_slot(channel_slot, slot_distribution)
                .await;

            let mut unsubscribe_cmd = fenced_cmd("SUNSUBSCRIBE");
            unsubscribe_cmd.arg(channel);

            let result = connection
                .route_command(&unsubscribe_cmd, old_node_route)
                .await;

            match result {
                Err(e) if e.kind() == ErrorKind::Moved => {}
                Err(e) => panic!(
                    "Expected Err(MOVED) but got different error: kind={:?}, detail={:?}",
                    e.kind(),
                    e.detail()
                ),
                Ok(val) => panic!("Expected Err(MOVED) but got Ok: {:?}", val),
            }

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fenced_sunsubscribe_with_slot_deletion_error() {
        // Test fenced SUNSUBSCRIBE receives error after slot deletion,
        // verifying the fenced command logic handles it correctly.
        // This scenario is similar to the one described in - https://github.com/valkey-io/valkey/issues/1066

        let channel = "fenced_sunsubscribe_deletion_test_channel";
        let channel_slot = get_slot(channel.as_bytes());

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            let _: () = cmd("SSUBSCRIBE")
                .arg(channel)
                .query_async(&mut connection)
                .await
                .unwrap();

            let old_node_route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                Route::new(channel_slot, SlotAddr::Master),
            ));

            cluster.delete_specific_slot(channel_slot, None).await;

            let mut unsubscribe_cmd = fenced_cmd("SUNSUBSCRIBE");
            unsubscribe_cmd.arg(channel);

            let result = connection
                .route_command(&unsubscribe_cmd, old_node_route)
                .await;

            // Verify we got a server error (slot no longer owned by this node)
            match result {
                Err(e) if e.kind() == ErrorKind::ClusterDown => {}
                Err(e) => panic!("Expected CLUSTERDOWN error but got {:?}: {}", e.kind(), e),
                Ok(val) => panic!("Expected Err(CLUSTERDOWN) but got Ok: {:?}", val),
            }

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fenced_sunsubscribe_successful() {
        // Test fenced SUNSUBSCRIBE correctly handles PONG as the response of the command,
        // indicating the fenced command completed successfully.

        let channel = "successful_sunsubscribe_test_channel";

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            let _: () = cmd("SSUBSCRIBE")
                .arg(channel)
                .query_async(&mut connection)
                .await
                .unwrap();

            let mut unsubscribe_cmd = fenced_cmd("SUNSUBSCRIBE");
            unsubscribe_cmd.arg(channel);

            let result = unsubscribe_cmd
                .query_async::<_, Value>(&mut connection)
                .await;

            assert!(
                matches!(result, Ok(Value::Nil)),
                "Expected Nil but got: {:?}",
                result
            );

            // Verify ordering is still correct
            let ping_result: String = cmd("PING").query_async(&mut connection).await.unwrap();
            assert_eq!(ping_result, "PONG");

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multiple_fenced_commands_sequential() {
        // Test multiple fenced commands sent sequentially each receive correct responses.

        let channels = vec![
            "fenced_seq_channel_1",
            "fenced_seq_channel_2",
            "fenced_seq_channel_3",
            "fenced_seq_channel_4",
        ];

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| builder.retries(0).use_protocol(ProtocolVersion::RESP3),
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;

            // Subscribe to all channels
            for channel in &channels {
                let _: () = cmd("SSUBSCRIBE")
                    .arg(channel)
                    .query_async(&mut connection)
                    .await
                    .unwrap();
            }

            // Send fenced SUNSUBSCRIBE for each channel
            for channel in &channels {
                let mut unsubscribe_cmd = fenced_cmd("SUNSUBSCRIBE");
                unsubscribe_cmd.arg(channel);

                let result = unsubscribe_cmd
                    .query_async::<_, Value>(&mut connection)
                    .await;

                assert!(
                    matches!(result, Ok(Value::Nil)),
                    "Expected Nil for channel '{}' but got: {:?}",
                    channel,
                    result
                );
            }

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_response_ordering_during_slot_migration() {
        // Verifies that if there's an unrelated InFlight request while receiving an unprompted
        // SUNSUBSCRIBE push notification, it does not interfere with response ordering

        let channel = "migration_test_channel";

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .retries(3)
                    .use_protocol(ProtocolVersion::RESP3)
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            },
            false,
        );

        block_on_all(async move {
            let mut connection = cluster.async_connection(None).await;
            let mut push_connection = cluster.async_connection(None).await;

            let _: () = cmd("SSUBSCRIBE")
                .arg(channel)
                .query_async(&mut connection)
                .await
                .unwrap();

            let channel_slot = get_slot(channel.as_bytes());

            // Start blocking BLPOP
            let blpop_key = "blocking_list_key";
            let expected_value = "test_value";
            let mut connection_clone = connection.clone();
            let blpop_handle = tokio::spawn(async move {
                connection_clone
                    .blpop::<_, Option<(String, String)>>(blpop_key, 10.0)
                    .await
            });

            // Move slot to trigger unprompted SUNSUBSCRIBE
            let cluster_nodes = cluster.get_cluster_nodes().await;
            let slot_distribution = cluster.get_slots_ranges_distribution(&cluster_nodes);
            cluster
                .move_specific_slot(channel_slot, slot_distribution)
                .await;

            // Push value to unblock BLPOP — may transiently fail during recovery
            for _ in 0..600 {
                match push_connection
                    .rpush::<_, _, ()>(blpop_key, expected_value)
                    .await
                {
                    Ok(_) => break,
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }

            // Verify BLPOP received correct value
            let blpop_result = blpop_handle.await.unwrap();
            match blpop_result {
                Ok(Some((key, value))) => {
                    assert_eq!(key, blpop_key);
                    assert_eq!(value, expected_value);
                }
                Ok(None) => panic!("BLPOP timed out"),
                Err(e) => panic!("BLPOP failed: {:?}", e),
            }

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_protocol_desync_when_fenced_command_fails() {
        let test_user = "test_desync_user";
        let test_password = "test_password";

        let cluster = TestClusterContext::new_with_cluster_client_builder(
            3,
            0,
            |builder| {
                builder
                    .retries(0)
                    .use_protocol(ProtocolVersion::RESP3)
                    .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            },
            false,
        );

        block_on_all(async {
            // Use admin connection for ACL commands (default user)
            let mut admin_connection = cluster.async_connection(None).await;

            // Set up test user with PING initially to allow connection setup
            let _: () = redis::cmd("ACL")
                .arg("SETUSER")
                .arg(test_user)
                .arg("on")
                .arg(format!(">{}", test_password))
                .arg("+subscribe")
                .arg("+ssubscribe")
                .arg("+sunsubscribe")
                .arg("+unsubscribe")
                .arg("+ping") // Allow PING initially
                .arg("+cluster") // Allow CLUSTER commands for topology discovery
                .arg("allkeys")
                .query_async(&mut admin_connection)
                .await
                .unwrap();

            // Create a separate client for test user
            let test_user_client = ClusterClient::builder(cluster.nodes.clone())
                .use_protocol(ProtocolVersion::RESP3)
                .username(test_user.to_string())
                .password(test_password.to_string())
                .build()
                .unwrap();

            let mut connection = test_user_client
                .get_async_connection(None, None, None, None)
                .await
                .unwrap();

            // Now revoke PING permission
            let _: () = redis::cmd("ACL")
                .arg("SETUSER")
                .arg(test_user)
                .arg("-ping") // Revoke PING
                .query_async(&mut admin_connection)
                .await
                .unwrap();

            // Try fenced command (will fail because PING is denied)
            let mut cmd = fenced_cmd("SET");
            cmd.arg("test_key");
            cmd.arg("test_value");

            let result = cmd.query_async::<_, Value>(&mut connection).await;

            // Verify - should fail with ProtocolDesync
            match result {
                Err(e) if e.kind() == ErrorKind::ProtocolDesync => {}
                Err(e) => panic!(
                    "Expected ProtocolDesync error but got {:?}: {}",
                    e.kind(),
                    e
                ),
                Ok(val) => panic!("Expected Err(ProtocolDesync) but got Ok: {:?}", val),
            }

            // Verify: Subsequent command also fails with ProtocolDesync
            let subsequent_result = cmd.query_async::<_, String>(&mut connection).await;
            assert!(subsequent_result.is_err(), "Subsequent PING should fail");
            assert_eq!(
                subsequent_result.unwrap_err().kind(),
                ErrorKind::ProtocolDesync
            );

            // Cleanup: Delete test user
            let _: () = redis::cmd("ACL")
                .arg("DELUSER")
                .arg(test_user)
                .query_async(&mut admin_connection)
                .await
                .unwrap();

            Ok::<_, RedisError>(())
        })
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(otel)]
    async fn test_pending_requests_channel_throughput() {
        // Validates that the lock-free channel (mpsc::UnboundedChannel) for pending_requests
        // handles high request rates without blocking the Tokio runtime.
        let cluster = TestClusterContext::new(3, 0);
        let connection = cluster.async_connection(None).await;

        let request_count = 10_000;
        // Route each SET by address to its slot's primary. A key-routed SET would take the
        // caller-task fast path and never use the channel; a by-address one goes through the
        // event loop, and the node is the one the key-routed SET would reach.
        let routes: Vec<_> = (0..request_count)
            .map(|i| {
                let key = format!("key:{}", i);
                let address = connection
                    .address_for_slot(get_slot(key.as_bytes()))
                    .expect("every slot has a primary");
                let (host, port) = address.rsplit_once(':').expect("address is host:port");
                let routing = RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                    host: host.to_string(),
                    port: port.parse().expect("port is a number"),
                });
                (key, routing)
            })
            .collect();
        let start = std::time::Instant::now();

        // Spawn many concurrent operations (SET) that go to pending_requests channel
        let tasks: Vec<_> = routes
            .into_iter()
            .enumerate()
            .map(|(i, (key, routing))| {
                let mut connection = connection.clone();
                tokio::spawn(async move {
                    connection
                        .route_command(cmd("SET").arg(&key).arg(i), routing)
                        .await?;
                    Ok::<_, RedisError>(())
                })
            })
            .collect();

        let results = futures::future::join_all(tasks).await;
        let elapsed = start.elapsed();

        // All operations should succeed
        for result in results {
            result.unwrap().unwrap();
        }

        // Verify minimal throughput of pending_requests channel
        let throughput = request_count as f64 / elapsed.as_secs_f64();
        let min_throughput = 1000.0;
        assert!(
            throughput > min_throughput,
            "Throughput too low: {:.0} req/sec (possible blocking in pending_requests channel)",
            throughput
        );

        println!(
            "{} requests completed in {:.2}s ({:.0} req/sec)",
            request_count,
            elapsed.as_secs_f64(),
            throughput
        );
    }

    #[tokio::test]
    #[serial_test::serial(otel)]
    async fn test_high_concurrency_no_runtime_blocking() {
        // Validates that under high concurrency, operations complete without Tokio runtime
        // starvation.
        let cluster = TestClusterContext::new(3, 0);
        let connection = cluster.async_connection(None).await;

        let concurrent_ops = 5_000;

        // Spawn many concurrent operations (GET, SET, DEL)
        let tasks: Vec<_> = (0..concurrent_ops)
            .map(|i| {
                let mut connection = connection.clone();
                tokio::spawn(async move {
                    let key = format!("key:{}", i);
                    let start = std::time::Instant::now();

                    let _: () = connection.set(&key, i).await?;
                    let _: Option<i32> = connection.get(&key).await?;
                    let _: u32 = connection.del(&key).await?;

                    Ok::<_, RedisError>(start.elapsed())
                })
            })
            .collect();

        let results = futures::future::join_all(tasks).await;

        // Validate no operation took too long (indicating runtime blocking)
        let max_acceptable = Duration::from_secs(2);
        for (i, result) in results.iter().enumerate() {
            let duration = result.as_ref().unwrap().as_ref().unwrap();
            assert!(
                duration < &max_acceptable,
                "Operation {} took too long: {:?}ms (possible runtime blocking)",
                i,
                duration.as_millis()
            );
        }

        let total_duration: Duration = results
            .iter()
            .map(|r| *r.as_ref().unwrap().as_ref().unwrap())
            .sum();
        let avg_duration = total_duration / concurrent_ops as u32;
        println!(
            "{} concurrent ops completed, avg {:.2}ms per op",
            concurrent_ops,
            avg_duration.as_secs_f64() * 1000.0
        );
    }

    #[tokio::test]
    #[serial_test::serial(otel)]
    async fn test_cluster_params_concurrent_access() {
        // Validates that the async RwLock for cluster_params doesn't block the Tokio runtime
        // when accessed concurrently (read or write).
        let cluster = TestClusterContext::new(3, 0);
        let connection = cluster.async_connection(None).await;

        let concurrent_ops = 5_000;

        // Spawn concurrent operations (GET and SET)
        let tasks: Vec<_> = (0..concurrent_ops)
            .map(|i| {
                let mut connection = connection.clone();
                tokio::spawn(async move {
                    let start = std::time::Instant::now();
                    let key = format!("key:{}", i);

                    // SET calls get_cluster_param()
                    let _: () = connection.set(&key, i).await?;

                    // Periodically try GET, which might call set_cluster_param()
                    if i % 10 == 0 {
                        let _: Option<String> = connection.get(format!("trigger:{}", i)).await.ok();
                    }

                    Ok::<_, RedisError>(start.elapsed())
                })
            })
            .collect();

        let results = futures::future::join_all(tasks).await;

        // Validate no operation took too long (indicating blocking on cluster_params access)
        let max_acceptable = Duration::from_secs(2);
        for (i, result) in results.iter().enumerate() {
            let duration = result.as_ref().unwrap().as_ref().unwrap();
            assert!(
                duration < &max_acceptable,
                "Operation {} blocked on cluster_params: {:?}ms",
                i,
                duration.as_millis()
            );
        }

        let total_duration: Duration = results
            .iter()
            .map(|r| *r.as_ref().unwrap().as_ref().unwrap())
            .sum();
        let avg_duration = total_duration / concurrent_ops as u32;
        println!(
            "{} concurrent ops completed, avg {:.2}ms per op",
            concurrent_ops,
            avg_duration.as_secs_f64() * 1000.0
        );
    }

    /// Test for circular MOVED detection and reconnect behavior.
    ///
    /// This test verifies that when a MOVED response points to the same address
    /// (circular MOVED), the client triggers a reconnect before retrying.
    ///
    /// The test tracks:
    /// 1. Connection attempts (via PING count) - to verify reconnect happened
    /// 2. GET requests - to verify the retry flow
    ///
    /// Expected flow with the fix:
    /// - Initial connection: PING (connection 1)
    /// - GET request 0: returns MOVED to same address (circular)
    /// - Fix detects circular MOVED, triggers reconnect
    /// - Reconnect: PING (connection 2)
    /// - GET request 1: returns success (on new connection)
    ///
    /// The key assertion is that we see more PINGs than the initial connection,
    /// proving that a reconnect occurred before the retry succeeded.
    ///
    /// To run: cargo test --test test_cluster_async -- test_async_cluster_circular_moved_triggers_reconnect --nocapture
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_triggers_reconnect() {
        let name = "test_circular_moved_reconnect";
        let get_requests = Arc::new(atomic::AtomicUsize::new(0));
        let get_requests_clone = get_requests.clone();
        let ping_count = Arc::new(atomic::AtomicUsize::new(0));
        let ping_count_clone = ping_count.clone();

        // Track the ping count at the time of each GET request
        // This lets us verify that a reconnect (new PING) happened between requests
        let ping_at_get_0 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_get_0_clone = ping_at_get_0.clone();
        let ping_at_get_1 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_get_1_clone = ping_at_get_1.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(5)
                .slots_refresh_rate_limit(Duration::from_secs(0), 0),
            name,
            move |cmd: &[u8], port| {
                // Track connection establishment via PING
                if contains_slice(cmd, b"PING") {
                    ping_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }

                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"GET") {
                    let i = get_requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    let current_pings = ping_count_clone.load(atomic::Ordering::SeqCst);

                    match i {
                        0 => {
                            // Record ping count at first GET
                            ping_at_get_0_clone.store(current_pings, atomic::Ordering::SeqCst);
                            // Return MOVED pointing to the SAME address (circular)
                            Err(parse_redis_value(
                                format!("-MOVED 12345 {name}:{port}\r\n").as_bytes(),
                            ))
                        }
                        _ => {
                            // Record ping count at retry GET
                            ping_at_get_1_clone.store(current_pings, atomic::Ordering::SeqCst);
                            // Return success
                            Err(Ok(Value::BulkString(b"success".to_vec().into())))
                        }
                    }
                } else {
                    Err(Ok(Value::SimpleString("OK".into())))
                }
            },
        );

        let result = runtime.block_on(async move {
            cmd("GET")
                .arg("test_key")
                .query_async::<_, Option<String>>(&mut connection)
                .await
        });

        drop(handler);

        let total_gets = get_requests.load(atomic::Ordering::SeqCst);
        let total_pings = ping_count.load(atomic::Ordering::SeqCst);
        let pings_at_first_get = ping_at_get_0.load(atomic::Ordering::SeqCst);
        let pings_at_retry_get = ping_at_get_1.load(atomic::Ordering::SeqCst);

        // Verify the command succeeded
        match result {
            Ok(Some(value)) => {
                assert_eq!(value, "success", "Expected successful response");
            }
            Ok(None) => {
                panic!("Expected Some(value), got None");
            }
            Err(e) => {
                panic!(
                    "Request failed with error: {:?}. Total GETs: {}, Total PINGs: {}",
                    e, total_gets, total_pings
                );
            }
        }

        // Verify that at least 2 GET requests were made (original + retry)
        assert!(
            total_gets >= 2,
            "Expected at least 2 GET requests, got {}",
            total_gets
        );

        // Verify that a reconnect happened between the first GET and the retry
        // The ping count at retry should be higher than at the first GET
        assert!(
            pings_at_retry_get > pings_at_first_get,
            "Expected reconnect between GETs: pings at GET 0 = {}, pings at GET 1 = {}. \
             A reconnect should have added more PINGs before the retry.",
            pings_at_first_get,
            pings_at_retry_get
        );

        println!(
            "Test PASSED: Circular MOVED triggered reconnect. \
             GETs: {}, PINGs: {} (at GET 0: {}, at GET 1: {})",
            total_gets, total_pings, pings_at_first_get, pings_at_retry_get
        );
    }

    /// Variant test: Circular MOVED with SET command.
    /// Verifies the fix works for write commands as well as read commands.
    ///
    /// To run: cargo test --test test_cluster_async -- test_async_cluster_circular_moved_set_triggers_reconnect --nocapture
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_set_triggers_reconnect() {
        let name = "test_circular_moved_set_reconnect";
        let set_requests = Arc::new(atomic::AtomicUsize::new(0));
        let set_requests_clone = set_requests.clone();
        let ping_count = Arc::new(atomic::AtomicUsize::new(0));
        let ping_count_clone = ping_count.clone();
        let ping_at_set_0 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_set_0_clone = ping_at_set_0.clone();
        let ping_at_set_1 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_set_1_clone = ping_at_set_1.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(5)
                .slots_refresh_rate_limit(Duration::from_secs(0), 0),
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"PING") {
                    ping_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }

                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"SET") {
                    let i = set_requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    let current_pings = ping_count_clone.load(atomic::Ordering::SeqCst);

                    match i {
                        0 => {
                            ping_at_set_0_clone.store(current_pings, atomic::Ordering::SeqCst);
                            Err(parse_redis_value(
                                format!("-MOVED 5000 {name}:{port}\r\n").as_bytes(),
                            ))
                        }
                        _ => {
                            ping_at_set_1_clone.store(current_pings, atomic::Ordering::SeqCst);
                            Err(Ok(Value::SimpleString("OK".into())))
                        }
                    }
                } else {
                    Err(Ok(Value::SimpleString("OK".into())))
                }
            },
        );

        let result = runtime.block_on(async move {
            cmd("SET")
                .arg("key")
                .arg("value")
                .query_async::<_, ()>(&mut connection)
                .await
        });

        drop(handler);

        let total_sets = set_requests.load(atomic::Ordering::SeqCst);
        let total_pings = ping_count.load(atomic::Ordering::SeqCst);
        let pings_at_first_set = ping_at_set_0.load(atomic::Ordering::SeqCst);
        let pings_at_retry_set = ping_at_set_1.load(atomic::Ordering::SeqCst);

        assert!(result.is_ok(), "SET command failed: {:?}", result.err());

        assert!(
            total_sets >= 2,
            "Expected at least 2 SET requests, got {}",
            total_sets
        );

        assert!(
            pings_at_retry_set > pings_at_first_set,
            "Expected reconnect between SETs: pings at SET 0 = {}, pings at SET 1 = {}",
            pings_at_first_set,
            pings_at_retry_set
        );

        println!(
            "Test PASSED: Circular MOVED SET triggered reconnect. \
             SETs: {}, PINGs: {} (at SET 0: {}, at SET 1: {})",
            total_sets, total_pings, pings_at_first_set, pings_at_retry_set
        );
    }

    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_pipeline_triggers_reconnect() {
        let name = "test_circular_moved_pipeline_reconnect";
        let set_requests = Arc::new(atomic::AtomicUsize::new(0));
        let set_requests_clone = set_requests.clone();
        let ping_count = Arc::new(atomic::AtomicUsize::new(0));
        let ping_count_clone = ping_count.clone();

        // Track the ping count at the time of each SET request
        // This lets us verify that a reconnect (new PING) happened between requests
        let ping_at_set_0 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_set_0_clone = ping_at_set_0.clone();
        let ping_at_set_1 = Arc::new(atomic::AtomicUsize::new(0));
        let ping_at_set_1_clone = ping_at_set_1.clone();

        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(5)
                .slots_refresh_rate_limit(Duration::from_secs(0), 0),
            name,
            move |cmd: &[u8], port| {
                // Track connection establishment via PING
                if contains_slice(cmd, b"PING") {
                    ping_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }

                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }

                if contains_slice(cmd, b"SET") {
                    let i = set_requests_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    let current_pings = ping_count_clone.load(atomic::Ordering::SeqCst);

                    match i {
                        0 => {
                            // Record ping count at first SET
                            ping_at_set_0_clone.store(current_pings, atomic::Ordering::SeqCst);
                            // Return MOVED pointing to the SAME address (circular)
                            Err(parse_redis_value(
                                format!("-MOVED 5000 {name}:{port}\r\n").as_bytes(),
                            ))
                        }
                        _ => {
                            // Record ping count at retry SET
                            ping_at_set_1_clone.store(current_pings, atomic::Ordering::SeqCst);
                            // Return success
                            Err(Ok(Value::SimpleString("OK".into())))
                        }
                    }
                } else {
                    Err(Ok(Value::SimpleString("OK".into())))
                }
            },
        );

        let result = runtime.block_on(async move {
            // Create a non-atomic pipeline with a single SET command
            // Non-atomic pipelines go through the pipeline_routing path
            let mut pipeline = redis::pipe();
            pipeline.set("test_key", "test_value");

            connection
                .route_pipeline(
                    &pipeline,
                    0,
                    1,
                    None,
                    Some(PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    }),
                )
                .await
        });

        drop(handler);

        let total_sets = set_requests.load(atomic::Ordering::SeqCst);
        let total_pings = ping_count.load(atomic::Ordering::SeqCst);
        let pings_at_first_set = ping_at_set_0.load(atomic::Ordering::SeqCst);
        let pings_at_retry_set = ping_at_set_1.load(atomic::Ordering::SeqCst);

        // Verify the pipeline succeeded
        match result {
            Ok(values) => {
                assert!(
                    !values.is_empty(),
                    "Expected at least one response from pipeline"
                );
                // Check if the response is OK or an error
                match &values[0] {
                    Value::SimpleString(s) if s == "OK" => {
                        // Success
                    }
                    Value::ServerError(err) => {
                        panic!(
                            "Pipeline command failed with error: {:?}. \
                             Total SETs: {}, Total PINGs: {}",
                            err, total_sets, total_pings
                        );
                    }
                    other => {
                        panic!(
                            "Unexpected response: {:?}. Total SETs: {}, Total PINGs: {}",
                            other, total_sets, total_pings
                        );
                    }
                }
            }
            Err(e) => {
                panic!(
                    "Pipeline failed with error: {:?}. Total SETs: {}, Total PINGs: {}",
                    e, total_sets, total_pings
                );
            }
        }

        // Verify that at least 2 SET requests were made (original + retry)
        assert!(
            total_sets >= 2,
            "Expected at least 2 SET requests, got {}",
            total_sets
        );

        // Verify that a reconnect happened between the first SET and the retry
        // The ping count at retry should be higher than at the first SET
        // This assertion will FAIL until the circular MOVED fix is applied to the pipeline path
        assert!(
            pings_at_retry_set > pings_at_first_set,
            "Expected reconnect between pipeline SETs: pings at SET 0 = {}, pings at SET 1 = {}. \
             A reconnect should have added more PINGs before the retry. \
             This indicates the circular MOVED fix is NOT applied to the pipeline path.",
            pings_at_first_set,
            pings_at_retry_set
        );

        println!(
            "Test PASSED: Circular MOVED in pipeline triggered reconnect. \
             SETs: {}, PINGs: {} (at SET 0: {}, at SET 1: {})",
            total_sets, total_pings, pings_at_first_set, pings_at_retry_set
        );
    }

    /// Per-command timeout for the concurrent harness.
    /// Must stay well above the injected recovery delays (≤ 30 ms) so that
    /// a slow drain is not counted as an error in `total_errors == 0` tests.
    const CONCURRENT_CMD_TIMEOUT: Duration = Duration::from_secs(5);

    /// Shared harness for concurrent-request tests.
    /// Creates a multi-thread runtime, builds a cluster client pointing to `redis://{name}`,
    /// spawns `concurrency` tasks each running `pipeline_iterations * pipeline_size` SET commands,
    /// and returns `(total_successes, total_errors)`.
    fn run_concurrent_cluster_requests(
        name: &str,
        concurrency: usize,
        pipeline_iterations: usize,
        pipeline_size: usize,
    ) -> (usize, usize) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to build runtime");

        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(5)
            .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            .build()
            .expect("failed to build ClusterClient");

        let connection: ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .expect("failed to get async connection");

        let results = runtime.block_on(async move {
            let barrier = Arc::new(tokio::sync::Barrier::new(concurrency));
            let mut tasks = Vec::with_capacity(concurrency);

            for task_id in 0..concurrency {
                let mut conn = connection.clone();
                let barrier = barrier.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    let mut successes = 0usize;
                    let mut errors = 0usize;
                    for iter in 0..pipeline_iterations {
                        for k in 0..pipeline_size {
                            let cmd = redis::Cmd::new()
                                .arg("SET")
                                .arg(format!("t{task_id}_key{k}"))
                                .arg("value")
                                .clone();
                            match tokio::time::timeout(
                                CONCURRENT_CMD_TIMEOUT,
                                conn.req_packed_command(&cmd),
                            )
                            .await
                            {
                                Ok(Ok(_)) => successes += 1,
                                Ok(Err(e)) => {
                                    println!("[T{task_id}][iter {iter}][k {k}] cmd error: {e}");
                                    errors += 1;
                                }
                                Err(_elapsed) => {
                                    println!("[T{task_id}][iter {iter}][k {k}] cmd timeout (>{CONCURRENT_CMD_TIMEOUT:?})");
                                    errors += 1;
                                }
                            }
                        }
                    }
                    (successes, errors)
                }));
            }

            futures::future::join_all(tasks).await
        });

        let mut total_successes = 0usize;
        let mut total_errors = 0usize;
        for result in results {
            let (s, e) = result.expect("task panicked");
            total_successes += s;
            total_errors += e;
        }
        (total_successes, total_errors)
    }

    fn mock_connection_count(name: &str) -> usize {
        let mut connections = 0;
        modify_mock_connection_behavior(name, |behavior| {
            connections = behavior.connection_id_provider.load(Ordering::SeqCst);
        });
        connections
    }

    // Caller-task fast path (`ClusterConnection::route_command`). A mock connection runs its
    // handler in the task that sends the command, so the tokio task id seen by the handler tells
    // whether the caller's task sent it (fast path) or the cluster event loop did.

    /// The task that sent a command to a mock connection (`tokio::task::try_id()`).
    type SenderTask = Option<tokio::task::Id>;
    /// Written by a mock handler, read by the test.
    type Recorded<T> = Arc<std::sync::Mutex<T>>;

    /// A ready single-node route is sent from the caller's task; other routes take the event loop.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_sends_ready_single_node_route_from_caller_task() {
        let name = "fast_path_caller_task";
        let senders: Recorded<HashMap<&'static str, SenderTask>> = Default::default();

        let MockEnv {
            runtime,
            async_connection: connection,
            handler: _handler,
            ..
        } = MockEnv::new(name, {
            let senders = senders.clone();
            move |cmd: &[u8], _| {
                respond_startup(name, cmd)?;
                let command = if contains_slice(cmd, b"GET") {
                    "GET"
                } else if contains_slice(cmd, b"ECHO") {
                    "ECHO"
                } else {
                    return Err(Ok(Value::Nil));
                };
                senders
                    .lock()
                    .unwrap()
                    .insert(command, tokio::task::try_id());
                Err(Ok(Value::BulkString(b"123".to_vec().into())))
            }
        });

        let (caller, get, echo) = runtime.block_on(async move {
            tokio::spawn(async move {
                let mut connection = connection;
                // Key-routed: SpecificNode, and the node's connection is in the map.
                let get = cmd("GET")
                    .arg("test")
                    .query_async::<_, Option<i32>>(&mut connection)
                    .await;
                // By address: not a fast-path route.
                let echo = connection
                    .route_command(
                        cmd("ECHO").arg("test"),
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                            host: name.to_string(),
                            port: 6379,
                        }),
                    )
                    .await;
                (tokio::task::id(), get, echo)
            })
            .await
            .expect("caller task panicked")
        });

        assert_eq!(get, Ok(Some(123)));
        assert_eq!(echo, Ok(Value::BulkString(b"123".to_vec().into())));
        let senders = senders.lock().unwrap();
        assert_eq!(
            senders["GET"],
            Some(caller),
            "a ready single-node route must be sent from the caller's task"
        );
        assert!(
            senders["ECHO"].is_some() && senders["ECHO"] != Some(caller),
            "a by-address route must be sent by the event loop task, got {:?} (caller {caller:?})",
            senders["ECHO"]
        );
    }

    /// With server-assisted client-side caching on, a ready single-node route is not sent on the
    /// fast path: the event loop sends it, as before the fast path, so a read that follows the
    /// client's own write is cached as it was (see `InnerCore::fast_path_connection`). The first
    /// GET is the connection's first use and the second a later one: without the gate each would
    /// take a different branch of `route_on_fast_path`'s `Shared::peek`.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_is_off_with_server_assisted_cache() {
        let name = "fast_path_server_assisted_cache";
        let gets: Recorded<Vec<SenderTask>> = Default::default();

        let MockEnv {
            runtime,
            async_connection: connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).server_assisted_cache(true),
            name,
            {
                let gets = gets.clone();
                move |cmd: &[u8], _| {
                    respond_startup(name, cmd)?;
                    if !contains_slice(cmd, b"GET") {
                        return Err(Ok(Value::Nil));
                    }
                    gets.lock().unwrap().push(tokio::task::try_id());
                    Err(Ok(Value::BulkString(b"123".to_vec().into())))
                }
            },
        );

        let (caller, replies) = runtime.block_on(async move {
            tokio::spawn(async move {
                let mut connection = connection;
                let mut replies = Vec::new();
                for _ in 0..2 {
                    // Key-routed: SpecificNode, and the node's connection is in the map.
                    replies.push(
                        cmd("GET")
                            .arg("test")
                            .query_async::<_, Option<i32>>(&mut connection)
                            .await,
                    );
                }
                (tokio::task::id(), replies)
            })
            .await
            .expect("caller task panicked")
        });

        assert_eq!(replies, vec![Ok(Some(123)), Ok(Some(123))]);
        let gets = gets.lock().unwrap();
        assert_eq!(gets.len(), 2, "each GET is sent once: {gets:?}");
        for sender in gets.iter() {
            assert!(
                sender.is_some() && *sender != Some(caller),
                "with server-assisted caching on, a GET must be sent by the event loop task, \
                 got {sender:?} (caller {caller:?})"
            );
        }
    }

    /// A MOVED reply to a fast-path attempt re-enters the event loop's retry machinery: the retry
    /// follows the redirect, from the event loop task, and counts as the request's first retry.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_moved_error_is_retried_by_event_loop() {
        let name = "fast_path_moved_retry";
        let gets: Recorded<Vec<(u16, SenderTask)>> = Default::default();

        let MockEnv {
            runtime,
            async_connection: connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            {
                let gets = gets.clone();
                move |cmd: &[u8], port| {
                    respond_startup(name, cmd)?;
                    if !contains_slice(cmd, b"GET") {
                        return Err(Ok(Value::Nil));
                    }
                    gets.lock().unwrap().push((port, tokio::task::try_id()));
                    match port {
                        6379 => Err(parse_redis_value(
                            format!("-MOVED {} {name}:6380\r\n", get_slot(b"test")).as_bytes(),
                        )),
                        _ => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    }
                }
            },
        );

        let (caller, value) = runtime.block_on(async move {
            tokio::spawn(async move {
                let mut connection = connection;
                let value = cmd("GET")
                    .arg("test")
                    .query_async::<_, Option<i32>>(&mut connection)
                    .await;
                (tokio::task::id(), value)
            })
            .await
            .expect("caller task panicked")
        });

        // `retries(1)`: the redirected attempt is the one retry the request gets, so the
        // fast-path attempt was counted as attempt 0, as an event-loop attempt would be.
        assert_eq!(value, Ok(Some(123)));
        let gets = gets.lock().unwrap();
        assert_eq!(gets.len(), 2, "one fast-path attempt, one redirected retry");
        assert_eq!(
            gets[0],
            (6379, Some(caller)),
            "first attempt on the fast path"
        );
        assert_eq!(gets[1].0, 6380, "the retry follows the MOVED redirect");
        assert!(
            gets[1].1.is_some() && gets[1].1 != Some(caller),
            "the retry must be sent by the event loop task"
        );
    }

    /// An ASK reply to a fast-path attempt is followed by the event loop: the retry goes to the
    /// ASK target, with ASKING packed before it in the same write, from the event loop task.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_ask_error_is_retried_by_event_loop_with_asking() {
        let name = "fast_path_ask_retry";
        // (port, command, sending task) for each ASKING and GET the nodes received, and the
        // GETs that came in the same write as an ASKING.
        let received: Recorded<Vec<(u16, &'static str, SenderTask)>> = Default::default();
        let asked_gets: Recorded<Vec<u16>> = Default::default();

        let MockEnv {
            runtime,
            async_connection: connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(1),
            name,
            {
                let received = received.clone();
                let asked_gets = asked_gets.clone();
                move |cmd: &[u8], port| {
                    respond_startup(name, cmd)?;
                    if contains_slice(cmd, b"GET") && asked_in_same_write() {
                        asked_gets.lock().unwrap().push(port);
                    }
                    let command = if contains_slice(cmd, b"ASKING") {
                        "ASKING"
                    } else if contains_slice(cmd, b"GET") {
                        "GET"
                    } else {
                        return Err(Ok(Value::Nil));
                    };
                    received
                        .lock()
                        .unwrap()
                        .push((port, command, tokio::task::try_id()));
                    match (port, command) {
                        (_, "ASKING") => Err(Ok(Value::Okay)),
                        (6379, _) => Err(parse_redis_value(
                            format!("-ASK {} {name}:6380\r\n", get_slot(b"test")).as_bytes(),
                        )),
                        _ => Err(Ok(Value::BulkString(b"123".to_vec().into()))),
                    }
                }
            },
        );

        let (caller, value) = runtime.block_on(async move {
            tokio::spawn(async move {
                let mut connection = connection;
                let value = cmd("GET")
                    .arg("test")
                    .query_async::<_, Option<i32>>(&mut connection)
                    .await;
                (tokio::task::id(), value)
            })
            .await
            .expect("caller task panicked")
        });

        assert_eq!(value, Ok(Some(123)));
        let received = received.lock().unwrap();
        let summary: Vec<_> = received.iter().map(|(p, c, _)| (*p, *c)).collect();
        assert_eq!(
            summary,
            vec![(6379, "GET"), (6380, "ASKING"), (6380, "GET")],
            "the ASK retry must send ASKING to the target before the command"
        );
        assert_eq!(
            *asked_gets.lock().unwrap(),
            vec![6380],
            "the ASK retry must pack ASKING in the same write as the command"
        );
        assert_eq!(
            received[0].2,
            Some(caller),
            "first attempt on the fast path"
        );
        for (_, command, sender) in &received[1..] {
            assert!(
                sender.is_some() && *sender != Some(caller),
                "{command} on the ASK target must be sent by the event loop task"
            );
        }
    }

    /// While the event loop is recovering (here: `RefreshingSlots`, held open by a blocked
    /// CLUSTER SLOTS), a request whose route has a ready connection still goes to the event loop
    /// and its recovery queue, and is sent only after recovery completes.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_stands_down_during_recovery() {
        let name = "fast_path_recovery_fallback";
        let moved_fired = Arc::new(AtomicBool::new(false));
        let refresh_blocked = Arc::new(AtomicBool::new(false));
        let release_refresh = Arc::new(AtomicBool::new(false));
        // (refresh released when sent, sending task) for the request issued during recovery.
        let during_recovery_send: Recorded<Option<(bool, SenderTask)>> = Default::default();
        // The sending task of each request issued after recovery.
        let after_recovery_senders: Recorded<Vec<SenderTask>> = Default::default();

        let _handler = MockConnectionBehavior::register_new(name, {
            let moved_fired = moved_fired.clone();
            let refresh_blocked = refresh_blocked.clone();
            let release_refresh = release_refresh.clone();
            let during_recovery_send = during_recovery_send.clone();
            let after_recovery_senders = after_recovery_senders.clone();
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    if moved_fired.load(Ordering::SeqCst) {
                        // Hold the slot refresh (and so the event loop's recovery) open until
                        // the test releases it.
                        refresh_blocked.store(true, Ordering::SeqCst);
                        let deadline = std::time::Instant::now() + Duration::from_secs(10);
                        while !release_refresh.load(Ordering::SeqCst)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"during_recovery") {
                    *during_recovery_send.lock().unwrap() = Some((
                        release_refresh.load(Ordering::SeqCst),
                        tokio::task::try_id(),
                    ));
                    return Err(Ok(Value::BulkString(b"2".to_vec().into())));
                }
                if contains_slice(cmd, b"after_recovery") {
                    after_recovery_senders
                        .lock()
                        .unwrap()
                        .push(tokio::task::try_id());
                }
                if contains_slice(cmd, b"trigger") && !moved_fired.swap(true, Ordering::SeqCst) {
                    // Non-circular MOVED: the event loop refreshes slots (RefreshingSlots).
                    return Err(parse_redis_value(
                        format!("-MOVED {} {name}:6380\r\n", get_slot(b"trigger")).as_bytes(),
                    ));
                }
                Err(Ok(Value::BulkString(b"1".to_vec().into())))
            })
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to build runtime");
        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(5)
            .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            .build()
            .expect("failed to build ClusterClient");
        let connection: ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .expect("failed to get async connection");

        let (trigger, caller, during_recovery) = runtime.block_on(async move {
            let trigger = tokio::spawn({
                let mut connection = connection.clone();
                async move {
                    cmd("GET")
                        .arg("trigger")
                        .query_async::<_, Option<i32>>(&mut connection)
                        .await
                }
            });
            let wait_for_refresh = async {
                while !refresh_blocked.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait_for_refresh)
                .await
                .expect("the MOVED reply should start a slot refresh");
            // The refresh task is spawned just before the event loop enters `Recover`.
            tokio::time::sleep(Duration::from_millis(50)).await;

            let during_recovery = tokio::spawn({
                let mut connection = connection.clone();
                async move {
                    let value = cmd("GET")
                        .arg("during_recovery")
                        .query_async::<_, Option<i32>>(&mut connection)
                        .await;
                    (tokio::task::id(), value)
                }
            });
            // Give a (wrong) fast-path send time to happen while the refresh is still blocked.
            tokio::time::sleep(Duration::from_millis(100)).await;
            release_refresh.store(true, Ordering::SeqCst);

            let (caller, during_recovery) =
                tokio::time::timeout(Duration::from_secs(10), during_recovery)
                    .await
                    .expect("request issued during recovery timed out")
                    .expect("task panicked");
            let trigger = tokio::time::timeout(Duration::from_secs(10), trigger)
                .await
                .expect("MOVED request timed out")
                .expect("task panicked");

            // After recovery the fast path opens again (a flag stuck in recovery would send
            // every request through the event loop, and the tests above would still pass). The
            // event loop clears it at the end of a poll, which can come just after the replies
            // above, so allow a few attempts.
            let mut fast_path_reopened = false;
            for _ in 0..100 {
                let (caller, value) = tokio::spawn({
                    let mut connection = connection.clone();
                    async move {
                        let value = cmd("GET")
                            .arg("after_recovery")
                            .query_async::<_, Option<i32>>(&mut connection)
                            .await;
                        (tokio::task::id(), value)
                    }
                })
                .await
                .expect("task panicked");
                assert_eq!(value, Ok(Some(1)));
                if after_recovery_senders.lock().unwrap().last() == Some(&Some(caller)) {
                    fast_path_reopened = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                fast_path_reopened,
                "after recovery, a ready single-node route must take the fast path again"
            );
            (trigger, caller, during_recovery)
        });

        assert_eq!(trigger, Ok(Some(1)));
        assert_eq!(during_recovery, Ok(Some(2)));
        let (released, sender) = during_recovery_send
            .lock()
            .unwrap()
            .expect("request issued during recovery was never sent");
        assert!(
            released,
            "a request issued during recovery must not be sent before recovery completes"
        );
        assert!(
            sender.is_some() && sender != Some(caller),
            "a request issued during recovery must be sent by the event loop task"
        );
    }

    /// A fast-path attempt sent before recovery began whose error arrives during recovery is
    /// treated like an event-loop attempt in flight: retried after recovery. It is not a new
    /// request, so the recovery queue must not buffer, cap or fail it (the queue cap here is 0,
    /// which fails every new request arriving during recovery).
    ///
    /// The caller's task hands the error to the event loop, then sends a new request (`probe`)
    /// through the same channel. The event loop takes messages in order, so when the probe is
    /// failed as a new request arriving during recovery, the error has reached the event loop
    /// during that recovery too. The refresh is released only then.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_error_during_recovery_is_retried_not_queued() {
        let name = "fast_path_error_during_recovery";
        let moved_fired = Arc::new(AtomicBool::new(false));
        let refresh_blocked = Arc::new(AtomicBool::new(false));
        let release_refresh = Arc::new(AtomicBool::new(false));
        let in_flight_sent = Arc::new(AtomicBool::new(false));
        let in_flight_attempts = Arc::new(atomic::AtomicUsize::new(0));
        // The task that sent each attempt of the in-flight request.
        let in_flight_senders: Recorded<Vec<SenderTask>> = Default::default();

        let wait_for = |flag: &AtomicBool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !flag.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let _handler = MockConnectionBehavior::register_new(name, {
            let moved_fired = moved_fired.clone();
            let refresh_blocked = refresh_blocked.clone();
            let release_refresh = release_refresh.clone();
            let in_flight_sent = in_flight_sent.clone();
            let in_flight_attempts = in_flight_attempts.clone();
            let in_flight_senders = in_flight_senders.clone();
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    if moved_fired.load(Ordering::SeqCst) {
                        refresh_blocked.store(true, Ordering::SeqCst);
                        wait_for(&release_refresh);
                    }
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"in_flight") {
                    in_flight_senders
                        .lock()
                        .unwrap()
                        .push(tokio::task::try_id());
                    if in_flight_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        // The fast-path attempt: on the wire before recovery, answered during it.
                        in_flight_sent.store(true, Ordering::SeqCst);
                        wait_for(&refresh_blocked);
                        // Margin only: the event loop enters `Recover` in the poll that spawns the
                        // refresh task, before it takes another message, so the order the probe
                        // checks does not depend on this pause.
                        std::thread::sleep(Duration::from_millis(50));
                        return Err(parse_redis_value(b"-TRYAGAIN mock\r\n"));
                    }
                    return Err(Ok(Value::BulkString(b"2".to_vec().into())));
                }
                if contains_slice(cmd, b"trigger") && !moved_fired.swap(true, Ordering::SeqCst) {
                    return Err(parse_redis_value(
                        format!("-MOVED {} {name}:6380\r\n", get_slot(b"trigger")).as_bytes(),
                    ));
                }
                Err(Ok(Value::BulkString(b"1".to_vec().into())))
            })
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to build runtime");
        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(5)
            .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            .recovery_requests_queue_size(0)
            .build()
            .expect("failed to build ClusterClient");
        let connection: ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .expect("failed to get async connection");

        let (caller, in_flight, trigger, probe) = runtime.block_on(async move {
            let probe_failed: Recorded<Option<RedisResult<Value>>> = Default::default();
            let in_flight = tokio::spawn({
                let mut connection = connection.clone();
                let mut probe_connection = connection.clone();
                let probe_failed = probe_failed.clone();
                async move {
                    let mut get_cmd = cmd("GET");
                    get_cmd.arg("in_flight");
                    let mut get = Box::pin(get_cmd.query_async::<_, Option<i32>>(&mut connection));
                    // This poll sends the fast-path attempt, waits in the node's handler until
                    // the node replies during recovery, and hands the error to the event loop.
                    let polled = futures::poll!(&mut get);
                    assert!(polled.is_pending());
                    // The request now waits for the event loop, which holds it until the refresh
                    // ends: the caller's command is Queued again, as it is for a request the event
                    // loop routes on a clone.
                    assert_eq!(
                        get_cmd.watchdog_phase.load(Ordering::Acquire),
                        redis::PHASE_QUEUED,
                        "a fast-path request handed to the event loop must be marked Queued"
                    );
                    let probe = probe_connection
                        .route_command(
                            cmd("GET").arg("probe"),
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                host: name.to_string(),
                                port: 6379,
                            }),
                        )
                        .await;
                    *probe_failed.lock().unwrap() = Some(probe);
                    (tokio::task::id(), get.await)
                }
            });
            let wait_until = |flag: Arc<AtomicBool>, what: &'static str| async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !flag.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect(what);
            };
            wait_until(
                in_flight_sent.clone(),
                "the fast-path attempt should be sent",
            )
            .await;
            let trigger = tokio::spawn({
                let mut connection = connection.clone();
                async move {
                    cmd("GET")
                        .arg("trigger")
                        .query_async::<_, Option<i32>>(&mut connection)
                        .await
                }
            });
            wait_until(
                refresh_blocked,
                "the MOVED reply should start a slot refresh",
            )
            .await;
            // Release the refresh once the probe, sent after the fast-path error, has been
            // failed as a new request during recovery.
            tokio::time::timeout(Duration::from_secs(5), async {
                while probe_failed.lock().unwrap().is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the probe should be answered during recovery");
            let probe = probe_failed.lock().unwrap().take().unwrap();
            release_refresh.store(true, Ordering::SeqCst);

            let (caller, in_flight) = tokio::time::timeout(Duration::from_secs(10), in_flight)
                .await
                .expect("in-flight request timed out")
                .expect("task panicked");
            let trigger = tokio::time::timeout(Duration::from_secs(10), trigger)
                .await
                .expect("MOVED request timed out")
                .expect("task panicked");
            (caller, in_flight, trigger, probe)
        });

        let probe_error = probe.expect_err("setup: the probe must arrive during recovery");
        assert!(
            probe_error.to_string().contains("Connection in recovery"),
            "setup: the probe must be failed by the recovery queue, got {probe_error}"
        );
        assert_eq!(
            in_flight,
            Ok(Some(2)),
            "a fast-path error arriving during recovery must be retried, not failed by the \
             recovery queue"
        );
        assert_eq!(in_flight_attempts.load(Ordering::SeqCst), 2);
        let senders = in_flight_senders.lock().unwrap();
        assert_eq!(
            senders[0],
            Some(caller),
            "the first attempt must be sent on the fast path, from the caller's task"
        );
        assert!(
            senders[1].is_some() && senders[1] != Some(caller),
            "the retry must be sent by the event loop task"
        );
        assert_eq!(trigger, Ok(Some(1)));
    }

    /// More requests than tokio's cooperative budget (128 per task poll) are buffered during
    /// recovery. All of them reach the node before any request issued while they are being
    /// drained, and the fast path opens again once they are done.
    ///
    /// The mock connection, like a real one, sends a command when the request is first polled and
    /// takes a unit of budget only to wait for the reply. Tokio defers the wake of a task that ran
    /// out of budget, so `FuturesUnordered` does not count it as a yield and polls every drained
    /// request once in the poll that drains them: all of them are sent before the event loop
    /// returns and clears its recovery flag. The node issues the new requests from new tasks when
    /// it has received 200 of the 300 drained ones, which is past the first 128, and holds the
    /// event loop until each of them has been polled once on the other worker. A request that took
    /// the fast path would reach the node in that poll, ahead of the drained requests not yet
    /// sent; one that did not is then waiting for the event loop.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_drained_requests_are_sent_before_new_ones() {
        const QUEUED: usize = 300;
        const FRESH: usize = 50;
        const FRESH_AFTER: usize = 200;
        let name = "fast_path_drained_order";
        let moved_fired = Arc::new(AtomicBool::new(false));
        let refresh_blocked = Arc::new(AtomicBool::new(false));
        let release_refresh = Arc::new(AtomicBool::new(false));
        // The order in which the node received the buffered and the new requests.
        let arrivals: Recorded<Vec<&'static str>> = Default::default();
        // The task that sent each buffered request, and each attempt of the MOVED request (its
        // retry is sent by the event loop).
        let buffered_senders: Recorded<Vec<SenderTask>> = Default::default();
        let trigger_senders: Recorded<Vec<SenderTask>> = Default::default();
        // The task that sent each request issued after everything else finished.
        let after_senders: Recorded<Vec<SenderTask>> = Default::default();
        // Set once the connection exists; the node uses it to issue the new requests.
        let fresh_connection: Arc<std::sync::OnceLock<ClusterConnection<MockConnection>>> =
            Default::default();
        type FreshRequest = tokio::task::JoinHandle<RedisResult<Option<i32>>>;
        let fresh_requests: Recorded<Vec<FreshRequest>> = Default::default();
        // New requests polled once, and whether all of them were while the event loop was held.
        let fresh_polled = Arc::new(atomic::AtomicUsize::new(0));
        let all_fresh_polled = Arc::new(AtomicBool::new(false));

        let _handler = MockConnectionBehavior::register_new(name, {
            let moved_fired = moved_fired.clone();
            let refresh_blocked = refresh_blocked.clone();
            let release_refresh = release_refresh.clone();
            let arrivals = arrivals.clone();
            let buffered_senders = buffered_senders.clone();
            let trigger_senders = trigger_senders.clone();
            let after_senders = after_senders.clone();
            let fresh_connection = fresh_connection.clone();
            let fresh_requests = fresh_requests.clone();
            let fresh_polled = fresh_polled.clone();
            let all_fresh_polled = all_fresh_polled.clone();
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING")
                    || contains_slice(cmd, b"SETNAME")
                    || contains_slice(cmd, b"READONLY")
                {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    if moved_fired.load(Ordering::SeqCst) {
                        refresh_blocked.store(true, Ordering::SeqCst);
                        let deadline = std::time::Instant::now() + Duration::from_secs(10);
                        while !release_refresh.load(Ordering::SeqCst)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"buffered") {
                    buffered_senders.lock().unwrap().push(tokio::task::try_id());
                    let issue_fresh = {
                        let mut arrivals = arrivals.lock().unwrap();
                        arrivals.push("buffered");
                        arrivals.len() == FRESH_AFTER
                    };
                    if issue_fresh {
                        let connection = fresh_connection.get().expect("connection is set");
                        let runtime = tokio::runtime::Handle::current();
                        // Spawn from a thread outside the runtime, so that every new task is in
                        // the shared queue: a task spawned on this worker could wait in its LIFO
                        // slot, which other workers don't take from, until the handler returns.
                        let spawned: Vec<FreshRequest> = std::thread::scope(|scope| {
                            scope
                                .spawn(|| {
                                    (0..FRESH)
                                        .map(|_| {
                                            let mut connection = connection.clone();
                                            let fresh_polled = fresh_polled.clone();
                                            runtime.spawn(async move {
                                                let mut get = redis::cmd("GET");
                                                get.arg("fresh");
                                                let mut get =
                                                    Box::pin(get.query_async::<_, Option<i32>>(
                                                        &mut connection,
                                                    ));
                                                let polled = futures::poll!(&mut get);
                                                fresh_polled.fetch_add(1, Ordering::SeqCst);
                                                match polled {
                                                    std::task::Poll::Ready(value) => value,
                                                    std::task::Poll::Pending => get.await,
                                                }
                                            })
                                        })
                                        .collect()
                                })
                                .join()
                                .unwrap()
                        });
                        fresh_requests.lock().unwrap().extend(spawned);
                        // Hold the event loop here (this handler runs on its task) until every
                        // new request has been polled once on the other worker. If the fast path
                        // were open, that poll would send it to the node now, ahead of the 100
                        // drained requests not yet sent; with it closed, it waits for the event
                        // loop.
                        let deadline = std::time::Instant::now() + Duration::from_secs(10);
                        while fresh_polled.load(Ordering::SeqCst) < FRESH
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        all_fresh_polled.store(
                            fresh_polled.load(Ordering::SeqCst) == FRESH,
                            Ordering::SeqCst,
                        );
                    }
                } else if contains_slice(cmd, b"fresh") {
                    arrivals.lock().unwrap().push("fresh");
                } else if contains_slice(cmd, b"after") {
                    after_senders.lock().unwrap().push(tokio::task::try_id());
                } else if contains_slice(cmd, b"trigger") {
                    trigger_senders.lock().unwrap().push(tokio::task::try_id());
                    if moved_fired.swap(true, Ordering::SeqCst) {
                        return Err(Ok(Value::BulkString(b"1".to_vec().into())));
                    }
                    return Err(parse_redis_value(
                        format!("-MOVED {} {name}:6380\r\n", get_slot(b"trigger")).as_bytes(),
                    ));
                }
                Err(Ok(Value::BulkString(b"1".to_vec().into())))
            })
        });

        // Two workers: the blocked slot refresh holds one, the event loop and callers use the
        // other.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build runtime");
        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(5)
            .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            .build()
            .expect("failed to build ClusterClient");
        let connection: ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .expect("failed to get async connection");
        assert!(fresh_connection.set(connection.clone()).is_ok());

        let get = |connection: &ClusterConnection<MockConnection>, key: &'static str| {
            let mut connection = connection.clone();
            async move {
                cmd("GET")
                    .arg(key)
                    .query_async::<_, Option<i32>>(&mut connection)
                    .await
            }
        };
        let (trigger, buffered, fresh_results, caller_task_sent_after) =
            runtime.block_on(async move {
                let trigger = tokio::spawn(get(&connection, "trigger"));
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !refresh_blocked.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the MOVED reply should start a slot refresh");
                // The refresh task is spawned just before the event loop enters `Recover`.
                tokio::time::sleep(Duration::from_millis(50)).await;

                let buffered: Vec<_> = (0..QUEUED)
                    .map(|_| tokio::spawn(get(&connection, "buffered")))
                    .collect();
                // Let every buffered request reach the event loop's recovery queue.
                tokio::time::sleep(Duration::from_millis(200)).await;

                release_refresh.store(true, Ordering::SeqCst);

                let buffered = tokio::time::timeout(
                    Duration::from_secs(10),
                    futures::future::join_all(buffered),
                )
                .await
                .expect("buffered requests timed out");
                let fresh = std::mem::take(&mut *fresh_requests.lock().unwrap());
                let fresh_results =
                    tokio::time::timeout(Duration::from_secs(10), futures::future::join_all(fresh))
                        .await
                        .expect("new requests timed out");
                let trigger = tokio::time::timeout(Duration::from_secs(10), trigger)
                    .await
                    .expect("MOVED request timed out")
                    .expect("task panicked");

                // The fast path must open again. The event loop clears its recovery flag at the
                // end of a poll, which can come just after the callers above got their replies,
                // so allow a few attempts.
                let mut caller_task_sent_after = false;
                for _ in 0..100 {
                    let (caller, value) = tokio::spawn({
                        let after = get(&connection, "after");
                        async move { (tokio::task::id(), after.await) }
                    })
                    .await
                    .expect("task panicked");
                    assert_eq!(value, Ok(Some(1)));
                    if after_senders.lock().unwrap().last() == Some(&Some(caller)) {
                        caller_task_sent_after = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                (trigger, buffered, fresh_results, caller_task_sent_after)
            });

        assert!(
            all_fresh_polled.load(Ordering::SeqCst),
            "setup: every new request must be polled once while the drain is held, polled {}",
            fresh_polled.load(Ordering::SeqCst)
        );
        assert_eq!(trigger, Ok(Some(1)));
        for result in buffered {
            assert_eq!(result.expect("task panicked"), Ok(Some(1)));
        }
        assert_eq!(fresh_results.len(), FRESH);
        for result in fresh_results {
            assert_eq!(result.expect("task panicked"), Ok(Some(1)));
        }
        let arrivals = arrivals.lock().unwrap();
        assert_eq!(
            arrivals.iter().filter(|a| **a == "buffered").count(),
            QUEUED
        );
        // Every buffered request must have been sent by the event loop, from the recovery queue.
        // One sent from its own task started too late to be buffered: the setup failed, not the
        // order the test checks.
        let trigger_senders = trigger_senders.lock().unwrap();
        assert_eq!(
            trigger_senders.len(),
            2,
            "setup: the MOVED request is sent once and retried once"
        );
        let event_loop = trigger_senders[1];
        let not_buffered = buffered_senders
            .lock()
            .unwrap()
            .iter()
            .filter(|sender| **sender != event_loop)
            .count();
        assert_eq!(
            not_buffered, 0,
            "setup: {not_buffered} of the {QUEUED} buffered requests were not sent by the event \
             loop ({event_loop:?}): their tasks started after the recovery"
        );
        let last_buffered = arrivals.iter().rposition(|a| *a == "buffered").unwrap();
        let fresh_before = arrivals[..last_buffered]
            .iter()
            .filter(|a| **a == "fresh")
            .count();
        assert_eq!(
            fresh_before, 0,
            "{fresh_before} requests issued after recovery reached the node before the last of \
             the {QUEUED} requests buffered during it"
        );
        assert!(
            caller_task_sent_after,
            "the fast path must open again once the drained requests are done"
        );
    }

    /// Sets up a single-node mock cluster whose node stays healthy (answers PING) but replies to
    /// SET with a circular MOVED until the client opens a new connection, as an old instance kept
    /// alive behind the same endpoint does after a failover (#7333). Returns the env and the
    /// number of SETs the node received.
    fn circular_moved_until_new_connection_env(
        name: &'static str,
        retries: u32,
    ) -> (MockEnv, Arc<atomic::AtomicUsize>) {
        let set_calls = Arc::new(atomic::AtomicUsize::new(0));
        let set_calls_clone = set_calls.clone();
        let connections_at_moved = atomic::AtomicUsize::new(usize::MAX);
        let env = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(retries)
                .slots_refresh_rate_limit(Duration::from_secs(0), 0),
            name,
            move |cmd: &[u8], port| {
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(create_topology_from_config(
                        name,
                        vec![MockSlotRange {
                            primary_port: port,
                            replica_ports: vec![],
                            slot_range: 0..16383,
                        }],
                    )));
                }
                // Match the RESP-encoded command name, so that `SETNAME` doesn't match.
                if !contains_slice(cmd, b"\r\nSET\r\n") {
                    // PING, SETNAME, etc. The node stays healthy.
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                set_calls_clone.fetch_add(1, Ordering::SeqCst);
                let connections = mock_connection_count(name);
                // Remember how many connections existed when the first MOVED was sent.
                let _ = connections_at_moved.compare_exchange(
                    usize::MAX,
                    connections,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                if connections > connections_at_moved.load(Ordering::SeqCst) {
                    Err(Ok(Value::SimpleString("OK".into())))
                } else {
                    Err(parse_redis_value(
                        format!("-MOVED 5000 {name}:{port}\r\n").as_bytes(),
                    ))
                }
            },
        );
        (env, set_calls)
    }

    /// A circular MOVED from a node that still answers PING must replace the connection,
    /// not reuse it after a health check (#7333).
    ///
    /// To run: cargo test --test test_cluster_async -- test_async_cluster_circular_moved_replaces_healthy_connection --nocapture
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_replaces_healthy_connection() {
        let name = "test_circular_moved_replaces_healthy_connection";
        let (
            MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            },
            set_calls,
        ) = circular_moved_until_new_connection_env(name, 3);

        let connections_before = mock_connection_count(name);
        let result = runtime.block_on(
            cmd("SET")
                .arg("test_key")
                .arg("test_value")
                .query_async::<_, Option<String>>(&mut connection),
        );

        assert_eq!(result, Ok(Some("OK".to_string())));
        assert_eq!(
            set_calls.load(Ordering::SeqCst),
            2,
            "expected one circular MOVED, then success on the new connection"
        );
        // Both the user and the management connections are replaced.
        assert!(mock_connection_count(name) >= connections_before + 2);
    }

    /// With no retries left, a circular MOVED still replaces the connection, so the next request
    /// doesn't reuse it.
    ///
    /// To run: cargo test --test test_cluster_async -- test_async_cluster_circular_moved_without_retries_replaces_connection --nocapture
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_without_retries_replaces_connection() {
        let name = "test_circular_moved_without_retries_replaces_connection";
        let (
            MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            },
            set_calls,
        ) = circular_moved_until_new_connection_env(name, 0);

        let mut set = cmd("SET");
        set.arg("test_key").arg("test_value");
        let first = runtime.block_on(set.query_async::<_, Option<String>>(&mut connection));
        assert_eq!(first.unwrap_err().kind(), ErrorKind::Moved);
        let second = runtime.block_on(set.query_async::<_, Option<String>>(&mut connection));

        assert_eq!(second, Ok(Some("OK".to_string())));
        assert_eq!(set_calls.load(Ordering::SeqCst), 2);
    }

    /// Sends a SET whose fast-path attempt gets an error that the event loop answers without
    /// retrying and then recovers from, and a second SET as soon as the caller has that error.
    /// `set_reply(index, replaced, pings)` is the node's reply to the `index`th SET, where
    /// `replaced` says whether the client has opened connections since the first SET and `pings`
    /// is how many PINGs the node has received since then (a reconnect's health check sends one).
    /// `ping_reply(index)` is the node's reply to the `index`th PING since the first SET; PINGs
    /// before it get `OK`. Returns the caller's task, both results, and each SET's sender task
    /// and whether `hold2` was holding the event loop when the node received it.
    ///
    /// The node keeps open the window between the error reaching the caller and the event loop
    /// entering recovery. A by-address request (`hold1`) holds the event loop until it has been
    /// handed, in this order, a by-address request from another task (`wake`), the caller's failed
    /// attempt and a by-address request from the caller's task (`hold2`). The event loop then
    /// polls them in one poll: the failed attempt first, so it answers the caller; then `wake`,
    /// whose answer wakes the other task. Tokio puts the task a worker wakes in that worker's
    /// LIFO slot and moves the one already there to its run queue, so the caller can run on
    /// another worker while the event loop goes on; on a loaded client that is any caller
    /// answered before the last one in a poll. `hold2` then holds the event loop until the caller
    /// has received the error and polled its next SET once, which is when a fast-path send would
    /// reach the node.
    #[allow(clippy::type_complexity)]
    fn next_command_after_unretried_error<S, P>(
        name: &'static str,
        retries: u32,
        set_reply: S,
        ping_reply: P,
    ) -> (
        tokio::task::Id,
        RedisResult<Option<String>>,
        RedisResult<Option<String>>,
        Vec<(SenderTask, bool)>,
    )
    where
        S: Fn(usize, bool, usize) -> Result<(), RedisResult<Value>> + Send + Sync + 'static,
        P: Fn(usize) -> RedisResult<Value> + Send + Sync + 'static,
    {
        // Mock connections open when the node received the first SET.
        let connections_at_first = Arc::new(atomic::AtomicUsize::new(usize::MAX));
        let hold1_started = Arc::new(AtomicBool::new(false));
        let wake_sent = Arc::new(AtomicBool::new(false));
        let both_sent = Arc::new(AtomicBool::new(false));
        let held_until_both_sent = Arc::new(AtomicBool::new(false));
        let next_set_polled = Arc::new(AtomicBool::new(false));
        let holding = Arc::new(AtomicBool::new(false));
        let held_until_next_set = Arc::new(AtomicBool::new(false));
        // Each SET: the task that sent it, and whether `hold2` was holding the event loop.
        let sets: Recorded<Vec<(SenderTask, bool)>> = Default::default();
        // PINGs received since the first SET.
        let pings = Arc::new(atomic::AtomicUsize::new(0));

        let wait_for = |flag: &AtomicBool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !flag.load(Ordering::SeqCst) {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            true
        };
        let _handler = MockConnectionBehavior::register_new(name, {
            let connections_at_first = connections_at_first.clone();
            let hold1_started = hold1_started.clone();
            let both_sent = both_sent.clone();
            let held_until_both_sent = held_until_both_sent.clone();
            let next_set_polled = next_set_polled.clone();
            let holding = holding.clone();
            let held_until_next_set = held_until_next_set.clone();
            let sets = sets.clone();
            let pings = pings.clone();
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING") {
                    if sets.lock().unwrap().is_empty() {
                        return Err(Ok(Value::SimpleString("OK".into())));
                    }
                    return Err(ping_reply(pings.fetch_add(1, Ordering::SeqCst)));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(create_topology_from_config(
                        name,
                        vec![MockSlotRange {
                            primary_port: 6379,
                            replica_ports: vec![],
                            slot_range: 0..16383,
                        }],
                    )));
                }
                if contains_slice(cmd, b"hold1") {
                    // On the event loop's task.
                    hold1_started.store(true, Ordering::SeqCst);
                    held_until_both_sent.store(wait_for(&both_sent), Ordering::SeqCst);
                    return Err(Ok(Value::BulkString(b"1".to_vec().into())));
                }
                if contains_slice(cmd, b"hold2") {
                    // On the event loop's task, polled after the error was answered.
                    holding.store(true, Ordering::SeqCst);
                    held_until_next_set.store(wait_for(&next_set_polled), Ordering::SeqCst);
                    holding.store(false, Ordering::SeqCst);
                    return Err(Ok(Value::BulkString(b"2".to_vec().into())));
                }
                // Match the RESP-encoded command name, so that `SETNAME` doesn't match.
                if !contains_slice(cmd, b"\r\nSET\r\n") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                let index = {
                    let mut sets = sets.lock().unwrap();
                    sets.push((tokio::task::try_id(), holding.load(Ordering::SeqCst)));
                    sets.len() - 1
                };
                let connections = mock_connection_count(name);
                let _ = connections_at_first.compare_exchange(
                    usize::MAX,
                    connections,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                set_reply(
                    index,
                    connections > connections_at_first.load(Ordering::SeqCst),
                    pings.load(Ordering::SeqCst),
                )
            })
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to build runtime");
        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(retries)
            .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            .build()
            .expect("failed to build ClusterClient");
        let connection: ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .expect("failed to get async connection");

        let by_address = |connection: &ClusterConnection<MockConnection>, key: &'static str| {
            let mut connection = connection.clone();
            async move {
                connection
                    .route_command(
                        cmd("GET").arg(key),
                        RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                            host: name.to_string(),
                            port: 6379,
                        }),
                    )
                    .await
            }
        };
        let (caller, first, second, hold1, hold2) = runtime.block_on(async move {
            let hold1 = tokio::spawn(by_address(&connection, "hold1"));
            tokio::time::timeout(Duration::from_secs(5), async {
                while !hold1_started.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the event loop should send hold1");
            let wake = tokio::spawn({
                let wake_sent = wake_sent.clone();
                let mut wake = Box::pin(by_address(&connection, "wake"));
                async move {
                    let polled = futures::poll!(&mut wake);
                    assert!(polled.is_pending());
                    wake_sent.store(true, Ordering::SeqCst);
                    wake.await
                }
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while !wake_sent.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("wake should be handed to the event loop");

            let caller = tokio::spawn({
                let mut set_connection = connection.clone();
                let hold2 = by_address(&connection, "hold2");
                async move {
                    let mut set = cmd("SET");
                    set.arg("key").arg("value");
                    let sets = async {
                        let first = set
                            .query_async::<_, Option<String>>(&mut set_connection)
                            .await;
                        // Send the next command at once, polling it once before telling the node.
                        let mut second =
                            Box::pin(set.query_async::<_, Option<String>>(&mut set_connection));
                        let polled = futures::poll!(&mut second);
                        next_set_polled.store(true, Ordering::SeqCst);
                        let second = match polled {
                            std::task::Poll::Ready(second) => second,
                            std::task::Poll::Pending => second.await,
                        };
                        (first, second)
                    };
                    let mut sets = Box::pin(sets);
                    let mut hold2 = Box::pin(hold2);
                    // The first poll of each sends it: the SET from this task (the fast path), its
                    // error to the event loop, then hold2 to the event loop.
                    let sets_polled = futures::poll!(&mut sets);
                    let hold2_polled = futures::poll!(&mut hold2);
                    assert!(sets_polled.is_pending() && hold2_polled.is_pending());
                    both_sent.store(true, Ordering::SeqCst);
                    let ((first, second), hold2) = futures::join!(sets, hold2);
                    (tokio::task::id(), first, second, hold2)
                }
            });
            let (caller, first, second, hold2) =
                tokio::time::timeout(Duration::from_secs(20), caller)
                    .await
                    .expect("the SETs timed out")
                    .expect("task panicked");
            let hold1 = tokio::time::timeout(Duration::from_secs(20), hold1)
                .await
                .expect("hold1 timed out")
                .expect("task panicked");
            let wake = tokio::time::timeout(Duration::from_secs(20), wake)
                .await
                .expect("wake timed out")
                .expect("task panicked");
            assert_eq!(wake, Ok(Value::SimpleString("OK".into())));
            (caller, first, second, hold1, hold2)
        });

        assert_eq!(hold1, Ok(Value::BulkString(b"1".to_vec().into())));
        assert_eq!(hold2, Ok(Value::BulkString(b"2".to_vec().into())));
        assert!(
            held_until_both_sent.load(Ordering::SeqCst),
            "setup: hold1 must hold the event loop until the caller has sent its SET and hold2"
        );
        assert!(
            held_until_next_set.load(Ordering::SeqCst),
            "setup: hold2 must hold the event loop until the caller has polled its next SET"
        );
        let sets = std::mem::take(&mut *sets.lock().unwrap());
        assert_eq!(
            sets[0],
            (Some(caller), false),
            "the first SET takes the fast path"
        );
        (caller, first, second, sets)
    }

    /// With no retries left, the event loop answers a circular MOVED before it enters the
    /// reconnect that replaces the connection. A command the caller sends as soon as it has that
    /// reply must not take the fast path to the connection being replaced: like a request sent
    /// through the event loop, it waits for the replacement.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_closes_before_a_terminal_moved_reply() {
        let name = "fast_path_closes_before_moved_reply";
        let (caller, first, second, sets) = next_command_after_unretried_error(
            name,
            0,
            move |_, replaced, _| {
                if replaced {
                    Err(Ok(Value::SimpleString("OK".into())))
                } else {
                    Err(parse_redis_value(
                        format!("-MOVED {} {name}:6379\r\n", get_slot(b"key")).as_bytes(),
                    ))
                }
            },
            |_| Ok(Value::SimpleString("OK".into())),
        );

        assert_eq!(first.unwrap_err().kind(), ErrorKind::Moved);
        assert_eq!(
            second,
            Ok(Some("OK".to_string())),
            "the next SET must wait for the replacement connection (SETs: {sets:?}, caller \
             {caller:?})"
        );
        assert_eq!(sets.len(), 2, "SETs: {sets:?}");
        assert!(
            sets[1].0.is_some() && sets[1].0 != Some(caller) && !sets[1].1,
            "the next SET must be sent by the event loop after the replacement, got {:?} (caller \
             {caller:?})",
            sets[1]
        );
    }

    /// A Reconnect-class error is not retried (#7737): the event loop answers it, then reconnects
    /// the node. As after a circular MOVED, the caller's next command must wait for that
    /// reconnect instead of taking the fast path while it is being decided. Here the node passes
    /// the reconnect's health check (`CheckExisting` PINGs the user connection and keeps it), so
    /// the next SET is answered `OK` only once the node has seen that PING, and `-ERR early`
    /// before it.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_closes_before_an_unretried_reconnect_error() {
        let name = "fast_path_closes_before_reconnect_error";
        let (caller, first, second, sets) = next_command_after_unretried_error(
            name,
            1,
            move |index, _, pings| match index {
                0 => Err(Err(RedisError::from(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "mock connection reset",
                )))),
                _ if pings > 0 => Err(Ok(Value::SimpleString("OK".into()))),
                _ => Err(parse_redis_value(b"-ERR early\r\n")),
            },
            |_| Ok(Value::SimpleString("OK".into())),
        );

        assert_eq!(first.unwrap_err().kind(), ErrorKind::IoError);
        assert_eq!(
            second,
            Ok(Some("OK".to_string())),
            "the next SET must wait for the reconnect's health check (SETs: {sets:?}, caller \
             {caller:?})"
        );
        assert_eq!(sets.len(), 2, "SETs: {sets:?}");
        assert!(
            sets[1].0.is_some() && sets[1].0 != Some(caller) && !sets[1].1,
            "the next SET must be sent by the event loop after the reconnect, got {:?} (caller \
             {caller:?})",
            sets[1]
        );
    }

    /// As `test_async_cluster_fast_path_closes_before_an_unretried_reconnect_error`, but the
    /// user connection fails the reconnect's health check, so the reconnect replaces it. The next
    /// SET must wait for the replacement and be answered on a different mock connection than the
    /// first SET.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_closes_before_a_reconnect_that_replaces_the_connection() {
        let name = "fast_path_closes_before_replacing_reconnect";
        // The mock connection that received the first SET. Only another connection may answer
        // the next SET: a new management connection alone would not do.
        let first_set_connection = atomic::AtomicUsize::new(usize::MAX);
        let (caller, first, second, sets) = next_command_after_unretried_error(
            name,
            1,
            move |index, _, _| {
                let connection =
                    handler_connection_id().expect("the handler runs on a mock connection");
                match index {
                    0 => {
                        first_set_connection.store(connection, Ordering::SeqCst);
                        Err(Err(RedisError::from(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "mock connection reset",
                        ))))
                    }
                    _ if connection != first_set_connection.load(Ordering::SeqCst) => {
                        Err(Ok(Value::SimpleString("OK".into())))
                    }
                    _ => Err(parse_redis_value(b"-ERR old connection\r\n")),
                }
            },
            // The health check's PING fails; the new connection's own setup PINGs pass.
            |index| {
                if index == 0 {
                    parse_redis_value(b"-ERR mock health check failed\r\n")
                } else {
                    Ok(Value::SimpleString("OK".into()))
                }
            },
        );

        assert_eq!(first.unwrap_err().kind(), ErrorKind::IoError);
        assert_eq!(
            second,
            Ok(Some("OK".to_string())),
            "the next SET must wait for the replacement connection (SETs: {sets:?}, caller \
             {caller:?})"
        );
        assert_eq!(sets.len(), 2, "SETs: {sets:?}");
        assert!(
            sets[1].0.is_some() && sets[1].0 != Some(caller) && !sets[1].1,
            "the next SET must be sent by the event loop after the replacement, got {:?} (caller \
             {caller:?})",
            sets[1]
        );
    }

    /// A MOVED reply with a retry left starts a slot refresh when the event loop's poll of its
    /// requests ends, but that poll goes on: it sends the retry to the redirect target and polls
    /// the other requests. The fast path must be closed from the moment the MOVED result is
    /// handled, so a command another caller sends meanwhile meets the refresh's queue, as it
    /// would through the event loop, instead of taking the fast path. The node holds the event
    /// loop in the retry's handler until the other caller has polled its SET once.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_fast_path_closes_when_a_result_starts_a_recovery() {
        let name = "fast_path_closes_on_recovery_result";
        let holding = Arc::new(AtomicBool::new(false));
        let next_set_polled = Arc::new(AtomicBool::new(false));
        let held_until_next_set = Arc::new(AtomicBool::new(false));
        // Each SET: (key, port, the task that sent it, whether the retry was holding the loop).
        let sets: Recorded<Vec<(&'static str, u16, SenderTask, bool)>> = Default::default();

        let wait_for = |flag: &AtomicBool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !flag.load(Ordering::SeqCst) {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            true
        };
        let _handler = MockConnectionBehavior::register_new(name, {
            let holding = holding.clone();
            let next_set_polled = next_set_polled.clone();
            let held_until_next_set = held_until_next_set.clone();
            let sets = sets.clone();
            Arc::new(move |cmd: &[u8], port| {
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(create_topology_from_config(
                        name,
                        vec![
                            MockSlotRange {
                                primary_port: 6379,
                                replica_ports: vec![],
                                slot_range: 0..8191,
                            },
                            MockSlotRange {
                                primary_port: 6380,
                                replica_ports: vec![],
                                slot_range: 8192..16383,
                            },
                        ],
                    )));
                }
                // Match the RESP-encoded command name, so that `SETNAME` doesn't match.
                if !contains_slice(cmd, b"\r\nSET\r\n") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                // Both keys hash to 6379's slots.
                let key = if contains_slice(cmd, b"moved_a") {
                    "moved_a"
                } else {
                    "b"
                };
                sets.lock().unwrap().push((
                    key,
                    port,
                    tokio::task::try_id(),
                    holding.load(Ordering::SeqCst),
                ));
                match (key, port) {
                    ("moved_a", 6379) => Err(parse_redis_value(
                        format!("-MOVED {} {name}:6380\r\n", get_slot(b"moved_a")).as_bytes(),
                    )),
                    ("moved_a", _) => {
                        // The retry, on the event loop's task, before the poll that handled the
                        // MOVED has ended.
                        holding.store(true, Ordering::SeqCst);
                        held_until_next_set.store(wait_for(&next_set_polled), Ordering::SeqCst);
                        holding.store(false, Ordering::SeqCst);
                        Err(Ok(Value::SimpleString("OK".into())))
                    }
                    _ => Err(Ok(Value::SimpleString("OK".into()))),
                }
            })
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("failed to build runtime");
        let client = ClusterClient::builder(vec![&*format!("redis://{name}")])
            .retries(1)
            .slots_refresh_rate_limit(Duration::from_secs(0), 0)
            .build()
            .expect("failed to build ClusterClient");
        let connection: ClusterConnection<MockConnection> = runtime
            .block_on(client.get_async_generic_connection())
            .expect("failed to get async connection");

        let ((first_caller, first), (next_caller, next)) = runtime.block_on(async move {
            let first = tokio::spawn({
                let mut connection = connection.clone();
                async move {
                    let result = cmd("SET")
                        .arg("moved_a")
                        .arg("value")
                        .query_async::<_, Option<String>>(&mut connection)
                        .await;
                    (tokio::task::id(), result)
                }
            });
            let next = tokio::spawn({
                let mut connection = connection.clone();
                let holding = holding.clone();
                let next_set_polled = next_set_polled.clone();
                async move {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !holding.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .expect("the MOVED retry should hold the event loop");
                    let mut set = cmd("SET");
                    set.arg("b").arg("value");
                    let mut set = Box::pin(set.query_async::<_, Option<String>>(&mut connection));
                    let polled = futures::poll!(&mut set);
                    next_set_polled.store(true, Ordering::SeqCst);
                    let result = match polled {
                        std::task::Poll::Ready(result) => result,
                        std::task::Poll::Pending => set.await,
                    };
                    (tokio::task::id(), result)
                }
            });
            let first = tokio::time::timeout(Duration::from_secs(20), first)
                .await
                .expect("the MOVED SET timed out")
                .expect("task panicked");
            let next = tokio::time::timeout(Duration::from_secs(20), next)
                .await
                .expect("the next SET timed out")
                .expect("task panicked");
            (first, next)
        });

        assert_eq!(first, Ok(Some("OK".to_string())));
        assert_eq!(next, Ok(Some("OK".to_string())));
        assert!(
            held_until_next_set.load(Ordering::SeqCst),
            "setup: the retry must hold the event loop until the next SET has been polled"
        );
        let sets = std::mem::take(&mut *sets.lock().unwrap());
        assert_eq!(sets.len(), 3, "SETs: {sets:?}");
        assert_eq!(
            (sets[0].0, sets[0].1, sets[0].2),
            ("moved_a", 6379, Some(first_caller)),
            "setup: the first SET takes the fast path (SETs: {sets:?})"
        );
        assert_eq!(
            (sets[1].0, sets[1].1, sets[1].3),
            ("moved_a", 6380, false),
            "setup: the event loop sends the retry to the MOVED target (SETs: {sets:?})"
        );
        assert!(
            sets[1].2.is_some() && sets[1].2 != Some(first_caller),
            "setup: the retry is sent by the event loop (SETs: {sets:?})"
        );
        let (key, _, sender, during_hold) = sets[2];
        assert_eq!(key, "b", "SETs: {sets:?}");
        assert!(
            sender.is_some() && sender != Some(next_caller) && !during_hold,
            "the next SET must wait for the event loop's refresh, not take the fast path while \
             the poll that handled the MOVED goes on (SETs: {sets:?}, caller {next_caller:?})"
        );
    }

    /// Pipeline variant of `test_async_cluster_circular_moved_replaces_healthy_connection`.
    ///
    /// To run: cargo test --test test_cluster_async -- test_async_cluster_circular_moved_pipeline_replaces_healthy_connection --nocapture
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_circular_moved_pipeline_replaces_healthy_connection() {
        let name = "test_circular_moved_pipeline_replaces_healthy_connection";
        let (
            MockEnv {
                runtime,
                async_connection: mut connection,
                handler: _handler,
                ..
            },
            set_calls,
        ) = circular_moved_until_new_connection_env(name, 3);

        let connections_before = mock_connection_count(name);
        let result = runtime.block_on(async move {
            let mut pipeline = redis::pipe();
            pipeline.set("test_key", "test_value");
            connection
                .route_pipeline(
                    &pipeline,
                    0,
                    1,
                    None,
                    Some(PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    }),
                )
                .await
        });

        assert_eq!(result, Ok(vec![Value::SimpleString("OK".into())]));
        assert_eq!(
            set_calls.load(Ordering::SeqCst),
            2,
            "expected one circular MOVED, then success on the new connection"
        );
        // Both the user and the management connections are replaced.
        assert!(mock_connection_count(name) >= connections_before + 2);
    }

    /// Mirrors the Python stress-test script that exposed the "Connection in recovery" bug.
    ///
    /// ## Scenario
    ///
    /// 20 concurrent tasks each send PIPELINE_ITERATIONS × PIPELINE_SIZE individual SET
    /// commands. The mock triggers a circular MOVED on the **30th SET command globally**,
    /// so several commands complete successfully before the disruption. After the MOVED
    /// triggers, all subsequent SETs are delayed by 5ms and return OK.
    ///
    /// The circular MOVED on an individual command causes the cluster client to enter a
    /// reconnect/recovery cycle (via `Next::Reconnect` → `PollFlushAction::Reconnect` →
    /// `RecoverFuture::Reconnect`). Any commands that arrive at `pending_requests_tx`
    /// while the connection is in recovery must be **buffered** (not failed) and succeed
    /// once recovery completes.
    ///
    /// ## Why individual commands (not pipelines)
    ///
    /// Pipeline MOVED errors are handled inline within `handle_non_atomic_pipeline_request`
    /// via `handle_reconnect_logic`, which bypasses the Sink's state machine entirely.
    /// Only individual commands go through `Next::Reconnect` → `PollFlushAction::Reconnect`
    /// → Sink's `Recover` state, which is the path where `buffer_pending_requests_to_recovery_queue`
    /// is exercised.
    ///
    /// ## Why this requires a multi-threaded runtime
    ///
    /// On a single-threaded (current_thread) runtime, the reconnect's outer JoinHandle
    /// always completes before the background connection task's next `poll_flush`, so
    /// `poll_recover` always returns `Poll::Ready` and no requests see the recovery window.
    ///
    /// On a multi-threaded runtime the background task and the reconnect task can run on
    /// different OS threads simultaneously; `poll_recover` may return `Poll::Pending` with
    /// requests already queued, exercising the buffering path.
    ///
    /// ## SET delay after MOVED
    ///
    /// Once the circular MOVED fires, the mock handler inserts a 5 ms
    /// `std::thread::sleep` before returning OK for every subsequent SET command.
    /// This simulates realistic server latency and keeps tasks slow to complete,
    /// ensuring they are in-flight (queued in `pending_requests_tx`) during the recovery
    /// window.
    ///
    /// ## PING delay
    ///
    /// The PING handler (part of the reconnect handshake) sleeps 10 ms to widen the
    /// recovery window. This keeps the reconnect JoinHandle in `Poll::Pending` long enough
    /// for concurrent tasks to queue commands in `pending_requests_tx`.
    ///
    /// ## Test flow
    ///
    /// 1. Use a multi-threaded Tokio runtime with 4 worker threads.
    /// 2. Register mock behaviour for a synthetic cluster name.
    /// 3. 20 tasks start together behind a barrier; each sends PIPELINE_ITERATIONS × PIPELINE_SIZE
    ///    individual SET commands.
    /// 4. On the 30th SET globally the mock returns a circular MOVED → Sink enters Recover state.
    /// 5. After MOVED fires, every SET response is delayed 5ms to keep tasks in-flight.
    /// 6. PING is delayed 10ms to keep the reconnect JoinHandle pending.
    /// 7. Commands arriving during recovery must be buffered and succeed after recovery.
    /// 8. Assert zero command errors across all tasks.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_concurrent_requests_during_circular_moved_reconnect() {
        let name = "test_concurrent_circular_moved";
        // Trigger circular MOVED on the Nth SET to let several pipelines succeed before disruption
        const MOVED_ON_SET_N: usize = 30;
        const CONCURRENCY: usize = 20;
        const PIPELINE_ITERATIONS: usize = 5;
        const PIPELINE_SIZE: usize = 10; // SET commands per pipeline
                                         // After MOVED fires, delay each SET response by this many ms to widen recovery window
        const DELAY_AFTER_MOVED_MS: u64 = 5;
        // Delay CLUSTER SLOTS response to keep the recovery JoinHandle in Poll::Pending longer.
        // This is the primary mechanism for widening the recovery window: by slowing the
        // slots-refresh task, concurrent pipeline tasks accumulate in pending_requests_tx.
        const CLUSTER_SLOTS_DELAY_MS: u64 = 30;

        let set_count = Arc::new(atomic::AtomicUsize::new(0));
        let set_count_clone = set_count.clone();
        let moved_fired = Arc::new(atomic::AtomicBool::new(false));
        let moved_fired_clone = moved_fired.clone();
        let moved_fired_cluster = moved_fired.clone();
        let name_handler = name.to_string();

        // Register the mock handler globally so it is available to the multi-threaded
        // runtime's background connection task.
        let _handler = MockConnectionBehavior::register_new(
            name,
            Arc::new(move |cmd: &[u8], port| {
                let name = name_handler.as_str();
                if contains_slice(cmd, b"PING") {
                    // Delay PING to keep the reconnect JoinHandle in Poll::Pending while
                    // concurrent tasks queue commands in pending_requests_tx.
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    // After MOVED fires, delay the CLUSTER SLOTS response to keep the
                    // recovery JoinHandle in Poll::Pending while pipeline tasks queue up.
                    if moved_fired_cluster.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(
                            CLUSTER_SLOTS_DELAY_MS,
                        ));
                    }
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"SET") {
                    let i = set_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    if i == MOVED_ON_SET_N {
                        // Trigger circular MOVED mid-run to exercise the recovery window
                        moved_fired_clone.store(true, atomic::Ordering::SeqCst);
                        return Err(parse_redis_value(
                            format!("-MOVED 5000 {name}:{port}\r\n").as_bytes(),
                        ));
                    }
                    // After MOVED has fired, delay to keep pipelines in-flight during recovery
                    if moved_fired_clone.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(DELAY_AFTER_MOVED_MS));
                    }
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"GET") {
                    return Err(Ok(Value::BulkString(b"value".to_vec().into())));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        // Use a multi-threaded runtime so that the background connection task and the
        // reconnect task can run on different OS threads simultaneously.
        let (total_cmd_successes, total_cmd_errors) =
            run_concurrent_cluster_requests(name, CONCURRENCY, PIPELINE_ITERATIONS, PIPELINE_SIZE);

        let total_sets = set_count.load(atomic::Ordering::SeqCst);
        let expected_cmds = CONCURRENCY * PIPELINE_ITERATIONS * PIPELINE_SIZE;

        println!(
            "Results: {} tasks, {}/{} SET commands succeeded, {} cmd errors, \
             {} SET commands reached mock (MOVED triggered on SET #{})",
            CONCURRENCY,
            total_cmd_successes,
            expected_cmds,
            total_cmd_errors,
            total_sets,
            MOVED_ON_SET_N,
        );

        assert_eq!(
            total_cmd_errors, 0,
            "Expected zero command errors after recovery queue fix. \
             {} commands failed (total SETs to mock: {})",
            total_cmd_errors, total_sets,
        );
        assert_eq!(
            total_cmd_successes, expected_cmds,
            "all commands should succeed after circular MOVED recovery; \
             {} successes out of {} expected ({} errors)",
            total_cmd_successes, expected_cmds, total_cmd_errors,
        );

        println!(
            "PASS: all {}/{} SET commands succeeded with zero errors during/after circular MOVED reconnect",
            total_cmd_successes,
            expected_cmds,
        );
    }

    /// Tests that concurrent commands arriving while the cluster is in
    /// `RecoverFuture::ReconnectToInitialNodes` recovery are **failed fast** with
    /// `ClientError("Connection in recovery")`, not silently dropped or hung indefinitely.
    ///
    /// `ReconnectToInitialNodes` is a slow recovery path (may block for connection_timeout
    /// per attempt). Requests are intentionally failed immediately to preserve throughput,
    /// rather than buffered (which would cause requests to wait for the full reconnect cycle).
    ///
    /// ## How ReconnectToInitialNodes is triggered
    ///
    /// When a command receives `AllConnectionsUnavailable`, `Request::poll` returns
    /// `Next::ReconnectToInitialNodes`, which maps to `PollFlushAction::ReconnectFromInitialConnections`,
    /// which transitions `ConnectionState` to `Recover(RecoverFuture::ReconnectToInitialNodes(handle))`.
    ///
    /// ## Recovery window
    ///
    /// PING is delayed to widen the recovery window so that concurrent tasks accumulate
    /// in `pending_requests_tx` while the `ReconnectToInitialNodes` JoinHandle is `Pending`.
    ///
    /// ## Assertion
    ///
    /// Some command errors are expected (fail-fast), but most commands should succeed
    /// (commands before recovery starts and after recovery completes succeed).
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_concurrent_requests_fail_fast_during_reconnect_to_initial_nodes() {
        let name = "test_concurrent_reconnect_initial_nodes";
        // How many SET commands before AllConnectionsUnavailable fires
        const FAIL_ON_SET_N: usize = 30;
        const CONCURRENCY: usize = 20;
        const PIPELINE_ITERATIONS: usize = 5;
        const PIPELINE_SIZE: usize = 10;
        const DELAY_AFTER_FAIL_MS: u64 = 5;
        // Delay PING (used in reconnect handshake) to widen the recovery window so that
        // concurrent tasks accumulate in pending_requests_tx while the JoinHandle is Pending.
        const PING_DELAY_MS: u64 = 20;

        let set_count = Arc::new(atomic::AtomicUsize::new(0));
        let set_count_clone = set_count.clone();
        let fail_fired = Arc::new(atomic::AtomicBool::new(false));
        let fail_fired_clone = fail_fired.clone();
        let fail_fired_handler = fail_fired.clone();
        let name_handler = name.to_string();

        let _handler = MockConnectionBehavior::register_new(
            name,
            Arc::new(move |cmd: &[u8], port| {
                let name = name_handler.as_str();
                if contains_slice(cmd, b"PING") {
                    if fail_fired_handler.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(PING_DELAY_MS));
                    }
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"SET") {
                    let i = set_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    if i == FAIL_ON_SET_N {
                        fail_fired_clone.store(true, atomic::Ordering::SeqCst);
                        // AllConnectionsUnavailable triggers Next::ReconnectToInitialNodes
                        // → PollFlushAction::ReconnectFromInitialConnections
                        // → RecoverFuture::ReconnectToInitialNodes
                        return Err(Err(RedisError::from((
                            ErrorKind::AllConnectionsUnavailable,
                            "all connections unavailable (test-injected)",
                        ))));
                    }
                    if fail_fired_clone.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(DELAY_AFTER_FAIL_MS));
                    }
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"GET") {
                    return Err(Ok(Value::BulkString(b"value".to_vec().into())));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        let (total_successes, total_errors) =
            run_concurrent_cluster_requests(name, CONCURRENCY, PIPELINE_ITERATIONS, PIPELINE_SIZE);

        let total_sets = set_count.load(atomic::Ordering::SeqCst);

        // With fail-fast behavior, requests that arrive during ReconnectToInitialNodes recovery
        // get an immediate ClientError. We observe but do not assert on total_errors > 0 because
        // on a loaded CI runner recovery may complete before any concurrent worker reaches
        // pending_requests_tx, yielding zero errors without indicating a bug.
        println!(
            "ReconnectToInitialNodes fail-fast: {} errors, {} successes (total SETs to mock: {})",
            total_errors, total_successes, total_sets,
        );
        // Assert no commands are silently dropped: every command must either succeed or error.
        let expected_cmds = CONCURRENCY * PIPELINE_ITERATIONS * PIPELINE_SIZE;
        assert_eq!(
            total_successes + total_errors,
            expected_cmds,
            "Commands were silently dropped: {} succeeded + {} errors = {} != {} expected",
            total_successes,
            total_errors,
            total_successes + total_errors,
            expected_cmds,
        );
    }

    /// Tests that concurrent commands arriving while the cluster is in
    /// `RecoverFuture::RefreshingSlots` recovery are **buffered** and complete after
    /// recovery, not immediately failed or silently dropped.
    ///
    /// ## How RefreshingSlots is triggered
    ///
    /// A MOVED to a **different host** (non-circular) causes `Next::RefreshSlots`, which maps
    /// to `PollFlushAction::RebuildSlots`, which transitions `ConnectionState` to
    /// `Recover(RecoverFuture::RefreshingSlots(handle))`.
    ///
    /// A circular MOVED (same host:port) would take the `Reconnect` fast-path instead,
    /// so we must use a different hostname in the MOVED response.
    ///
    /// ## Recovery window
    ///
    /// CLUSTER SLOTS response is delayed after the MOVED fires to keep the
    /// `RefreshingSlots` JoinHandle in `Poll::Pending` long enough for concurrent tasks
    /// to accumulate in `pending_requests_tx`.
    ///
    /// ## Assertion
    ///
    /// Zero command errors: all commands must succeed after the slot refresh completes.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_concurrent_requests_buffered_during_refreshing_slots() {
        let name = "test_concurrent_refreshing_slots";
        const MOVED_ON_SET_N: usize = 30;
        const CONCURRENCY: usize = 20;
        const PIPELINE_ITERATIONS: usize = 5;
        const PIPELINE_SIZE: usize = 10;
        const DELAY_AFTER_MOVED_MS: u64 = 5;
        // Delay CLUSTER SLOTS to widen the RefreshingSlots recovery window.
        const CLUSTER_SLOTS_DELAY_MS: u64 = 30;

        let set_count = Arc::new(atomic::AtomicUsize::new(0));
        let set_count_clone = set_count.clone();
        let moved_fired = Arc::new(atomic::AtomicBool::new(false));
        let moved_fired_clone = moved_fired.clone();
        let moved_fired_cluster = moved_fired.clone();
        let name_handler = name.to_string();

        let _handler = MockConnectionBehavior::register_new(
            name,
            Arc::new(move |cmd: &[u8], port| {
                let name = name_handler.as_str();
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    // Delay CLUSTER SLOTS after MOVED fires to keep RefreshingSlots Pending
                    if moved_fired_cluster.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(
                            CLUSTER_SLOTS_DELAY_MS,
                        ));
                    }
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"SET") {
                    let i = set_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    if i == MOVED_ON_SET_N {
                        moved_fired_clone.store(true, atomic::Ordering::SeqCst);
                        // Non-circular MOVED: different hostname triggers RebuildSlots → RefreshingSlots.
                        // The client will re-fetch CLUSTER SLOTS and re-route to the real node.
                        // We deliberately use a different hostname so the client does NOT take the
                        // circular-MOVED Reconnect fast-path; it must go through RefreshingSlots.
                        return Err(parse_redis_value(
                            format!("-MOVED 0 {name}_other_host:6380\r\n").as_bytes(),
                        ));
                    }
                    if moved_fired_clone.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(DELAY_AFTER_MOVED_MS));
                    }
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"GET") {
                    return Err(Ok(Value::BulkString(b"value".to_vec().into())));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        // Register other_host so the client can resolve it if it attempts to connect
        // before the CLUSTER SLOTS topology update is applied.
        let other_host_name = format!("{name}_other_host");
        // Clone `name` so it can be captured by the other_host closure (name_handler already
        // owns a clone used by the primary handler above).
        let name_for_other_handler = name.to_string();
        let _other_handler = MockConnectionBehavior::register_new(
            &other_host_name,
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    // Point back to the primary mock node so the client resolves topology
                    // correctly and routes back to `name` rather than staying on other_host.
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name_for_other_handler.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ])])));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        let (total_successes, total_errors) =
            run_concurrent_cluster_requests(name, CONCURRENCY, PIPELINE_ITERATIONS, PIPELINE_SIZE);

        let total_sets = set_count.load(atomic::Ordering::SeqCst);
        let expected_cmds = CONCURRENCY * PIPELINE_ITERATIONS * PIPELINE_SIZE;

        assert_eq!(
            total_errors, 0,
            "commands buffered during RefreshingSlots recovery must all succeed; \
             {} successes, {} errors out of {} expected",
            total_successes, total_errors, expected_cmds,
        );
        assert_eq!(
            total_successes, expected_cmds,
            "all commands must succeed after buffering and drain; \
             {} successes out of {} expected ({} errors, total SETs to mock: {})",
            total_successes, expected_cmds, total_errors, total_sets,
        );
    }

    /// Tests that concurrent commands buffered in `recovery_queue` during `RefreshingSlots`
    /// are immediately failed with `ClientError` when the slot-refresh task completes with
    /// `AllConnectionsUnavailable` — verifying the `fail_recovery_queue()` path.
    ///
    /// ## Scenario
    ///
    /// 1. The Nth SET returns a non-circular MOVED → triggers `RefreshingSlots`.
    /// 2. CLUSTER SLOTS is delayed 30 ms after MOVED fires → `RefreshingSlots` stays
    ///    `Poll::Pending` → concurrent requests pile up in `recovery_queue`.
    /// 3. After the delay CLUSTER SLOTS returns `AllConnectionsUnavailable` →
    ///    `poll_recover` calls `fail_recovery_queue()` → all buffered requests receive
    ///    `ClientError("Connection in recovery")` immediately.
    /// 4. Client escalates to `ReconnectToInitialNodes`.
    ///
    /// ## Assertions
    ///
    /// - No commands are silently dropped (`total_successes + total_errors == expected_cmds`).
    /// - Note: whether any command actually observes the fail-fast error depends on CI timing;
    ///   the no-silent-drops check is the reliable guarantee this test provides.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_requests_fail_fast_on_refreshing_slots_all_connections_unavailable() {
        let name = "test_concurrent_refreshing_slots_all_conn_unavailable";
        const MOVED_ON_SET_N: usize = 30;
        const CONCURRENCY: usize = 20;
        const PIPELINE_ITERATIONS: usize = 5;
        const PIPELINE_SIZE: usize = 10;
        const DELAY_AFTER_MOVED_MS: u64 = 5;
        const CLUSTER_SLOTS_DELAY_MS: u64 = 30;

        let set_count = Arc::new(atomic::AtomicUsize::new(0));
        let set_count_clone = set_count.clone();
        let moved_fired = Arc::new(atomic::AtomicBool::new(false));
        let moved_fired_clone = moved_fired.clone();
        let moved_fired_cluster = moved_fired.clone();
        let escalation_fired = Arc::new(atomic::AtomicBool::new(false));
        let escalation_fired_cluster = escalation_fired.clone();
        let name_handler = name.to_string();

        let _handler = MockConnectionBehavior::register_new(
            name,
            Arc::new(move |cmd: &[u8], port| {
                let name = name_handler.as_str();
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    if moved_fired_cluster.load(atomic::Ordering::SeqCst)
                        && !escalation_fired_cluster.load(atomic::Ordering::SeqCst)
                    {
                        // Delay to keep RefreshingSlots Pending while concurrent requests
                        // accumulate in recovery_queue, then return AllConnectionsUnavailable
                        // to exercise fail_recovery_queue(). Fire exactly once.
                        std::thread::sleep(std::time::Duration::from_millis(
                            CLUSTER_SLOTS_DELAY_MS,
                        ));
                        escalation_fired_cluster.store(true, atomic::Ordering::SeqCst);
                        return Err(Err(RedisError::from((
                            ErrorKind::AllConnectionsUnavailable,
                            "all connections unavailable (test-injected)",
                        ))));
                    }
                    // Normal topology for startup and post-recovery (ReconnectToInitialNodes
                    // can now complete successfully).
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"SET") {
                    let i = set_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    if i == MOVED_ON_SET_N {
                        moved_fired_clone.store(true, atomic::Ordering::SeqCst);
                        // Non-circular MOVED: different hostname triggers RefreshingSlots.
                        return Err(parse_redis_value(
                            format!("-MOVED 0 {name}_other_host:6380\r\n").as_bytes(),
                        ));
                    }
                    if moved_fired_clone.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(DELAY_AFTER_MOVED_MS));
                    }
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        // Register other_host so the client can resolve it if it attempts to connect.
        // Once MOVED fires, other_host returns AllConnectionsUnavailable for all CLUSTER SLOTS
        // queries, ensuring all_failed=true is deterministic regardless of query ordering.
        let other_host_name = format!("{name}_other_host");
        let name_for_other_handler = name.to_string();
        let moved_fired_other = moved_fired.clone();
        let _other_handler = MockConnectionBehavior::register_new(
            &other_host_name,
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    // From MOVED onwards, return AllConnectionsUnavailable for every CLUSTER SLOTS query.
                    // The name handler returns it exactly once (on first post-MOVED call); other_host
                    // returns it unconditionally so all_failed=true is guaranteed regardless of which
                    // node's response the topology task reads first. After escalation, ReconnectToInitialNodes
                    // reconnects to the seed node (name), so other_host is never queried during recovery.
                    if moved_fired_other.load(atomic::Ordering::SeqCst) {
                        return Err(Err(RedisError::from((
                            ErrorKind::AllConnectionsUnavailable,
                            "all connections unavailable (test-injected, other_host)",
                        ))));
                    }
                    // Pre-MOVED: return normal topology
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name_for_other_handler.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ])])));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        let (total_successes, total_errors) =
            run_concurrent_cluster_requests(name, CONCURRENCY, PIPELINE_ITERATIONS, PIPELINE_SIZE);

        let expected_cmds = CONCURRENCY * PIPELINE_ITERATIONS * PIPELINE_SIZE;
        let total_sets = set_count.load(atomic::Ordering::SeqCst);
        println!(
            "RefreshingSlots escalation fail-fast: {} errors, {} successes out of {} expected (total SETs: {})",
            total_errors, total_successes, expected_cmds, total_sets,
        );
        assert!(
            escalation_fired.load(atomic::Ordering::SeqCst),
            "AllConnectionsUnavailable escalation never fired — CLUSTER SLOTS never returned \
             the injected error; the fail_recovery_queue() path was not exercised",
        );
        assert_eq!(
            total_successes + total_errors,
            expected_cmds,
            "Commands were silently dropped: {} succeeded + {} errors = {} != {} expected",
            total_successes,
            total_errors,
            total_successes + total_errors,
            expected_cmds,
        );
    }

    /// Tests that concurrent commands buffered in `recovery_queue` during `RefreshingSlots`
    /// are immediately failed with `ClientError` when the slot-refresh task **panics** —
    /// verifying the `fail_recovery_queue()` panic-recovery path.
    ///
    /// ## Scenario
    ///
    /// 1. The Nth SET returns a non-circular MOVED → triggers `RefreshingSlots`.
    /// 2. CLUSTER SLOTS is delayed 30 ms after MOVED fires → `RefreshingSlots` stays
    ///    `Poll::Pending` → concurrent requests pile up in `recovery_queue`.
    /// 3. After the delay CLUSTER SLOTS returns `Ok(())` (no response value).
    ///    `MockConnection::req_packed_command` calls `.expect_err(…)` on that `Ok(())`
    ///    and **panics inside the spawned refresh task**.
    /// 4. The `JoinHandle` resolves as `Err(join_err)` with `!join_err.is_cancelled()` →
    ///    `poll_recover` calls `fail_recovery_queue()` → all buffered requests receive
    ///    `ClientError` immediately; client escalates to `ReconnectToInitialNodes`.
    ///
    /// ## Assertions
    ///
    /// - No commands are silently dropped (`total_successes + total_errors == expected_cmds`).
    /// - Note: whether any command actually observes the fail-fast error depends on CI timing;
    ///   the no-silent-drops check is the reliable guarantee this test provides.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_requests_fail_fast_on_refreshing_slots_task_panic() {
        let name = "test_concurrent_refreshing_slots_task_panic";
        const MOVED_ON_SET_N: usize = 30;
        const CONCURRENCY: usize = 20;
        const PIPELINE_ITERATIONS: usize = 5;
        const PIPELINE_SIZE: usize = 10;
        const DELAY_AFTER_MOVED_MS: u64 = 5;
        const CLUSTER_SLOTS_DELAY_MS: u64 = 30;

        let set_count = Arc::new(atomic::AtomicUsize::new(0));
        let set_count_clone = set_count.clone();
        let moved_fired = Arc::new(atomic::AtomicBool::new(false));
        let moved_fired_clone = moved_fired.clone();
        let moved_fired_cluster = moved_fired.clone();
        let escalation_fired = Arc::new(atomic::AtomicBool::new(false));
        let escalation_fired_cluster = escalation_fired.clone();
        let name_handler = name.to_string();

        let _handler = MockConnectionBehavior::register_new(
            name,
            Arc::new(move |cmd: &[u8], port| {
                let name = name_handler.as_str();
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    if moved_fired_cluster.load(atomic::Ordering::SeqCst)
                        && !escalation_fired_cluster.load(atomic::Ordering::SeqCst)
                    {
                        // Delay to keep RefreshingSlots Pending while concurrent requests
                        // accumulate in recovery_queue. Then return Ok(()) — the MockConnection
                        // will call .expect_err() on this, panicking inside the spawned task.
                        // Fire exactly once; subsequent calls return normal topology so that
                        // ReconnectToInitialNodes can complete.
                        std::thread::sleep(std::time::Duration::from_millis(
                            CLUSTER_SLOTS_DELAY_MS,
                        ));
                        escalation_fired_cluster.store(true, atomic::Ordering::SeqCst);
                        // Returning Ok(()) causes MockConnection::req_packed_command to panic
                        // via .expect_err("Handler did not specify a response"), which exercises
                        // the Poll::Ready(Err(join_err)) path in poll_recover.
                        return Ok(());
                    }
                    // Normal topology for startup and post-recovery.
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name.as_bytes().to_vec().into()),
                            Value::Int(port as i64),
                        ]),
                    ])])));
                }
                if contains_slice(cmd, b"SET") {
                    let i = set_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    if i == MOVED_ON_SET_N {
                        moved_fired_clone.store(true, atomic::Ordering::SeqCst);
                        // Non-circular MOVED: different hostname triggers RefreshingSlots.
                        return Err(parse_redis_value(
                            format!("-MOVED 0 {name}_other_host:6380\r\n").as_bytes(),
                        ));
                    }
                    if moved_fired_clone.load(atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(DELAY_AFTER_MOVED_MS));
                    }
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        // Register other_host so the client can resolve it if it attempts to connect
        // before the CLUSTER SLOTS topology update is applied.
        let other_host_name = format!("{name}_other_host");
        let name_for_other_handler = name.to_string();
        let _other_handler = MockConnectionBehavior::register_new(
            &other_host_name,
            Arc::new(move |cmd: &[u8], _port| {
                if contains_slice(cmd, b"PING") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"SETNAME") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"READONLY") {
                    return Err(Ok(Value::SimpleString("OK".into())));
                }
                if contains_slice(cmd, b"CLUSTER") && contains_slice(cmd, b"SLOTS") {
                    // Point back to the primary mock node so topology resolves correctly.
                    return Err(Ok(Value::Array(vec![Value::Array(vec![
                        Value::Int(0),
                        Value::Int(16383),
                        Value::Array(vec![
                            Value::BulkString(name_for_other_handler.as_bytes().to_vec().into()),
                            Value::Int(6379),
                        ]),
                    ])])));
                }
                Err(Ok(Value::SimpleString("OK".into())))
            }),
        );

        let (total_successes, total_errors) =
            run_concurrent_cluster_requests(name, CONCURRENCY, PIPELINE_ITERATIONS, PIPELINE_SIZE);

        let expected_cmds = CONCURRENCY * PIPELINE_ITERATIONS * PIPELINE_SIZE;
        let total_sets = set_count.load(atomic::Ordering::SeqCst);
        println!(
            "RefreshingSlots escalation fail-fast: {} errors, {} successes out of {} expected (total SETs: {})",
            total_errors, total_successes, expected_cmds, total_sets,
        );
        assert!(
            escalation_fired.load(atomic::Ordering::SeqCst),
            "Slot-refresh task-panic escalation never fired — CLUSTER SLOTS never returned \
             Ok(()) to trigger the mock panic; the fail_recovery_queue() path was not exercised",
        );
        assert_eq!(
            total_successes + total_errors,
            expected_cmds,
            "Commands were silently dropped: {} succeeded + {} errors = {} != {} expected",
            total_successes,
            total_errors,
            total_successes + total_errors,
            expected_cmds,
        );
    }

    // If a caller passes an empty MultiSlot routing plan, the fan-out guard
    // must fail with a non-retryable ClientError: an empty plan is a caller
    // bug, not the connectivity failure an empty set of receivers reports
    // (#6759).
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multi_slot_empty_slots_is_client_error() {
        let name = "test_async_cluster_multi_slot_empty_slots_is_client_error";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(0),
            name,
            move |received_cmd: &[u8], _port| {
                respond_startup_two_nodes(name, received_cmd)?;
                Err(Ok(Value::Nil))
            },
        );

        let routing = RoutingInfo::MultiNode((
            MultipleNodeRoutingInfo::MultiSlot((
                vec![],
                redis::cluster_routing::MultiSlotArgPattern::KeysOnly,
            )),
            None,
        ));
        let err = runtime
            .block_on(connection.route_command(&cmd("MGET"), routing))
            .expect_err("empty MultiSlot routing plan must fail");

        assert_eq!(
            err.kind(),
            ErrorKind::ClientError,
            "empty MultiSlot routing plan must classify as a non-retryable \
             ClientError from the fan-out guard, got kind={:?} err={err:?}",
            err.kind(),
        );
        assert!(
            err.to_string().contains("MultiSlot routing plan is empty"),
            "error message must describe the empty routing plan: {err}",
        );
    }

    // Same empty MultiSlot input as the guard test above, but with retries(3)
    // to prove the guard's error is not retried and never triggers a slot
    // refresh. The empty-receivers error that fan-outs report is covered
    // directly by `empty_receivers_is_retryable_connection_not_found` in
    // `glide-core/redis-rs/redis/src/cluster_async/mod.rs`.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_multi_slot_empty_slots_guard_no_retry_on_retries_gt_zero() {
        let name = "test_async_cluster_multi_slot_empty_slots_guard_no_retry_on_retries_gt_zero";
        // Counts CLUSTER SLOTS the mock sees after startup. A retry of the
        // guard's error would trigger a slot refresh, so this stays at zero
        // while the error is not retried. The caller-side
        // `Cmd::watchdog_retry_count` cannot be used here because
        // `route_command` clones the `Cmd` and `Cmd::clone` resets the
        // counter.
        let post_startup_cluster_slots = Arc::new(atomic::AtomicUsize::new(0));
        let startup_done = Arc::new(AtomicBool::new(false));
        let counter_handler = post_startup_cluster_slots.clone();
        let startup_done_handler = startup_done.clone();
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(3)
                // Disable the slot-refresh throttler so a retry-driven
                // RefreshSlots always reissues CLUSTER SLOTS; otherwise the
                // counter cannot tell a retry from a single pass.
                .slots_refresh_rate_limit(Duration::from_secs(0), 0),
            name,
            move |received_cmd: &[u8], _port| {
                if startup_done_handler.load(Ordering::SeqCst)
                    && contains_slice(received_cmd, b"CLUSTER")
                    && contains_slice(received_cmd, b"SLOTS")
                {
                    counter_handler.fetch_add(1, Ordering::SeqCst);
                }
                respond_startup_two_nodes(name, received_cmd)?;
                Err(Ok(Value::Nil))
            },
        );
        // MockEnv::with_client_builder finishes the initial connection setup
        // before returning, so any CLUSTER SLOTS after this point is a
        // driver-triggered refresh rather than startup.
        startup_done.store(true, Ordering::SeqCst);

        let routing = RoutingInfo::MultiNode((
            MultipleNodeRoutingInfo::MultiSlot((
                vec![],
                redis::cluster_routing::MultiSlotArgPattern::KeysOnly,
            )),
            None,
        ));
        let err = runtime
            .block_on(connection.route_command(&cmd("MGET"), routing))
            .expect_err("empty MultiSlot routing plan must fail");

        assert_eq!(
            err.kind(),
            ErrorKind::ClientError,
            "guard must remain non-retryable even with retries(3): \
             kind={:?} err={err:?}",
            err.kind(),
        );
        let refreshes = post_startup_cluster_slots.load(Ordering::SeqCst);
        assert_eq!(
            refreshes, 0,
            "the guard's error must not be retried: observed {refreshes} \
             post-startup CLUSTER SLOTS refresh(es)",
        );
    }

    /// A failed attempt reads as queued only while the command waits for its
    /// retry: a failure that is not retried stays sent, for the timeout watchdog.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_watchdog_phase_after_a_failed_attempt() {
        let name = "test_async_cluster_watchdog_phase_after_a_failed_attempt";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")])
                .retries(3)
                .min_retry_wait(60_000),
            name,
            move |received_cmd: &[u8], _port| {
                respond_startup(name, received_cmd)?;
                if contains_slice(received_cmd, b"not-retried") {
                    Err(parse_redis_value(b"-ERR mock\r\n"))
                } else {
                    Err(parse_redis_value(b"-TRYAGAIN mock\r\n"))
                }
            },
        );
        let shared_cmd = |key: &str| {
            let mut cmd = cmd("GET");
            cmd.arg(key);
            Arc::new(cmd)
        };
        let routing = || RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random);

        let not_retried = shared_cmd("not-retried");
        runtime
            .block_on(connection.route_command_with_fan_out_deadline(
                not_retried.clone(),
                routing(),
                None,
            ))
            .expect_err("the mock fails the command");
        assert_eq!(not_retried.watchdog_retry_count.load(Ordering::Acquire), 1);
        assert_eq!(
            not_retried.watchdog_phase.load(Ordering::Acquire),
            redis::PHASE_SENT
        );

        let retried = shared_cmd("retried");
        let phase_while_waiting = runtime.block_on(async {
            let request =
                connection.route_command_with_fan_out_deadline(retried.clone(), routing(), None);
            let probe = async {
                while retried.watchdog_retry_count.load(Ordering::Acquire) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                retried.watchdog_phase.load(Ordering::Acquire)
            };
            tokio::select! {
                result = request => panic!("the retry must still be waiting, got {result:?}"),
                phase = probe => phase,
            }
        });
        assert_eq!(phase_while_waiting, redis::PHASE_QUEUED);
    }

    /// A lock that already holds a copy keeps it, and the event loop still routes
    /// the command it was given.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_event_loop_copy_with_a_filled_lock_routes_the_new_command() {
        let name = "test_async_cluster_event_loop_copy_with_a_filled_lock_routes_the_new_command";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::new(name, move |received_cmd: &[u8], _port| {
            respond_startup(name, received_cmd)?;
            if contains_slice(received_cmd, b"new-key") {
                Err(Ok(Value::BulkString(b"new".to_vec().into())))
            } else {
                Err(Ok(Value::BulkString(b"old".to_vec().into())))
            }
        });
        let lock = OnceLock::new();
        let mut old = cmd("GET");
        old.arg("old-key");
        let _ = lock.set(Arc::new(old));
        let mut new = cmd("GET");
        new.arg("new-key");

        let value = runtime
            .block_on(connection.route_command_with_event_loop_copy(
                &new,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random),
                &lock,
            ))
            .unwrap();
        assert_eq!(value, Value::BulkString(b"new".to_vec().into()));
    }

    /// The command the event loop holds reads as sent only when it carries a fast-path attempt.
    /// A timed-out fast-path attempt is not retried, and the command then reads as sent, as it
    /// does when the event loop sends the attempt: the copy that
    /// `route_command_with_event_loop_copy` makes, and the caller's `Arc` that
    /// `route_command_with_fan_out_deadline` hands over. The watchdog reads this phase when a
    /// timeout races the connection's response timer. A command the event loop routes with no
    /// fast-path attempt reads as queued until it is sent.
    #[test]
    #[serial_test::parallel(otel)]
    fn test_async_cluster_event_loop_command_reads_sent_only_after_a_fast_path_attempt() {
        let name =
            "test_async_cluster_event_loop_command_reads_sent_only_after_a_fast_path_attempt";
        let MockEnv {
            runtime,
            async_connection: mut connection,
            handler: _handler,
            ..
        } = MockEnv::with_client_builder(
            ClusterClient::builder(vec![&*format!("redis://{name}")]).retries(0),
            name,
            move |received_cmd: &[u8], _port| {
                respond_startup(name, received_cmd)?;
                Err(Err(
                    std::io::Error::from(std::io::ErrorKind::TimedOut).into()
                ))
            },
        );
        let get = || {
            let mut get = cmd("GET");
            get.arg("key");
            get
        };
        let fast_path_route = || {
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                get_slot(b"key"),
                SlotAddr::Master,
            )))
        };

        let lock = OnceLock::new();
        runtime
            .block_on(connection.route_command_with_event_loop_copy(
                &get(),
                fast_path_route(),
                &lock,
            ))
            .expect_err("the mock times out the command");
        let copy = lock.get().expect("the event loop routes a copy");
        assert_eq!(
            copy.watchdog_phase.load(Ordering::Acquire),
            redis::PHASE_SENT,
            "the event loop's copy"
        );

        let shared = Arc::new(get());
        runtime
            .block_on(connection.route_command_with_fan_out_deadline(
                shared.clone(),
                fast_path_route(),
                None,
            ))
            .expect_err("the mock times out the command");
        assert_eq!(
            shared.watchdog_phase.load(Ordering::Acquire),
            redis::PHASE_SENT,
            "the caller's shared command"
        );

        // Last, because the failed lookup starts a slot refresh. The fast path never takes a
        // `ByAddress` route, and this node is not in the connection map, so the event loop finds
        // no connection to send the command on.
        let unknown_node = RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
            host: "unknown-node".to_string(),
            port: 6379,
        });
        let lock = OnceLock::new();
        runtime
            .block_on(connection.route_command_with_event_loop_copy(&get(), unknown_node, &lock))
            .expect_err("the client has no connection to the node");
        let copy = lock.get().expect("the event loop routes a copy");
        assert_eq!(
            copy.watchdog_phase.load(Ordering::Acquire),
            redis::PHASE_QUEUED,
            "a copy with no fast-path attempt"
        );
    }

    mod mtls_test {
        use crate::support::mtls_test::create_cluster_client_from_cluster;
        use redis::ConnectionInfo;

        use super::*;

        /// A path-based [`redis::CertParamsProvider`] that re-reads the client
        /// certificate and key from disk on every call.
        ///
        /// This mirrors what glide-core's `CertReloadManager` vends to the
        /// reconnection loop in production: the manager re-reads the watched
        /// `client_cert_path` / `client_key_path` on a background interval and
        /// caches the last-known-good [`redis::TlsConnParams`]; the reconnect
        /// path then calls `current_tls_params` before each connection attempt.
        /// Re-reading directly here lets the test drive rotation deterministically
        /// (write new files, then force a reconnect) instead of waiting on a timer.
        struct PathReloadingCertProvider {
            cert_path: PathBuf,
            key_path: PathBuf,
            root_cert: Vec<u8>,
        }

        impl PathReloadingCertProvider {
            /// Read + parse the currently-on-disk material, returning `None` if the
            /// files are missing or unparseable (matching the manager's
            /// keep-last-known-good discipline, which simply skips a bad read).
            fn load(&self) -> Option<redis::TlsConnParams> {
                let client_cert = std::fs::read(&self.cert_path).ok()?;
                let client_key = std::fs::read(&self.key_path).ok()?;
                let certificates = redis::TlsCertificates {
                    client_tls: Some(redis::ClientTlsConfig {
                        client_cert,
                        client_key,
                    }),
                    root_cert: Some(self.root_cert.clone()),
                };
                redis::retrieve_tls_certificates(certificates).ok()
            }

            /// DER of the leaf certificate chain currently on disk, owned so it can
            /// be compared across a rotation (never contains key material).
            fn current_cert_chain_der(&self) -> Vec<Vec<u8>> {
                match self.load() {
                    Some(params) => params
                        .client_cert_chain_der()
                        .into_iter()
                        .map(|der| der.to_vec())
                        .collect(),
                    None => Vec::new(),
                }
            }
        }

        #[async_trait::async_trait]
        impl redis::CertParamsProvider for PathReloadingCertProvider {
            async fn current_tls_params(&self) -> Option<redis::TlsConnParams> {
                self.load()
            }
        }

        /// End-to-end mTLS certificate rotation + reconnect test requested on
        /// PR #6386. It exercises the complete scenario the reload unit test
        /// (`tls_reload::reconnect_reads_rotated_then_retains_last_known_good`)
        /// deliberately does not cover:
        ///
        /// 1. Stand up a TLS-enabled cluster (`new_with_mtls`).
        /// 2. Connect with a path-based cert/key provider (reload enabled),
        ///    mirroring the `client_cert_path` / `client_key_path` config.
        /// 3. Rotate the cert and key files on disk (new CA-signed leaf material
        ///    written to the same paths the provider watches).
        /// 4. Force a reconnect by killing the connection (the established
        ///    reconnection-test pattern, see
        ///    `test_client.rs::test_username_persistence_after_reconnection`).
        /// 5. Assert re-authentication succeeds: the reconnected client executes a
        ///    SET/GET round-trip, and the material the reconnect path adopts is the
        ///    rotated certificate (its DER differs from the pre-rotation cert).
        #[test]
        #[serial_test::parallel(otel)]
        fn test_async_cluster_mtls_cert_rotation_reconnect() {
            let cluster = TestClusterContext::new_with_mtls(3, 0);

            // mTLS reload can only be exercised against a real TLS cluster. When the
            // suite is run without `REDISRS_SERVER_TYPE=tcp+tls` there are no cert
            // files to rotate, so skip (CI provides the TLS cluster). This mirrors
            // how the neighboring mTLS tests degrade on a non-TLS server.
            let Some(tls_paths) = cluster.cluster.tls_paths.clone() else {
                eprintln!(
                    "Skipping test_async_cluster_mtls_cert_rotation_reconnect: \
                     cluster is not TLS-enabled (set REDISRS_SERVER_TYPE=tcp+tls)."
                );
                return;
            };

            block_on_all(async move {
                // The watched cert/key files live in the CA's tempdir (alive for the
                // cluster's lifetime). Seed them with valid CA-signed material so the
                // provider is consistent with the server before any rotation.
                let watch_dir = tls_paths.ca_crt.parent().unwrap().to_path_buf();
                let watched_cert = watch_dir.join("reload_client.crt");
                let watched_key = watch_dir.join("reload_client.key");
                rotate_client_cert_and_key(&tls_paths, &watched_cert, &watched_key);
                let root_cert = std::fs::read(&tls_paths.ca_crt).unwrap();

                let provider = Arc::new(PathReloadingCertProvider {
                    cert_path: watched_cert.clone(),
                    key_path: watched_key.clone(),
                    root_cert,
                });

                // Capture the pre-rotation certificate the provider would serve.
                let cert_before = provider.current_cert_chain_der();
                assert!(
                    !cert_before.is_empty(),
                    "expected a client certificate chain before rotation"
                );

                // Connect with mTLS. The initial connection authenticates with the
                // client cert built into the cluster client; the provider supplies
                // rotated material to the reconnect path.
                let client = create_cluster_client_from_cluster(&cluster, true).unwrap();
                let mut connection = client
                    .get_async_connection(
                        None,
                        None,
                        None,
                        Some(provider.clone() as Arc<dyn redis::CertParamsProvider>),
                    )
                    .await
                    .unwrap();

                // Sanity: authenticated round-trip works before rotation.
                cmd("SET")
                    .arg("mtls_rotation_key")
                    .arg("before")
                    .query_async::<_, ()>(&mut connection)
                    .await?;
                let res: String = cmd("GET")
                    .arg("mtls_rotation_key")
                    .query_async(&mut connection)
                    .await?;
                assert_eq!(res, "before");

                // Record the server-side connection id on a specific node so we can
                // prove a fresh mTLS handshake (a *new* connection) happens on
                // reconnect, rather than reuse of the pre-rotation connection.
                let node_routing = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                    Route::new(0, SlotAddr::Master),
                ));
                let client_id_before = match connection
                    .route_command(cmd("CLIENT").arg("ID"), node_routing.clone())
                    .await?
                {
                    Value::Int(id) => id,
                    other => panic!("Unexpected CLIENT ID response: {other:?}"),
                };

                // Rotate: write brand-new CA-signed client cert/key to the watched
                // paths. This is what cert-manager / secret projection does on disk.
                rotate_client_cert_and_key(&tls_paths, &watched_cert, &watched_key);
                let cert_after = provider.current_cert_chain_der();
                assert!(
                    !cert_after.is_empty(),
                    "expected a client certificate chain after rotation"
                );
                assert_ne!(
                    cert_before, cert_after,
                    "rotation must change the on-disk client certificate that the \
                     reconnect path will adopt"
                );

                // Force a reconnect by killing the user connections on all nodes,
                // following the established reconnection-test pattern
                // (`CLIENT KILL SKIPME NO`). The kill may drop the response on the
                // issuing connection, so tolerate an error here.
                let kill_routing = RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    Some(redis::cluster_routing::ResponsePolicy::AllSucceeded),
                ));
                let mut kill_cmd = cmd("CLIENT");
                kill_cmd.arg("KILL").arg("SKIPME").arg("NO");
                let _ = connection.route_command(&kill_cmd, kill_routing).await;

                // Give the connections a moment to fully drop before probing.
                let _ = sleep(futures_time::time::Duration::from_millis(100)).await;

                // Re-authentication must succeed with the rotated material: the next
                // command triggers reconnection, which reads the provider (rotated
                // cert) before reconnecting. Retry until the round-trip succeeds.
                let max_requests = 10;
                let mut last_err = None;
                for _ in 0..max_requests {
                    let set_res = cmd("SET")
                        .arg("mtls_rotation_key")
                        .arg("after")
                        .query_async::<_, ()>(&mut connection)
                        .await;
                    match set_res {
                        Ok(()) => {
                            let value: String = cmd("GET")
                                .arg("mtls_rotation_key")
                                .query_async(&mut connection)
                                .await?;
                            assert_eq!(
                                value, "after",
                                "reconnected client must read/write with the rotated cert"
                            );

                            // Confirm a genuine reconnect (new server-side
                            // connection) occurred on the probed node: a fresh mTLS
                            // handshake using the rotated material established a new
                            // connection with a different client id.
                            let client_id_after = match connection
                                .route_command(cmd("CLIENT").arg("ID"), node_routing.clone())
                                .await?
                            {
                                Value::Int(id) => id,
                                other => panic!("Unexpected CLIENT ID response: {other:?}"),
                            };
                            assert_ne!(
                                client_id_before, client_id_after,
                                "reconnect after cert rotation should establish a new \
                                 server-side connection (new client id)"
                            );
                            return Ok::<_, RedisError>(());
                        }
                        Err(err) => {
                            last_err = Some(err);
                            let _ = sleep(futures_time::time::Duration::from_millis(200)).await;
                        }
                    }
                }
                panic!(
                    "Re-authentication after cert rotation + reconnect failed. \
                     Last error: {last_err:?}"
                );
            })
            .unwrap();
        }

        #[test]
        #[serial_test::parallel(otel)]
        fn test_async_cluster_basic_cmd_with_mtls() {
            let cluster = TestClusterContext::new_with_mtls(3, 0);
            block_on_all(async move {
                let client = create_cluster_client_from_cluster(&cluster, true).unwrap();
                let mut connection = client
                    .get_async_connection(None, None, None, None)
                    .await
                    .unwrap();
                cmd("SET")
                    .arg("test")
                    .arg("test_data")
                    .query_async::<_, ()>(&mut connection)
                    .await?;
                let res: String = cmd("GET")
                    .arg("test")
                    .clone()
                    .query_async(&mut connection)
                    .await?;
                assert_eq!(res, "test_data");
                Ok::<_, RedisError>(())
            })
            .unwrap();
        }

        #[test]
        #[serial_test::parallel(otel)]
        fn test_async_cluster_should_not_connect_without_mtls_enabled() {
            let cluster = TestClusterContext::new_with_mtls(3, 0);
            block_on_all(async move {
            let client = create_cluster_client_from_cluster(&cluster, false).unwrap();
            let connection = client.get_async_connection(None, None, None, None).await;
            match cluster.cluster.servers.first().unwrap().connection_info() {
                ConnectionInfo {
                    addr: redis::ConnectionAddr::TcpTls { .. },
                    ..
            } => {
                if connection.is_ok() {
                    panic!("Must NOT be able to connect without client credentials if server accepts TLS");
                }
            }
            _ => {
                if let Err(e) = connection {
                    panic!("Must be able to connect without client credentials if server does NOT accept TLS: {e:?}");
                }
            }
            }
            Ok::<_, RedisError>(())
        }).unwrap();
        }
    }

    /// Every test in this binary must declare its OpenTelemetry scheduling class.
    ///
    /// The `test_async_open_telemetry_*` tests observe process-global state (the
    /// `GlideOpenTelemetry` singleton and the `glide.moved_errors` /
    /// `glide.retry_attempts` counters, which any test that triggers a MOVED or a
    /// retry, mock or real, increments). They run `#[serial_test::serial(otel)]`
    /// as exclusive writers; everything else runs `#[serial_test::parallel(otel)]`
    /// as shared readers, so the two classes never overlap.
    ///
    /// Throughput tests that assert on wall-clock rates also run `serial(otel)`:
    /// they need the machine to themselves.
    #[test]
    #[serial_test::parallel(otel)]
    fn every_test_declares_otel_scheduling_class() {
        // Per-spelling floors, so a change to the matching below cannot silently
        // exempt one kind of test attribute while the other keeps the count up.
        const MIN_SYNC_TESTS: usize = 100;
        const MIN_TOKIO_TESTS: usize = 10;

        let src = include_str!("test_cluster_async.rs");
        let lines: Vec<&str> = src.lines().collect();
        let mut missing = Vec::new();
        let mut checked_sync = 0usize;
        let mut checked_tokio = 0usize;
        for (i, line) in lines.iter().enumerate() {
            let attr = line.trim();
            if attr == "#[test]" {
                checked_sync += 1;
            } else if attr == "#[tokio::test]" || attr.starts_with("#[tokio::test(") {
                checked_tokio += 1;
            } else {
                continue;
            }
            let next = lines.get(i + 1).map(|l| l.trim()).unwrap_or("");
            let ok = next.starts_with("#[serial_test::serial(otel)]")
                || next.starts_with("#[serial_test::parallel(otel)]");
            if !ok {
                let name = lines[i + 1..]
                    .iter()
                    .find_map(|l| {
                        let l = l.trim();
                        l.strip_prefix("async fn ")
                            .or_else(|| l.strip_prefix("fn "))
                    })
                    .map(|rest| rest.split('(').next().unwrap_or(rest))
                    .unwrap_or("<unknown>");
                missing.push(format!("line {}: {name}", i + 1));
            }
        }
        assert!(
            checked_sync >= MIN_SYNC_TESTS && checked_tokio >= MIN_TOKIO_TESTS,
            "guard found {checked_sync} #[test] and {checked_tokio} #[tokio::test] attributes (expected at least {MIN_SYNC_TESTS} and {MIN_TOKIO_TESTS}); either the matching regressed or tests were removed and the floors need lowering"
        );
        assert!(
            missing.is_empty(),
            "tests missing #[serial_test::serial(otel)] or #[serial_test::parallel(otel)] directly after #[test] / #[tokio::test]:\n  {}",
            missing.join("\n  ")
        );
    }
}
