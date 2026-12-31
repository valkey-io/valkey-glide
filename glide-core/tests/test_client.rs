// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

#[macro_export]
/// Compare `$expected` with `$actual`. This macro, will exit the test process
/// if the assertion fails. Unlike `assert_eq!` - this also works in tasks
macro_rules! async_assert_eq {
    ($expected:expr, $actual:expr) => {{
        if $actual != $expected {
            println!(
                "{}:{}: Expected: {:?} != Actual: {:?}",
                file!(),
                line!(),
                $actual,
                $expected
            );
            std::process::exit(1);
        }
    }};
}

#[cfg(test)]
pub(crate) mod shared_client_tests {
    use glide_core::Telemetry;
    use redis::{cluster_topology::get_slot, cmd};
    use std::collections::HashMap;

    use super::*;
    use glide_core::client::{Client, DEFAULT_RESPONSE_TIMEOUT};
    use glide_core::connection_request::ProtocolVersion;
    use redis::cluster_routing::{SingleNodeRoutingInfo, SlotAddr};
    use redis::{
        FromRedisValue, InfoDict, Pipeline, PipelineRetryStrategy, RedisConnectionInfo, Value,
        cluster_routing::{MultipleNodeRoutingInfo, Route, RoutingInfo},
    };
    use rstest::rstest;
    use utilities::BackingServer;
    use utilities::cluster::*;
    use utilities::*;

    /// Explicit pipeline timeout (in milliseconds) used by pipeline tests.
    ///
    /// These pipelines include commands that route to all primary nodes (e.g.
    /// `FLUSHALL`, `DBSIZE`). Under CI load (many tests running in parallel
    /// against a shared server) these multi-node operations can exceed the
    /// `DEFAULT_RESPONSE_TIMEOUT` (250ms), causing flaky timeouts. A higher,
    /// explicit timeout keeps these tests stable without affecting behaviour.
    const PIPELINE_TEST_TIMEOUT_MS: u32 = 10_000;

    #[cfg(feature = "iam_tests")]
    use glide_core::connection_request::{
        AuthenticationInfo, IamCredentials, ServiceType, TlsMode,
    };

    #[cfg(feature = "iam_tests")]
    const ELASTICACHE_CLUSTER_IAM_ENDPOINT: &str = "elasticache-cluster-iam.endpoint"; // Replace with your cluster endpoint
    #[cfg(feature = "iam_tests")]
    const ELASTICACHE_STANDALONE_IAM_ENDPOINT: &str = "elasticache-standalone-iam.endpoint"; // Replace with your standalone endpoint
    #[cfg(feature = "iam_tests")]
    const MEMORYDB_CLUSTER_IAM_ENDPOINT: &str = "memorydb-cluster-iam.endpoint"; // Replace with your cluster endpoint

    #[cfg(feature = "iam_tests")]
    const TEST_STANDALONE_NAME: &str = "test-standalone";

    // Import IAM test constants from constants module
    #[cfg(feature = "iam_tests")]
    use constants::{IAM_TEST_CLUSTER_NAME, IAM_TEST_REGION_US_EAST_1, IAM_USERNAME};

    struct TestBasics {
        server: BackingServer,
        client: Client,
    }

    async fn create_client(server: &BackingServer, configuration: TestConfiguration) -> Client {
        match server {
            BackingServer::Standalone(server) => {
                let connection_addr = server
                    .as_ref()
                    .map(|server| server.get_client_addr())
                    .unwrap_or(get_shared_server_address(configuration.use_tls));

                // TODO - this is a patch, handling the situation where the new server
                // still isn't available to connection. This should be fixed in [RedisServer].
                retry(|| async {
                    Client::new(
                        create_connection_request(
                            std::slice::from_ref(&connection_addr),
                            &configuration,
                        )
                        .into(),
                        None,
                    )
                    .await
                    .ok()
                })
                .await
            }
            BackingServer::Cluster(cluster) => {
                create_cluster_client(cluster.as_ref(), configuration).await
            }
        }
    }

    async fn setup_test_basics(use_cluster: bool, configuration: TestConfiguration) -> TestBasics {
        if use_cluster {
            let cluster_basics = cluster::setup_test_basics_internal(configuration).await;
            TestBasics {
                server: BackingServer::Cluster(cluster_basics.cluster),
                client: cluster_basics.client,
            }
        } else {
            let test_basics = utilities::setup_test_basics_internal(&configuration).await;
            let server = BackingServer::Standalone(test_basics.server);
            let client = create_client(&server, configuration).await;
            TestBasics { server, client }
        }
    }

    #[cfg(feature = "iam_tests")]
    fn setup_mock_aws_credentials() {
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test_access_key");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test_secret_key");
            std::env::set_var("AWS_SESSION_TOKEN", "test_session_token");
        }
    }

    #[cfg(feature = "iam_tests")]
    fn cleanup_mock_aws_credentials() {
        unsafe {
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
            std::env::remove_var("AWS_SESSION_TOKEN");
        }
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_send_set_and_get(
        #[values(false, true)] use_tls: bool,
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls,
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let key = generate_random_string(6);
            send_set_and_get(test_basics.client.clone(), key.to_string()).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_empty_command_is_rejected_and_later_replies_are_correct(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut empty = redis::Cmd::new();
            let err = test_basics
                .client
                .send_command(&mut empty, None)
                .await
                .expect_err("empty command must fail");
            assert_eq!(err.kind(), redis::ErrorKind::ClientError);

            for atomic in [false, true] {
                let mut pipeline = redis::Pipeline::new();
                if atomic {
                    pipeline.atomic();
                }
                pipeline.add_command(redis::cmd("PING"));
                pipeline.add_command(redis::Cmd::new());
                let result = if atomic {
                    test_basics
                        .client
                        .send_transaction(&pipeline, None, None, true)
                        .await
                } else {
                    test_basics
                        .client
                        .send_pipeline(
                            &pipeline,
                            None,
                            true,
                            None,
                            redis::PipelineRetryStrategy::default(),
                        )
                        .await
                };
                let err = result.expect_err("batch with an empty command must fail");
                assert_eq!(err.kind(), redis::ErrorKind::ClientError);
            }

            let prefix = generate_random_string(6);
            for i in 0..30 {
                send_set_and_get(test_basics.client.clone(), format!("{prefix}{i}")).await;
            }
        });
    }

    /// `EVAL` of a script that runs `INCR KEYS[1]` and then returns a table
    /// nested `depth` levels deep. The key routes it in a cluster, so the
    /// other commands on the same key share its connection.
    fn incr_and_return_nested(key: &str, depth: usize) -> redis::Cmd {
        let mut command = cmd("EVAL");
        command
            .arg(
                "redis.call('INCR', KEYS[1]) \
                 local t = 0 for i = 1, tonumber(ARGV[1]) do t = {t} end return t",
            )
            .arg(1)
            .arg(key)
            .arg(depth);
        command
    }

    /// Reads a counter that `incr_and_return_nested` increments.
    async fn counter(client: &mut glide_core::client::Client, key: &str) -> i64 {
        let mut get = cmd("GET");
        get.arg(key);
        match client.send_command(&mut get, None).await.unwrap() {
            Value::BulkString(b) => std::str::from_utf8(&b).unwrap().parse().unwrap(),
            other => panic!("expected a counter, got {other:?}"),
        }
    }

    /// A reply nested deeper than the parser's limit (100 levels) fails only
    /// its own request, with an error that is not retried: the script ran
    /// once. A request sent on the same connection at the same time gets its
    /// own reply, and the client keeps working. Before, the parse error closed
    /// the connection and failed every request in flight on it.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_too_deep_reply_fails_only_its_own_request(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let key = format!("{{{}}}", generate_random_string(6));
            let mut client = test_basics.client.clone();
            // So a GET that reaches the server before the first INCR still
            // reads a counter.
            client
                .send_command(cmd("SET").arg(&key).arg(0), None)
                .await
                .unwrap();

            for round in 1..=10 {
                let mut deep_client = test_basics.client.clone();
                let mut get_client = test_basics.client.clone();
                let mut deep = incr_and_return_nested(&key, 101);
                let mut get = cmd("GET");
                get.arg(&key);
                let (deep, get) = futures::join!(
                    deep_client.send_command(&mut deep, None),
                    get_client.send_command(&mut get, None)
                );
                let err = deep.expect_err("a reply 101 levels deep must fail");
                assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
                assert!(
                    err.to_string()
                        .contains("the command ran on the server, but its reply nests"),
                    "{err}"
                );
                // The counter, as it stood before or after this round's INCR.
                assert!(matches!(get, Ok(Value::BulkString(_))), "{get:?}");
                assert_eq!(counter(&mut client, &key).await, round, "sent once");
            }

            let mut within = incr_and_return_nested(&key, 100);
            let mut value = client.send_command(&mut within, None).await.unwrap();
            for _ in 0..100 {
                let Value::Array(mut items) = value else {
                    panic!("expected an array, got {value:?}");
                };
                value = items.pop().unwrap();
            }
            assert_eq!(value, Value::Int(0));
        });
    }

    /// In a batch, a too-deep reply fails the whole batch, though the batch's
    /// other commands ran, even with `raise_on_error` off; in a cluster, every
    /// command of the batch sent to that node gets the error. A batch with
    /// `retry_connection_error` isn't sent again, nor with `retry_server_error`:
    /// the error is not retried. A transaction's `EXEC` reply
    /// adds one level, so a script reply 100 deep fails inside one, after the
    /// transaction committed.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_too_deep_reply_fails_its_whole_batch(
        #[values(false, true)] use_cluster: bool,
        #[values(false, true)] retry_server_error: bool,
    ) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let key = format!("{{{}}}", generate_random_string(6));
            let mut client = test_basics.client.clone();

            let mut pipeline = redis::Pipeline::new();
            pipeline.add_command(incr_and_return_nested(&key, 101));
            pipeline.add_command(incr_and_return_nested(&key, 1));
            let retry = redis::PipelineRetryStrategy {
                retry_server_error,
                retry_connection_error: true,
            };
            let result = client
                .send_pipeline(&pipeline, None, false, None, retry)
                .await;
            let errors: Vec<redis::RedisError> = if use_cluster {
                let Ok(Value::Array(replies)) = result else {
                    panic!("expected an error per command, got {result:?}");
                };
                replies
                    .into_iter()
                    .map(|reply| match reply {
                        Value::ServerError(err) => err.into(),
                        other => panic!("expected an error, got {other:?}"),
                    })
                    .collect()
            } else {
                vec![result.expect_err("a batch holding a too-deep reply fails")]
            };
            for err in &errors {
                assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
            }
            assert_eq!(counter(&mut client, &key).await, 2, "both ran, once");

            let mut transaction = redis::Pipeline::new();
            transaction.atomic();
            transaction.add_command(incr_and_return_nested(&key, 100));
            let err = client
                .send_transaction(&transaction, None, None, false)
                .await
                .expect_err("EXEC adds a level");
            assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
            assert_eq!(counter(&mut client, &key).await, 3, "the transaction ran");

            let mut ping = cmd("PING");
            assert_eq!(
                client.send_command(&mut ping, None).await.unwrap(),
                Value::SimpleString("PONG".to_string())
            );
        });
    }

    /// Waits until `client` answers a `PING`, so a test reads the connection
    /// the client uses from now on, even where the client replaced it.
    async fn wait_until_ready(client: &Client) {
        retry(|| async {
            let mut c = client.clone();
            c.send_command(&mut cmd("PING"), None).await.ok()
        })
        .await;
    }

    /// Pauses every client on every node for `millis`, so a command sent next
    /// outlasts the default request timeout and runs once the pause ends.
    async fn pause_all_clients(server: &BackingServer, millis: u32) {
        let mut admin = create_client(
            server,
            TestConfiguration {
                shared_server: true,
                ..Default::default()
            },
        )
        .await;
        let mut pause = cmd("CLIENT");
        pause.arg("PAUSE").arg(millis).arg("ALL");
        let all_nodes = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None));
        admin
            .send_command(&mut pause, Some(all_nodes))
            .await
            .unwrap();
    }

    /// How a batch fails as a whole, though the server ran its commands.
    #[derive(Clone, Copy, Debug)]
    enum WholeBatchFailure {
        /// A reply nested deeper than the parser's limit.
        TooDeepReply,
        /// The batch timeout, while a `CLIENT PAUSE` holds the batch.
        Timeout,
    }

    /// The values of `fields` in a `CLIENT INFO` line.
    fn client_info_fields<'a, const N: usize>(info: &'a str, fields: [&str; N]) -> [&'a str; N] {
        fields.map(|field| {
            info.split_whitespace()
                .find_map(|pair| pair.strip_prefix(field)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("no {field}= field in {info}"))
        })
    }

    /// A batch that fails as a whole (a reply nested too deeply, a timeout) has
    /// no replies to record its connection-state changes from, though the
    /// server ran them. In a cluster a too-deep reply fails only that node's
    /// part of the batch, so the `SELECT` sent to every node gets an error
    /// reply instead. Either way the connections go back to the state the
    /// client recorded, which reconnects also use: database 3 and the
    /// configured name. A `SELECT` sent before the batch opens a raw `MULTI`
    /// ran too, so the connection is replaced although the `MULTI` is open. A
    /// cluster's raw `MULTI` holds back a `CLIENT SETNAME` only on the node it
    /// is open on, so every node's connections are replaced too.
    #[rstest]
    #[case::reset_too_deep(&["RESET"], WholeBatchFailure::TooDeepReply, false, false)]
    #[case::client_setname_timeout(&["CLIENT SETNAME changed"], WholeBatchFailure::Timeout, false, false)]
    #[case::select_then_raw_multi_timeout(&["SELECT 5", "MULTI"], WholeBatchFailure::Timeout, false, false)]
    #[case::select_too_deep_transaction(&["SELECT 5"], WholeBatchFailure::TooDeepReply, true, false)]
    #[case::cluster_select_too_deep(&["SELECT 5"], WholeBatchFailure::TooDeepReply, false, true)]
    #[case::cluster_select_timeout(&["SELECT 5"], WholeBatchFailure::Timeout, false, true)]
    #[case::cluster_raw_multi_then_setname_timeout(&["MULTI", "CLIENT SETNAME changed"], WholeBatchFailure::Timeout, false, true)]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_batch_that_fails_as_a_whole_keeps_the_recorded_state(
        #[case] change: &'static [&'static str],
        #[case] failure: WholeBatchFailure,
        #[case] atomic: bool,
        #[case] use_cluster: bool,
    ) {
        block_on_all(async move {
            if use_cluster {
                // Cluster multi-DB requires Valkey 9.0+. Check version with a db=0 client
                // before attempting to create a db=3 client.
                let mut version_check = setup_test_basics(
                    true,
                    TestConfiguration {
                        shared_server: true,
                        ..Default::default()
                    },
                )
                .await;
                if !version_greater_or_equal(&mut version_check.client, "9.0.0").await {
                    return;
                }
            }
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    database_id: 3,
                    client_name: Some("r8380".to_string()),
                    ..Default::default()
                },
            )
            .await;
            let mut client = test_basics.client.clone();
            let nodes = client_infos(&mut client).await.len();

            let key = format!("{{{}}}", generate_random_string(6));
            let mut pipeline = redis::Pipeline::new();
            if atomic {
                pipeline.atomic();
            }
            for command in change {
                let args: Vec<&str> = command.split(' ').collect();
                pipeline.add_command(cmd(args[0]).arg(&args[1..]).clone());
            }
            let timeout = match failure {
                WholeBatchFailure::TooDeepReply => {
                    // EXEC adds a level.
                    pipeline.add_command(incr_and_return_nested(&key, 101 - atomic as usize));
                    None
                }
                WholeBatchFailure::Timeout => {
                    pause_all_clients(&test_basics.server, 500).await;
                    pipeline.add_command(cmd("PING"));
                    // The default request timeout, which the pause outlasts. The
                    // cluster test client has a longer one.
                    Some(DEFAULT_RESPONSE_TIMEOUT.as_millis() as u32)
                }
            };
            let result = if atomic {
                client
                    .send_transaction(&pipeline, None, timeout, false)
                    .await
            } else {
                client
                    .send_pipeline(
                        &pipeline,
                        None,
                        false,
                        timeout,
                        PipelineRetryStrategy::default(),
                    )
                    .await
            };
            match (failure, use_cluster) {
                (WholeBatchFailure::TooDeepReply, true) => {
                    let Ok(Value::Array(replies)) = &result else {
                        panic!("expected an error reply per command, got {result:?}");
                    };
                    assert!(
                        matches!(&replies[0], Value::ServerError(error)
                            if redis::RedisError::from(error.clone()).is_too_deep_reply()),
                        "{replies:?}"
                    );
                }
                (WholeBatchFailure::TooDeepReply, false) => {
                    assert!(
                        result.as_ref().is_err_and(|e| e.is_too_deep_reply()),
                        "{result:?}"
                    )
                }
                (WholeBatchFailure::Timeout, _) => {
                    assert!(result.as_ref().is_err_and(|e| e.is_timeout()), "{result:?}")
                }
            }
            wait_until_ready(&client).await;
            let infos = client_infos(&mut client).await;
            assert_eq!(infos.len(), nodes, "{infos:?}");
            for info in &infos {
                assert_eq!(
                    client_info_fields(info, ["db", "name"]),
                    ["3", "r8380"],
                    "{info}"
                );
            }
            // The new connections have no MULTI, so the client doesn't refuse a
            // typed graph call as if one were open.
            let query = glide_core::graph::GraphQuery::new(
                glide_core::graph::GraphQueryKind::Query,
                "g",
                "RETURN 1",
            )
            .unwrap();
            let graph = client.send_graph_command(&query, None).await;
            assert!(
                !graph
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains("while a raw MULTI is open")),
                "{graph:?}"
            );
        });
    }

    /// Why a failed batch's connection-state change is known not to have run.
    #[derive(Clone, Copy, Debug)]
    enum NotRun {
        /// `EXEC` aborted the transaction: it queued an unknown command.
        AbortedTransaction,
        /// Every cluster node rejected the batch's `SELECT 99`.
        RejectedSelect,
        /// The batch timed out inside a raw `MULTI`, which only queued it.
        QueuedInRawMulti,
    }

    /// A batch whose connection-state change didn't run leaves nothing
    /// unknown, so the client keeps its connections, and with them a raw
    /// `MULTI` that queued the batch.
    #[rstest]
    #[case::aborted_transaction(NotRun::AbortedTransaction, false)]
    #[case::cluster_select_rejected(NotRun::RejectedSelect, true)]
    #[case::queued_in_raw_multi(NotRun::QueuedInRawMulti, false)]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_batch_whose_state_change_did_not_run_keeps_its_connections(
        #[case] not_run: NotRun,
        #[case] use_cluster: bool,
    ) {
        block_on_all(async move {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut client = test_basics.client.clone();
            let connection_ids = |infos: Vec<String>| {
                let mut ids: Vec<String> = infos
                    .iter()
                    .map(|info| client_info_fields(info, ["id"])[0].to_string())
                    .collect();
                ids.sort();
                ids
            };
            let before = connection_ids(client_infos(&mut client).await);

            let mut pipeline = redis::Pipeline::new();
            match not_run {
                NotRun::AbortedTransaction => {
                    pipeline.atomic();
                    pipeline.add_command(cmd("SELECT").arg(5).clone());
                    pipeline.add_command(cmd("R8380-NO-SUCH-COMMAND"));
                    let err = client
                        .send_transaction(&pipeline, None, None, false)
                        .await
                        .expect_err("EXEC aborts the transaction");
                    assert!(err.to_string().contains("unknown command"), "{err:?}");
                }
                NotRun::RejectedSelect => {
                    pipeline.add_command(cmd("SELECT").arg(99).clone());
                    let result = client
                        .send_pipeline(
                            &pipeline,
                            None,
                            false,
                            None,
                            PipelineRetryStrategy::default(),
                        )
                        .await;
                    assert!(
                        matches!(&result, Ok(Value::Array(replies))
                            if matches!(replies[0], Value::ServerError(_))),
                        "{result:?}"
                    );
                }
                NotRun::QueuedInRawMulti => {
                    client.send_command(&mut cmd("MULTI"), None).await.unwrap();
                    pause_all_clients(&test_basics.server, 500).await;
                    pipeline.add_command(cmd("CLIENT").arg("SETNAME").arg("changed").clone());
                    pipeline.add_command(cmd("PING"));
                    let result = client
                        .send_pipeline(
                            &pipeline,
                            None,
                            false,
                            Some(DEFAULT_RESPONSE_TIMEOUT.as_millis() as u32),
                            PipelineRetryStrategy::default(),
                        )
                        .await;
                    assert!(result.as_ref().is_err_and(|e| e.is_timeout()), "{result:?}");
                    wait_until_ready(&client).await;
                    // "DISCARD without MULTI" on a new connection.
                    client
                        .send_command(&mut cmd("DISCARD"), None)
                        .await
                        .expect("the raw MULTI is still open");
                }
            }
            assert_eq!(connection_ids(client_infos(&mut client).await), before);
        });
    }

    /// How a single connection-state command fails after it may have run.
    #[derive(Clone, Copy, Debug)]
    enum FailedChange {
        /// The request timeout, while a `CLIENT PAUSE` holds the command.
        Timeout,
        /// The same inside a raw `MULTI`, for `RESET`, which runs at once.
        TimeoutInRawMulti,
        /// One cluster node's ACL denies `SELECT 5`, which the other nodes run.
        RejectedByOneNode,
    }

    /// The ACL rules for the default user on one node: `SELECT` only to the
    /// recorded database 3, or to database 0, which the test client set-up uses.
    const SELECT_3_ONLY: &[&str] = &["SETUSER", "default", "-select", "+select|0", "+select|3"];

    /// A client on database 3 with the default request timeout, which the
    /// pause in `fail_state_change` outlasts; the cluster test client has a
    /// longer one. `None` below Valkey 9.0 for a cluster, which has only
    /// database 0 there.
    async fn setup_db3_client(
        use_cluster: bool,
        client_side_cache: Option<glide_core::connection_request::ClientSideCache>,
    ) -> Option<TestBasics> {
        if use_cluster {
            // Check the version with a db=0 client before creating a db=3 client.
            let mut version_check = setup_test_basics(
                true,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            if !version_greater_or_equal(&mut version_check.client, "9.0.0").await {
                return None;
            }
        }
        Some(
            setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    database_id: 3,
                    client_name: Some("r8419".to_string()),
                    request_timeout: Some(DEFAULT_RESPONSE_TIMEOUT.as_millis() as u32),
                    client_side_cache,
                    ..Default::default()
                },
            )
            .await,
        )
    }

    /// Sends `command` from `test_basics.client` so that it fails as `failure`
    /// says, after it may have run.
    async fn fail_state_change(test_basics: &TestBasics, command: &str, failure: FailedChange) {
        let mut client = test_basics.client.clone();
        let args: Vec<&str> = command.split(' ').collect();
        let mut change = cmd(args[0]);
        change.arg(&args[1..]);
        match failure {
            FailedChange::Timeout | FailedChange::TimeoutInRawMulti => {
                if matches!(failure, FailedChange::TimeoutInRawMulti) {
                    client.send_command(&mut cmd("MULTI"), None).await.unwrap();
                }
                pause_all_clients(&test_basics.server, 500).await;
                let result = client.send_command(&mut change, None).await;
                assert!(result.as_ref().is_err_and(|e| e.is_timeout()), "{result:?}");
            }
            FailedChange::RejectedByOneNode => {
                let one_node = || {
                    Some(RoutingInfo::SingleNode(
                        SingleNodeRoutingInfo::SpecificNode(Route::new(16000, SlotAddr::Master)),
                    ))
                };
                let mut acl = cmd("ACL");
                acl.arg(SELECT_3_ONLY);
                client.send_command(&mut acl, one_node()).await.unwrap();
                let result = client.send_command(&mut change, None).await;
                // Before any assertion, so the shared cluster gets its ACL back.
                let mut restore = cmd("ACL");
                restore.arg(&["SETUSER", "default", "+select"]);
                client.send_command(&mut restore, one_node()).await.unwrap();
                assert!(
                    result
                        .as_ref()
                        .is_err_and(|e| e.kind() == redis::ErrorKind::PermissionDenied),
                    "{result:?}"
                );
            }
        }
        wait_until_ready(&client).await;
    }

    /// A `SELECT` or `RESET` that fails may still have run on a connection it
    /// was sent to (#8419): a timeout leaves the outcome unknown on every node,
    /// and one cluster node rejecting a `SELECT` doesn't stop the others from
    /// running it. The connections then go back to the state the client
    /// recorded, which reconnects also use: database 3, the configured name
    /// and RESP3 (which `RESET` changes to RESP2).
    #[rstest]
    #[case::select_timeout("SELECT 5", FailedChange::Timeout, false)]
    #[case::reset_timeout("RESET", FailedChange::Timeout, false)]
    #[case::reset_timeout_in_raw_multi("RESET", FailedChange::TimeoutInRawMulti, false)]
    #[case::cluster_select_timeout("SELECT 5", FailedChange::Timeout, true)]
    #[case::cluster_select_rejected_by_one_node("SELECT 5", FailedChange::RejectedByOneNode, true)]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_connection_state_command_that_fails_keeps_the_recorded_state(
        #[case] command: &'static str,
        #[case] failure: FailedChange,
        #[case] use_cluster: bool,
    ) {
        block_on_all(async move {
            let Some(test_basics) = setup_db3_client(use_cluster, None).await else {
                return;
            };
            let mut client = test_basics.client.clone();
            let nodes = client_infos(&mut client).await.len();
            fail_state_change(&test_basics, command, failure).await;
            // `CLIENT INFO` has no `resp` field before Redis 7.0. There a
            // `RESET` still shows in the database and the name.
            let has_resp = version_greater_or_equal(&mut client, "7.0.0").await;
            let infos = client_infos(&mut client).await;
            assert_eq!(infos.len(), nodes, "{infos:?}");
            for info in &infos {
                assert_eq!(
                    client_info_fields(info, ["db", "name"]),
                    ["3", "r8419"],
                    "{info}"
                );
                if has_resp {
                    assert_eq!(client_info_fields(info, ["resp"]), ["3"], "{info}");
                }
            }
        });
    }

    /// When every node stalls, a cluster command that times out returns after
    /// about twice the request timeout rather than after the connection
    /// timeout (2 s): the client waits for each node's new connection for at
    /// most the request timeout.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_state_command_that_times_out_returns_before_the_connection_timeout() {
        block_on_all(async move {
            let Some(test_basics) = setup_db3_client(true, None).await else {
                return;
            };
            let mut client = test_basics.client.clone();
            pause_all_clients(&test_basics.server, 3000).await;
            let started = std::time::Instant::now();
            let result = client.send_command(cmd("SELECT").arg(5), None).await;
            let elapsed = started.elapsed();
            assert!(result.as_ref().is_err_and(|e| e.is_timeout()), "{result:?}");
            assert!(
                elapsed < std::time::Duration::from_millis(1500),
                "{elapsed:?}"
            );
            wait_until_ready(&client).await;
        });
    }

    /// Reads in the window after a failed `SELECT` that may have run can cache
    /// another database's values, so the client-side cache is flushed, after a
    /// timeout and after a cluster node rejects the `SELECT`. A TTL-only cache
    /// has no tracking connection whose close would flush it.
    #[rstest]
    #[case::select_timeout(FailedChange::Timeout, false)]
    #[case::cluster_select_rejected_by_one_node(FailedChange::RejectedByOneNode, true)]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_connection_state_command_that_fails_flushes_the_client_side_cache(
        #[case] failure: FailedChange,
        #[case] use_cluster: bool,
    ) {
        use glide_core::connection_request::ClientSideCache;
        block_on_all(async move {
            let cache = ClientSideCache {
                cache_id: format!("r8419-{}", generate_random_string(6)).into(),
                max_cache_kb: 1024,
                server_assisted: false,
                ..Default::default()
            };
            let Some(test_basics) = setup_db3_client(use_cluster, Some(cache)).await else {
                return;
            };
            let mut client = test_basics.client.clone();
            let key = generate_random_string(6);
            client
                .send_command(cmd("SET").arg(&key).arg("db3"), None)
                .await
                .unwrap();
            client
                .send_command(cmd("GET").arg(&key), None)
                .await
                .unwrap();
            assert_eq!(client.cache_entry_count().unwrap(), Value::Int(1));
            fail_state_change(&test_basics, "SELECT 5", failure).await;
            assert_eq!(client.cache_entry_count().unwrap(), Value::Int(0));
        });
    }

    /// A raw `MULTI` on a cluster client is open on one node, which only queues
    /// a `SELECT` sent to every node. When another node rejects that `SELECT`,
    /// the client adds nothing to the transaction: `EXEC` returns the one reply
    /// of the one `SELECT` queued.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_select_rejected_in_a_raw_multi_adds_nothing_to_it() {
        block_on_all(async move {
            let mut version_check = setup_test_basics(
                true,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            if !version_greater_or_equal(&mut version_check.client, "9.0.0").await {
                return;
            }
            let test_basics = setup_test_basics(
                true,
                TestConfiguration {
                    shared_server: true,
                    database_id: 3,
                    ..Default::default()
                },
            )
            .await;
            let mut client = test_basics.client.clone();
            let on_slot = |slot| {
                Some(RoutingInfo::SingleNode(
                    SingleNodeRoutingInfo::SpecificNode(Route::new(slot, SlotAddr::Master)),
                ))
            };
            client
                .send_command(&mut cmd("MULTI"), on_slot(0))
                .await
                .unwrap();
            let mut acl = cmd("ACL");
            acl.arg(SELECT_3_ONLY);
            client.send_command(&mut acl, on_slot(16000)).await.unwrap();
            let result = client.send_command(cmd("SELECT").arg(5), None).await;
            // Before any assertion, so the shared cluster gets its ACL back.
            let mut restore = cmd("ACL");
            restore.arg(&["SETUSER", "default", "+select"]);
            client
                .send_command(&mut restore, on_slot(16000))
                .await
                .unwrap();
            assert!(
                result
                    .as_ref()
                    .is_err_and(|e| e.kind() == redis::ErrorKind::PermissionDenied),
                "{result:?}"
            );
            let exec = client.send_command(&mut cmd("EXEC"), on_slot(0)).await;
            assert_eq!(exec, Ok(Value::Array(vec![Value::Okay])));
        });
    }

    /// Why a failed connection-state command is known not to have run.
    #[derive(Clone, Copy, Debug)]
    enum ChangeNotRun {
        /// Every node it went to rejected `SELECT 99`.
        Rejected,
        /// It timed out inside a raw `MULTI`, which only queued it.
        QueuedInRawMulti,
    }

    /// A connection-state command that failed without running changed nothing,
    /// so the client keeps its connections, and with them a raw `MULTI` that
    /// queued it. On a cluster, every node rejecting `SELECT 99` costs one
    /// `SELECT` of the recorded database, not new connections.
    #[rstest]
    #[case::rejected(ChangeNotRun::Rejected, false)]
    #[case::cluster_rejected(ChangeNotRun::Rejected, true)]
    #[case::queued_in_raw_multi(ChangeNotRun::QueuedInRawMulti, false)]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_connection_state_command_that_did_not_run_keeps_its_connections(
        #[case] not_run: ChangeNotRun,
        #[case] use_cluster: bool,
    ) {
        block_on_all(async move {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    request_timeout: Some(DEFAULT_RESPONSE_TIMEOUT.as_millis() as u32),
                    ..Default::default()
                },
            )
            .await;
            let mut client = test_basics.client.clone();
            let ids = |infos: Vec<String>| {
                let mut ids: Vec<String> = infos
                    .iter()
                    .map(|info| client_info_fields(info, ["id", "db"]).join(" "))
                    .collect();
                ids.sort();
                ids
            };
            let before = ids(client_infos(&mut client).await);
            match not_run {
                ChangeNotRun::Rejected => {
                    let result = client.send_command(cmd("SELECT").arg(99), None).await;
                    assert!(
                        result
                            .as_ref()
                            .is_err_and(|e| e.kind() == redis::ErrorKind::ResponseError),
                        "{result:?}"
                    );
                }
                ChangeNotRun::QueuedInRawMulti => {
                    client.send_command(&mut cmd("MULTI"), None).await.unwrap();
                    pause_all_clients(&test_basics.server, 500).await;
                    let result = client.send_command(cmd("SELECT").arg(5), None).await;
                    assert!(result.as_ref().is_err_and(|e| e.is_timeout()), "{result:?}");
                    wait_until_ready(&client).await;
                    // "DISCARD without MULTI" on a new connection.
                    client
                        .send_command(&mut cmd("DISCARD"), None)
                        .await
                        .expect("the raw MULTI is still open");
                }
            }
            assert_eq!(ids(client_infos(&mut client).await), before);
        });
    }

    /// Too-deep replies don't count against the client-wide circuit breaker,
    /// and neither do the requests that share their connection: those get
    /// their own replies. Before, the reset failed those requests with
    /// `FatalReceiveError` or `FatalSendError`, which the breaker counts.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_too_deep_reply_does_not_trip_the_circuit_breaker() {
        block_on_all(async {
            let mut request = create_connection_request(
                &[get_shared_server_address(false)],
                &TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            );
            // Any counted error trips it.
            request.client_circuit_breaker = protobuf::MessageField::some(
                glide_core::connection_request::ClientCircuitBreakerConfig {
                    window_size_ms: 60_000,
                    failure_rate_threshold: 0.01,
                    min_errors: 1,
                    open_timeout_ms: 60_000,
                    count_timeouts: false,
                    consecutive_successes: 1,
                    ..Default::default()
                },
            );
            let client = Client::new(request.into(), None)
                .await
                .expect("client with a circuit breaker");
            let key = format!("{{{}}}", generate_random_string(6));
            // So a GET that reaches the server before the first INCR still
            // reads a counter.
            client
                .clone()
                .send_command(cmd("SET").arg(&key).arg(0), None)
                .await
                .unwrap();

            for _ in 0..10 {
                let mut deep_client = client.clone();
                let mut deep = incr_and_return_nested(&key, 101);
                let gets = (0..10).map(|_| {
                    let mut get_client = client.clone();
                    let key = key.clone();
                    async move { get_client.send_command(cmd("GET").arg(&key), None).await }
                });
                let (deep, gets) = futures::join!(
                    deep_client.send_command(&mut deep, None),
                    futures::future::join_all(gets)
                );
                let err = deep.expect_err("a reply 101 levels deep must fail");
                assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
                for get in gets {
                    assert!(matches!(get, Ok(Value::BulkString(_))), "{get:?}");
                }
                wait_until_ready(&client).await;
            }
            assert!(
                client.is_circuit_breaker_healthy(),
                "no error was counted, so the breaker stays closed"
            );
        });
    }

    /// Connection state that GLIDE doesn't restore on reconnect survives a
    /// too-deep reply to a command that doesn't change connection state: a
    /// `WATCH` still guards the next transaction. Before, the reset dropped it,
    /// and the transaction ran unguarded.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_too_deep_reply_keeps_the_connection_state() {
        block_on_all(async {
            let test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut client = test_basics.client.clone();
            let mut admin = create_client(
                &test_basics.server,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let tag = generate_random_string(6);
            let watched = format!("{{{tag}}}:watched");
            let deep_key = format!("{{{tag}}}:deep");

            client
                .send_command(cmd("WATCH").arg(&watched), None)
                .await
                .expect("WATCH");
            let mut deep = incr_and_return_nested(&deep_key, 101);
            let err = client
                .send_command(&mut deep, None)
                .await
                .expect_err("a reply 101 levels deep must fail");
            assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
            wait_until_ready(&client).await;
            admin
                .send_command(cmd("SET").arg(&watched).arg("changed"), None)
                .await
                .expect("change the watched key from another connection");
            let mut transaction = redis::Pipeline::new();
            transaction.atomic();
            transaction.add_command({
                let mut set = cmd("SET");
                set.arg(format!("{{{tag}}}:other")).arg("v");
                set
            });
            let exec = client
                .send_transaction(&transaction, None, None, false)
                .await
                .expect("EXEC");
            assert_eq!(exec, Value::Nil, "the WATCH still aborts the transaction");
        });
    }

    /// The ID of `client`'s connection, which changes when it reconnects.
    async fn connection_id(client: &mut Client) -> Value {
        client
            .send_command(cmd("CLIENT").arg("ID"), None)
            .await
            .expect("CLIENT ID")
    }

    /// A RESP3 subscription on the same connection survives a too-deep reply to
    /// a single command:
    /// the connection isn't replaced, and a message published right after the
    /// failed request arrives. Before, the reset dropped the subscription until
    /// the client reconnected and subscribed again, so a message published in
    /// between reached no subscriber and was lost.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_too_deep_reply_keeps_a_resp3_subscription() {
        use glide_core::connection_request::{PubSubChannelsOrPatterns, PubSubSubscriptions};
        block_on_all(async {
            let test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut publisher = test_basics.client.clone();
            let channel = format!("r0b-channel-{}", generate_random_string(6));

            let mut request = create_connection_request(
                &[get_shared_server_address(false)],
                &TestConfiguration {
                    shared_server: true,
                    protocol: ProtocolVersion::RESP3,
                    ..Default::default()
                },
            );
            let mut exact = PubSubChannelsOrPatterns::new();
            exact
                .channels_or_patterns
                .push(channel.as_bytes().to_vec().into());
            let mut subscriptions = PubSubSubscriptions::new();
            subscriptions.channels_or_patterns_by_type.insert(0, exact);
            request.pubsub_subscriptions = protobuf::MessageField::some(subscriptions);
            let (push_tx, mut push_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut client = Client::new(request.into(), Some(push_tx))
                .await
                .expect("subscribed client");

            // Wait until the server counts the subscriber.
            retry(|| async {
                let mut publisher = publisher.clone();
                let receivers = publisher
                    .send_command(cmd("PUBLISH").arg(&channel).arg("ready"), None)
                    .await
                    .ok()?;
                (receivers == Value::Int(1)).then_some(())
            })
            .await;
            let id_before = connection_id(&mut client).await;
            while push_rx.try_recv().is_ok() {}

            let mut deep = incr_and_return_nested(&generate_random_string(6), 101);
            let err = client
                .send_command(&mut deep, None)
                .await
                .expect_err("a reply 101 levels deep must fail");
            assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
            let receivers = publisher
                .send_command(cmd("PUBLISH").arg(&channel).arg("after"), None)
                .await
                .expect("PUBLISH");
            assert_eq!(receivers, Value::Int(1), "still subscribed");

            let after = Value::BulkString(b"after".to_vec().into());
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let push = push_rx.recv().await.expect("push channel open");
                    if push.kind == redis::PushKind::Message && push.data.last() == Some(&after) {
                        break;
                    }
                }
            })
            .await
            .expect("the message published right after the failed request arrives");
            assert_eq!(
                connection_id(&mut client).await,
                id_before,
                "same connection"
            );
        });
    }

    /// A server-assisted client-side cache survives a too-deep reply to a single
    /// command on its tracking connection: the entry stays and is served without a `GET` to
    /// the server, and invalidations still arrive. Before, the connection
    /// closed and the cache was flushed, since invalidations stop with it.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_too_deep_reply_keeps_the_server_assisted_cache() {
        use glide_core::connection_request::ClientSideCache;
        block_on_all(async {
            // One caching client only: `setup_test_basics` also builds a client
            // from the same configuration, which would share this cache and
            // deliver invalidations on its own tracking connection.
            let server = BackingServer::Standalone(None);
            let mut client = create_client(
                &server,
                TestConfiguration {
                    shared_server: true,
                    protocol: ProtocolVersion::RESP3,
                    client_side_cache: Some(ClientSideCache {
                        cache_id: format!("r0b-{}", generate_random_string(6)).into(),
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
            let mut writer = create_client(
                &server,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let key = format!("r0b-cached-{}", generate_random_string(6));
            writer
                .send_command(cmd("SET").arg(&key).arg("v1"), None)
                .await
                .expect("SET");
            client
                .send_command(cmd("CONFIG").arg("RESETSTAT"), None)
                .await
                .expect("CONFIG RESETSTAT");
            let v1 = Value::BulkString(b"v1".to_vec().into());
            assert_eq!(
                client.send_command(cmd("GET").arg(&key), None).await,
                Ok(v1.clone())
            );
            assert_eq!(client.cache_entry_count().unwrap(), Value::Int(1));

            let mut deep = incr_and_return_nested(&generate_random_string(6), 101);
            let err = client
                .send_command(&mut deep, None)
                .await
                .expect_err("a reply 101 levels deep must fail");
            assert_eq!(err.kind(), redis::ErrorKind::ResponseError, "{err:?}");
            wait_until_ready(&client).await;
            assert_eq!(
                client.cache_entry_count().unwrap(),
                Value::Int(1),
                "the cache is not flushed"
            );
            assert_eq!(
                client.send_command(cmd("GET").arg(&key), None).await,
                Ok(v1)
            );
            assert_command_count(&mut client, "GET", 1, false).await;

            writer
                .send_command(cmd("SET").arg(&key).arg("v2"), None)
                .await
                .expect("SET");
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while client.cache_entry_count().unwrap() != Value::Int(0) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the invalidation still arrives on the tracking connection");
            assert_eq!(
                client.send_command(cmd("GET").arg(&key), None).await,
                Ok(Value::BulkString(b"v2".to_vec().into()))
            );
        });
    }

    /// `send_command` borrows the caller's `Cmd` instead of cloning it, and the
    /// clone was what reset the watchdog fields the timeout diagnostics read. A
    /// reused `Cmd` must still start every send as Queued with zero retries.
    /// Both clients mark the caller's `Cmd` as Sent while sending (the cluster
    /// client on its caller-task fast path, which a single-key command takes on
    /// a healthy cluster), so for the SET only the retry count shows the reset.
    /// A cluster command routed to a random node goes through the event loop,
    /// which sends its own copy, so after the reply the caller's `Cmd` shows
    /// exactly what `send_command` reset it to.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reused_cmd_starts_each_send_with_reset_watchdog_fields(
        #[values(false, true)] use_cluster: bool,
    ) {
        use std::sync::atomic::Ordering;
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut cmd = redis::cmd("SET");
            cmd.arg(generate_random_string(6)).arg("value");
            let mut ping = redis::cmd("PING");
            for _ in 0..3 {
                // Leftovers from an earlier send of the same `Cmd`.
                cmd.watchdog_phase
                    .store(redis::PHASE_SENT, Ordering::Release);
                cmd.watchdog_retry_count.store(7, Ordering::Relaxed);
                let reply = test_basics.client.send_command(&mut cmd, None).await;
                assert_eq!(reply, Ok(Value::Okay));
                assert_eq!(cmd.watchdog_retry_count.load(Ordering::Relaxed), 0);
                assert_eq!(
                    cmd.watchdog_phase.load(Ordering::Acquire),
                    redis::PHASE_SENT
                );
                if use_cluster {
                    ping.watchdog_phase
                        .store(redis::PHASE_SENT, Ordering::Release);
                    ping.watchdog_retry_count.store(7, Ordering::Relaxed);
                    let random = RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random);
                    let reply = test_basics
                        .client
                        .send_command(&mut ping, Some(random))
                        .await;
                    assert!(reply.is_ok(), "{reply:?}");
                    assert_eq!(ping.watchdog_retry_count.load(Ordering::Relaxed), 0);
                    assert_eq!(
                        ping.watchdog_phase.load(Ordering::Acquire),
                        redis::PHASE_QUEUED
                    );
                }
            }
        });
    }

    // TODO #7673: Add a test that a batch with a multi-node route returns an error.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_transaction_is_not_routed() {
        // This test checks that a transaction without user routing isn't routed to a random node before reaching its target.
        // This is tested by checking how many requests each node has received - one of the 6 nodes should have more requests than the others.
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                true,
                TestConfiguration {
                    use_tls: false,
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            // reset stats on all connections
            let mut cmd = redis::cmd("CONFIG");
            cmd.arg("RESETSTAT");
            let _ = test_basics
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

            // Send a keyed transaction
            let key = generate_random_string(6);
            let mut pipe = redis::pipe();
            pipe.cmd("GET").arg(key);
            pipe.atomic();

            for _ in 0..4 {
                let _ = test_basics
                    .client
                    .send_transaction(&pipe, None, None, false)
                    .await
                    .unwrap();
            }

            // Gather info from each server
            let mut cmd = redis::cmd("INFO");
            cmd.arg("commandstats");
            let values = test_basics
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

            let values: Vec<_> = match values {
                Value::Map(map) => map.into_iter().filter_map(|(_, value)| {
                    let map = InfoDict::from_owned_redis_value(value).unwrap();
                    map.get::<String>("cmdstat_get")?
                        .split_once(',')?
                        .0
                        .split_at(6) // split after `calls=``
                        .1
                        .parse::<u32>()
                        .ok()
                }),

                _ => panic!("Expected map, got `{values:?}`"),
            }
            .collect();

            // Check that only one node received all of the GET calls.
            assert_eq!(values.len(), 1);
            assert_eq!(values[0], 4);
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_resp_support(#[values(false, true)] use_cluster: bool, #[values(2, 3)] protocol: i64) {
        let protocol_enum = match protocol {
            2 => redis::ProtocolVersion::RESP2,
            3 => redis::ProtocolVersion::RESP3,
            _ => panic!(),
        };
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    connection_info: Some(RedisConnectionInfo {
                        protocol: protocol_enum,
                        ..Default::default()
                    }),
                    protocol: match protocol {
                        2 => ProtocolVersion::RESP2,
                        3 => ProtocolVersion::RESP3,
                        _ => panic!(),
                    },
                    ..Default::default()
                },
            )
            .await;
            let hello: std::collections::HashMap<String, Value> = redis::from_owned_redis_value(
                test_basics
                    .client
                    .send_command(&mut redis::cmd("HELLO"), None)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(hello.get("proto").unwrap(), &Value::Int(protocol));

            let mut cmd = redis::cmd("HSET");
            cmd.arg("hash").arg("foo").arg("baz");
            test_basics
                .client
                .send_command(&mut cmd, None)
                .await
                .unwrap();
            let mut cmd = redis::cmd("HSET");
            cmd.arg("hash").arg("bar").arg("foobar");
            test_basics
                .client
                .send_command(&mut cmd, None)
                .await
                .unwrap();

            let mut cmd = redis::cmd("HGETALL");
            cmd.arg("hash");
            let result = test_basics
                .client
                .send_command(&mut cmd, None)
                .await
                .unwrap();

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
        });
    }

    async fn send_response_option_command(client: &mut Client, args: &[&str]) -> Value {
        let mut command = redis::cmd(args[0]);
        command.arg(&args[1..]);
        client
            .send_command(&mut command, None)
            .await
            .unwrap_or_else(|error| panic!("{args:?}: {error}"))
    }

    fn response_option_string(value: &str) -> Value {
        Value::BulkString(value.as_bytes().to_vec().into())
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_response_option_keywords_as_data(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: false,
                    protocol,
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;
            for args in [
                &["SET", "IDX", "abc"][..],
                &["SET", "other", "abc"],
                &["HSET", "WITHVALUES", "field", "value"],
                &["ZADD", "WITHSCORES", "1", "WITHSCORE"],
                &["GEOADD", "geo", "0", "0", "WITHDIST"],
                &["XADD", "FULL", "1-0", "field", "value"],
                &["XGROUP", "CREATE", "FULL", "group", "0"],
                &[
                    "XREADGROUP",
                    "GROUP",
                    "group",
                    "source",
                    "STREAMS",
                    "FULL",
                    ">",
                ],
            ] {
                send_response_option_command(client, args).await;
            }
            let fields = Value::Array(vec![Value::Array(vec![
                response_option_string("field"),
                response_option_string("value"),
            ])]);
            let is_7_0_or_newer = version_greater_or_equal(client, "7.0.0").await;
            let mut autoclaim = vec![
                response_option_string("0-0"),
                Value::Map(vec![(response_option_string("1-0"), fields.clone())]),
            ];
            if is_7_0_or_newer {
                autoclaim.push(Value::Array(vec![]));
            }
            // One regression per command in #7631; option order, case and NUL
            // aliases are covered by the converter unit table.
            let mut cases: Vec<(&[&str], Value)> = vec![
                (
                    &["XCLAIM", "FULL", "group", "JUSTID", "0", "1-0"],
                    Value::Map(vec![(Value::SimpleString("1-0".into()), fields)]),
                ),
                (
                    &["XAUTOCLAIM", "FULL", "group", "JUSTID", "0", "0-0"],
                    Value::Array(autoclaim),
                ),
                (
                    &[
                        "GEOSEARCH",
                        "geo",
                        "FROMMEMBER",
                        "WITHDIST",
                        "BYRADIUS",
                        "1",
                        "km",
                    ],
                    Value::Array(vec![response_option_string("WITHDIST")]),
                ),
                (
                    &["ZRANGE", "WITHSCORES", "0", "-1"],
                    Value::Array(vec![response_option_string("WITHSCORE")]),
                ),
                (
                    &["ZRANDMEMBER", "WITHSCORES", "1"],
                    Value::Array(vec![response_option_string("WITHSCORE")]),
                ),
                (
                    &["HRANDFIELD", "WITHVALUES", "1"],
                    Value::Array(vec![response_option_string("field")]),
                ),
                (&["ZRANK", "WITHSCORES", "WITHSCORE"], Value::Int(0)),
                (&["ZADD", "members", "1", "INCR"], Value::Int(1)),
            ];
            if is_7_0_or_newer {
                cases.push((&["LCS", "IDX", "other"], response_option_string("abc")));
            }
            for (args, expected) in cases {
                assert_eq!(
                    send_response_option_command(client, args).await,
                    expected,
                    "{args:?}"
                );
            }
            let value = send_response_option_command(client, &["XINFO", "STREAM", "FULL"]).await;
            let Value::Map(entries) = value else {
                panic!("Expected XINFO STREAM map, got {value:?}")
            };
            assert!(entries.contains(&(response_option_string("length"), Value::Int(1))));
            assert!(entries.contains(&(response_option_string("groups"), Value::Int(1))));
            assert!(entries.contains(&(
                response_option_string("first-entry"),
                Value::Array(vec![
                    response_option_string("1-0"),
                    Value::Array(vec![
                        response_option_string("field"),
                        response_option_string("value")
                    ])
                ])
            )));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_client_handle_concurrent_workload_without_dropping_or_changing_values(
        #[values(false, true)] use_tls: bool,
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls,
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            const NUMBER_OF_CONCURRENT_OPERATIONS: usize = 1000;

            let mut actions = Vec::with_capacity(NUMBER_OF_CONCURRENT_OPERATIONS);
            for index in 0..NUMBER_OF_CONCURRENT_OPERATIONS {
                actions.push(send_set_and_get(
                    test_basics.client.clone(),
                    format!("key{index}"),
                ));
            }
            futures::future::join_all(actions).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_report_closing_when_server_closes(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    request_timeout: Some(10000000),
                    ..Default::default()
                },
            )
            .await;
            let server = test_basics.server;
            drop(server);

            let get_result = send_get(&mut test_basics.client, "foobar")
                .await
                .unwrap_err();
            assert!(
                get_result.is_connection_dropped()
                    || get_result.kind() == redis::ErrorKind::ConnectionNotFoundForRoute
            );
        });
    }

    #[rstest]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_update_connection_password_timeout_is_a_timeout_error() {
        block_on_all(async {
            // Accepts connections but never answers, so the lazy connect inside the
            // password update outlasts the request timeout.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    held.push(stream);
                }
            });
            let connection_request = create_connection_request(
                &[redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), port)],
                &TestConfiguration {
                    lazy_connect: true,
                    request_timeout: Some(300),
                    ..Default::default()
                },
            );
            let mut client = Client::new(connection_request.into(), None).await.unwrap();

            let err = client
                .update_connection_password(Some("password".to_string()), false)
                .await
                .expect_err("the password update should time out");
            assert!(err.is_timeout(), "expected a timeout error, got: {err}");
        });
    }

    /// A listener that accepts connections and never answers. Abort the handle to stop
    /// accepting and drop every held connection.
    async fn silent_listener() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        (port, handle)
    }

    /// A standalone background-connecting request to `port`, with a short backoff
    /// (20, 40, 80 ms, then 80 ms) so retries come quickly.
    fn background_connect_request(
        port: u16,
        connection_timeout_ms: u32,
    ) -> glide_core::connection_request::ConnectionRequest {
        let mut request = create_connection_request(
            &[redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), port)],
            &TestConfiguration {
                connection_retry_strategy: Some(
                    glide_core::connection_request::ConnectionRetryStrategy {
                        exponent_base: 2,
                        factor: 10,
                        number_of_retries: 3,
                        ..Default::default()
                    },
                ),
                ..Default::default()
            },
        );
        request.connect_in_background = true;
        request.connection_timeout = connection_timeout_ms;
        request
    }

    fn password_auth(
        password: &str,
    ) -> protobuf::MessageField<glide_core::connection_request::AuthenticationInfo> {
        protobuf::MessageField::some(glide_core::connection_request::AuthenticationInfo {
            password: password.into(),
            ..Default::default()
        })
    }

    /// A proxy to `server_port` that holds each connection until `release` sends
    /// `true`. `accepted` counts the connections it took, `proxied` the ones that
    /// reached the server, and `open` the ones still open.
    struct HeldProxy {
        port: u16,
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        proxied: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        open: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        release: tokio::sync::watch::Sender<bool>,
    }

    async fn held_proxy(server_port: u16) -> HeldProxy {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = std::sync::Arc::new(AtomicUsize::new(0));
        let proxied = std::sync::Arc::new(AtomicUsize::new(0));
        let open = std::sync::Arc::new(AtomicUsize::new(0));
        let (release, released) = tokio::sync::watch::channel(false);
        let (accepted_c, proxied_c, open_c) = (accepted.clone(), proxied.clone(), open.clone());
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                accepted_c.fetch_add(1, Ordering::SeqCst);
                let (proxied, open, mut released) =
                    (proxied_c.clone(), open_c.clone(), released.clone());
                tokio::spawn(async move {
                    let _ = released.wait_for(|released| *released).await;
                    let mut outbound = tokio::net::TcpStream::connect(("127.0.0.1", server_port))
                        .await
                        .unwrap();
                    open.fetch_add(1, Ordering::SeqCst);
                    proxied.fetch_add(1, Ordering::SeqCst);
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        HeldProxy {
            port,
            accepted,
            proxied,
            open,
            release,
        }
    }

    /// Polls `accepted` until it reaches `n`, at most 10 s.
    async fn wait_for_accepts(accepted: &std::sync::atomic::AtomicUsize, n: usize) {
        retry_until_timeout(
            || async { (accepted.load(std::sync::atomic::Ordering::SeqCst) >= n).then_some(()) },
            std::time::Duration::from_secs(10),
        )
        .await;
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_background_connect_fails_commands_at_once_while_not_connected() {
        block_on_all(async {
            // The server never answers, so a command that waited for the connect would
            // take the whole 5 s connection timeout.
            let (port, _listener) = silent_listener().await;
            let mut client = Client::new(background_connect_request(port, 5_000).into(), None)
                .await
                .expect("creation does not wait for the server");

            let started = std::time::Instant::now();
            let err = send_get(&mut client, "foo").await.unwrap_err();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "the command waited {:?} for the connect",
                started.elapsed()
            );
            assert_eq!(
                glide_core::errors::error_type(&err),
                glide_core::errors::RequestErrorType::Disconnect,
                "expected a connection error, got: {err}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_background_connect_reports_the_last_attempt_error(
        // Static discovery creates a client even when every node failed AUTH.
        #[values(false, true)] static_discovery: bool,
    ) {
        block_on_all(async {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            let redis::ConnectionAddr::Tcp(_, port) = addr.clone() else {
                panic!("expected a TCP server");
            };
            setup_acl(
                &addr,
                &redis::RedisConnectionInfo {
                    password: Some("right-password".to_string()),
                    ..Default::default()
                },
            )
            .await;
            let mut request = background_connect_request(port, 5_000);
            request.authentication_info = password_auth("wrong-password");
            if static_discovery {
                request.node_discovery_mode =
                    glide_core::connection_request::NodeDiscoveryMode::Static.into();
            }
            let client = Client::new(request.into(), None).await.unwrap();
            // Every attempt fails AUTH, so commands keep failing fast. Once one attempt
            // has failed, the error carries the server's reply, WRONGPASS.
            let err = retry_until_timeout(
                || {
                    let mut client = client.clone();
                    async move {
                        let err = send_get(&mut client, "foo").await.unwrap_err();
                        err.to_string().contains("WRONGPASS").then_some(err)
                    }
                },
                std::time::Duration::from_secs(10),
            )
            .await;
            assert_eq!(
                glide_core::errors::error_type(&err),
                glide_core::errors::RequestErrorType::Disconnect,
                "expected a connection error, got: {err}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_background_connect_keeps_a_pool_discarded_client_closed() {
        block_on_all(async {
            use std::sync::atomic::Ordering;
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let redis::ConnectionAddr::Tcp(_, server_port) = server.get_client_addr() else {
                panic!("expected a TCP server");
            };
            wait_for_server_to_become_ready(&server.get_client_addr()).await;
            // The proxy holds the attempt, so the discard lands while it is in flight.
            let proxy = held_proxy(server_port).await;

            let client = Client::new(background_connect_request(proxy.port, 5_000).into(), None)
                .await
                .unwrap();
            wait_for_accepts(&proxy.accepted, 1).await;
            client.mark_pool_discarded();
            proxy.release.send(true).unwrap();

            // The attempt now reaches the server and succeeds. A discarded client must
            // drop that connection instead of installing it, so the connection closes.
            retry_until_timeout(
                || async {
                    let closed = proxy.proxied.load(Ordering::SeqCst) > 0
                        && proxy.open.load(Ordering::SeqCst) == 0;
                    closed.then_some(())
                },
                std::time::Duration::from_secs(10),
            )
            .await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_background_connect_uses_a_password_updated_before_it_connects() {
        block_on_all(async {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let addr = server.get_client_addr();
            let redis::ConnectionAddr::Tcp(_, server_port) = addr.clone() else {
                panic!("expected a TCP server");
            };
            setup_acl(
                &addr,
                &RedisConnectionInfo {
                    password: Some("new-password".to_string()),
                    ..Default::default()
                },
            )
            .await;
            // The proxy keeps the server out of reach until the password is updated.
            let proxy = held_proxy(server_port).await;
            let mut request = background_connect_request(proxy.port, 5_000);
            request.authentication_info = password_auth("old-password");
            let mut client = Client::new(request.into(), None).await.unwrap();
            wait_for_accepts(&proxy.accepted, 1).await;
            client
                .update_connection_password(Some("new-password".to_string()), false)
                .await
                .expect("a store-only update works before the first connect");
            proxy.release.send(true).unwrap();
            // The held attempt fails AUTH with the old password, the next one uses
            // the new password.
            retry_until_timeout(
                || {
                    let mut client = client.clone();
                    async move { send_get(&mut client, "foo").await.ok() }
                },
                std::time::Duration::from_secs(10),
            )
            .await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_background_connect_reconnects_with_a_password_updated_during_the_attempt(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            // The stop script runs after the rotation, so it gets the final password.
            let new_password = RedisConnectionInfo {
                password: Some("new-password".to_string()),
                ..Default::default()
            };
            let cluster = use_cluster
                .then(|| RedisCluster::new(false, &Some(new_password.clone()), Some(3), Some(0)));
            let server = (!use_cluster).then(|| RedisServer::new(ServerType::Tcp { tls: false }));
            let addrs = match (&cluster, &server) {
                (Some(cluster), _) => cluster.get_server_addresses(),
                (_, Some(server)) => vec![server.get_client_addr()],
                _ => unreachable!(),
            };
            let redis::ConnectionAddr::Tcp(_, seed_port) = addrs[0].clone() else {
                panic!("expected a TCP server");
            };
            if !use_cluster {
                // The cluster is ready once started; the standalone server may not be yet.
                wait_for_server_to_become_ready(&addrs[0]).await;
            }
            let mut admin = Client::new(
                create_connection_request(
                    &addrs,
                    &TestConfiguration {
                        cluster_mode: if use_cluster {
                            ClusterMode::Enabled
                        } else {
                            ClusterMode::Disabled
                        },
                        connection_info: use_cluster.then_some(new_password),
                        ..Default::default()
                    },
                )
                .into(),
                None,
            )
            .await
            .unwrap();
            let all_nodes = use_cluster.then_some(RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                None,
            )));
            // Mid-rotation, the server takes both passwords.
            admin
                .send_command(
                    cmd("ACL")
                        .arg("SETUSER")
                        .arg("default")
                        .arg(">old-password")
                        .arg(">new-password"),
                    all_nodes.clone(),
                )
                .await
                .unwrap();
            let proxy = held_proxy(seed_port).await;
            let mut request = background_connect_request(proxy.port, 5_000);
            request.authentication_info = password_auth("old-password");
            request.cluster_mode_enabled = use_cluster;
            let mut client = Client::new(request.into(), None).await.unwrap();
            wait_for_accepts(&proxy.accepted, 1).await;
            // The attempt is held with the old password when the new one is stored.
            client
                .update_connection_password(Some("new-password".to_string()), false)
                .await
                .unwrap();
            proxy.release.send(true).unwrap();
            let get = || {
                let mut client = client.clone();
                async move { send_get(&mut client, "foo").await.ok() }
            };
            retry_until_timeout(get, std::time::Duration::from_secs(10)).await;

            // The rotation ends and the connections drop, so the client must
            // reconnect with the new password.
            admin
                .send_command(
                    cmd("ACL")
                        .arg("SETUSER")
                        .arg("default")
                        .arg("<old-password"),
                    all_nodes.clone(),
                )
                .await
                .unwrap();
            admin
                .send_command(
                    cmd("CLIENT").arg("KILL").arg("TYPE").arg("normal"),
                    all_nodes,
                )
                .await
                .unwrap();
            retry_until_timeout(get, std::time::Duration::from_secs(10)).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_background_connect_subscribes_once_connected() {
        block_on_all(async {
            let server = RedisServer::new(ServerType::Tcp { tls: false });
            let redis::ConnectionAddr::Tcp(_, port) = server.get_client_addr() else {
                panic!("expected a TCP server");
            };
            wait_for_server_to_become_ready(&server.get_client_addr()).await;
            let mut request = background_connect_request(port, 5_000);
            let mut channels = glide_core::connection_request::PubSubChannelsOrPatterns::new();
            channels
                .channels_or_patterns
                .push("bg-connect-channel".as_bytes().into());
            let mut subscriptions = glide_core::connection_request::PubSubSubscriptions::new();
            subscriptions
                .channels_or_patterns_by_type
                .insert(0, channels);
            request.pubsub_subscriptions = protobuf::MessageField::some(subscriptions);
            let _subscriber = Client::new(request.into(), None).await.unwrap();

            let observer = Client::new(
                create_connection_request(&[server.get_client_addr()], &Default::default()).into(),
                None,
            )
            .await
            .unwrap();
            // Well before the 3 s periodic reconciliation, so this needs the subscribe
            // that follows the background connect.
            retry_until_timeout(
                || {
                    let mut observer = observer.clone();
                    async move {
                        let reply = observer
                            .send_command(
                                redis::cmd("PUBSUB").arg("NUMSUB").arg("bg-connect-channel"),
                                None,
                            )
                            .await
                            .ok()?;
                        let counts: HashMap<String, i64> =
                            redis::from_owned_redis_value(reply).ok()?;
                        (counts.get("bg-connect-channel") == Some(&1)).then_some(())
                    }
                },
                std::time::Duration::from_millis(1_500),
            )
            .await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_authenticate_with_password(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    connection_info: Some(redis::RedisConnectionInfo {
                        password: Some("ReallySecurePassword".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let key = generate_random_string(6);
            send_set_and_get(test_basics.client.clone(), key.to_string()).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_authenticate_with_password_and_username(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    connection_info: Some(redis::RedisConnectionInfo {
                        password: Some("ReallySecurePassword".to_string()),
                        username: Some("AuthorizedUsername".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let key = generate_random_string(6);
            send_set_and_get(test_basics.client.clone(), key.to_string()).await;
        });
    }

    #[cfg(feature = "iam_tests")]
    fn remove_test_credentials() {
        // Clear any existing AWS credentials
        unsafe {
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
            std::env::remove_var("AWS_SESSION_TOKEN");
            std::env::remove_var("AWS_PROFILE");
            std::env::remove_var("AWS_SHARED_CREDENTIALS_FILE");
            std::env::remove_var("AWS_CONFIG_FILE");
        }
    }

    #[cfg(feature = "iam_tests")]
    /// Helper function to create connection request with IAM authentication
    fn create_iam_connection_request(
        addresses: &[redis::ConnectionAddr],
        cluster_name: &str,
        username: &str,
        region: &str,
        refresh_interval_seconds: Option<u32>,
        cluster_mode: bool,
        service_type: ServiceType,
    ) -> glide_core::connection_request::ConnectionRequest {
        let addresses_info = addresses.iter().map(get_address_info).collect();

        let iam_credentials = IamCredentials {
            cluster_name: cluster_name.into(),
            region: region.into(),
            service_type: service_type.into(),
            refresh_interval_seconds,
            ..Default::default()
        };

        let auth_info = AuthenticationInfo {
            password: String::new().into(), // Empty password when using IAM
            username: username.into(),
            iam_credentials: protobuf::MessageField::some(iam_credentials),
            ..Default::default()
        };

        glide_core::connection_request::ConnectionRequest {
            addresses: addresses_info,
            tls_mode: TlsMode::SecureTls.into(),
            cluster_mode_enabled: cluster_mode,
            request_timeout: 10000, // 10 seconds
            authentication_info: protobuf::MessageField::some(auth_info),
            ..Default::default()
        }
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_authentication_elasticache_cluster() {
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-test"; // Replace with your ElastiCache cluster name
            let username = "iam-auth"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint: &'static str = ELASTICACHE_CLUSTER_IAM_ENDPOINT; // Replace with your cluster endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request
            let connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                None, // Use default refresh interval
                true, // cluster mode
                ServiceType::ELASTICACHE,
            );

            // Attempt to create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // If the client is successfully created, try sending a command
                    assert_connected(&mut client).await;
                }
                Err(err) => {
                    // In case of failure, print error and assert that it is not a non-connection/auth error
                    let error_msg = err.to_string();
                    // If DNS lookup failed, provide a clearer message
                    if error_msg.contains("failed to lookup address")
                        || error_msg.contains("Name or service not known")
                    {
                        // Uncomment this when you have a real AWS environment
                        panic!(
                            "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                            endpoint, error_msg
                        );
                    }

                    // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                    // Uncomment this when you have a real AWS environment
                    panic!(
                        "Failed to create client with IAM authentication: {}",
                        error_msg
                    );
                }
            }
        });
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_authentication_elasticache_standalone() {
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-standalone"; // Replace with your ElastiCache cluster name
            let username = "iam-auth"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint = ELASTICACHE_STANDALONE_IAM_ENDPOINT; // Replace with your standalone endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request
            let connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                None,  // Use default refresh interval
                false, // standalone mode
                ServiceType::ELASTICACHE,
            );

            // Attempt to create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // If the client is successfully created, try sending a command
                    assert_connected(&mut client).await;
                }
                Err(err) => {
                    // In case of failure, print error and assert that it is not a non-connection/auth error
                    let error_msg = err.to_string();
                    // If DNS lookup failed, provide a clearer message
                    if error_msg.contains("failed to lookup address")
                        || error_msg.contains("Name or service not known")
                    {
                        // Uncomment this when you have a real AWS environment
                        panic!(
                            "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                            endpoint, error_msg
                        );
                    }

                    // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                    // Uncomment this when you have a real AWS environment
                    panic!(
                        "Failed to create client with IAM authentication: {}",
                        error_msg
                    );
                }
            }
        });
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_authentication_memorydb_cluster() {
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-test"; // Replace with your ElastiCache cluster name
            let username = "iam-auth-test"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint = MEMORYDB_CLUSTER_IAM_ENDPOINT; // Replace with your cluster endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request
            let connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                None, // Use default refresh interval
                true, // cluster mode
                ServiceType::MEMORYDB,
            );

            // Attempt to create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // If the client is successfully created, try sending a command
                    assert_connected(&mut client).await;
                }
                Err(err) => {
                    // In case of failure, print error and assert that it is not a non-connection/auth error
                    let error_msg = err.to_string();
                    // If DNS lookup failed, provide a clearer message
                    if error_msg.contains("failed to lookup address")
                        || error_msg.contains("Name or service not known")
                    {
                        // Uncomment this when you have a real AWS environment
                        panic!(
                            "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                            endpoint, error_msg
                        );
                    }

                    // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                    // Uncomment this when you have a real AWS environment
                    panic!(
                        "Failed to create client with IAM authentication: {}",
                        error_msg
                    );
                }
            }
        });
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_lazy_connection_establishes_on_first_command_with_cluster() {
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-test"; // Replace with your ElastiCache cluster name
            let username = "iam-auth"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint = ELASTICACHE_CLUSTER_IAM_ENDPOINT; // Replace with your cluster endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request with lazy connection enabled
            let mut connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                None, // Use default refresh interval
                true, // cluster mode
                ServiceType::ELASTICACHE,
            );

            // Enable lazy connection
            connection_request.lazy_connect = true;

            // Create client with lazy connection
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // At this point, the client should be created but not yet connected
                    // The connection should be established on the first command

                    // Send the first command - this should trigger the connection establishment
                    let result = client.send_command(&mut redis::cmd("PING"), None).await;

                    match result {
                        Ok(value) => {
                            // Verify that PING returned the expected response
                            assert_eq!(value, Value::SimpleString("PONG".to_string()));

                            // Send another command to verify the connection is established and working
                            let key = generate_random_string(6);
                            let set_result = client
                                .send_command(redis::cmd("SET").arg(&key).arg("test_value"), None)
                                .await;
                            assert!(
                                set_result.is_ok(),
                                "SET command should succeed: {set_result:?}"
                            );

                            let get_result =
                                client.send_command(redis::cmd("GET").arg(&key), None).await;
                            assert_eq!(
                                get_result.unwrap(),
                                Value::BulkString("test_value".as_bytes().to_vec().into())
                            );
                        }
                        Err(err) => {
                            let error_msg = err.to_string();
                            // If DNS lookup failed, provide a clearer message
                            if error_msg.contains("failed to lookup address")
                                || error_msg.contains("Name or service not known")
                            {
                                // Uncomment this when you have a real AWS environment
                                panic!(
                                    "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                                    endpoint, error_msg
                                );
                            }

                            // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                            // Uncomment this when you have a real AWS environment
                            panic!(
                                "Failed to execute first command with IAM authentication on lazy cluster connection: {}",
                                error_msg
                            );
                        }
                    }
                }
                Err(err) => {
                    // Client creation should succeed even with lazy connection
                    panic!(
                        "Failed to create lazy cluster client with IAM authentication: {}",
                        err
                    );
                }
            }
        });
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_lazy_connection_establishes_on_first_command_with_standalone() {
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-standalone"; // Replace with your standalone cluster name
            let username = "iam-auth"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint = ELASTICACHE_STANDALONE_IAM_ENDPOINT; // Replace with your standalone endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request with lazy connection enabled
            let mut connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                None,  // Use default refresh interval
                false, // standalone mode
                ServiceType::ELASTICACHE,
            );

            // Enable lazy connection
            connection_request.lazy_connect = true;

            // Create client with lazy connection
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // At this point, the client should be created but not yet connected
                    // The connection should be established on the first command

                    // Send the first command - this should trigger the connection establishment
                    let result = client.send_command(&mut redis::cmd("PING"), None).await;

                    match result {
                        Ok(value) => {
                            // Verify that PING returned the expected response
                            assert_eq!(value, Value::SimpleString("PONG".to_string()));

                            // Send another command to verify the connection is established and working
                            let key = generate_random_string(6);
                            let set_result = client
                                .send_command(redis::cmd("SET").arg(&key).arg("test_value"), None)
                                .await;
                            assert!(
                                set_result.is_ok(),
                                "SET command should succeed: {set_result:?}"
                            );

                            let get_result =
                                client.send_command(redis::cmd("GET").arg(&key), None).await;
                            assert_eq!(
                                get_result.unwrap(),
                                Value::BulkString("test_value".as_bytes().to_vec().into())
                            );
                        }
                        Err(err) => {
                            let error_msg = err.to_string();
                            // If DNS lookup failed, provide a clearer message
                            if error_msg.contains("failed to lookup address")
                                || error_msg.contains("Name or service not known")
                            {
                                // Uncomment this when you have a real AWS environment
                                panic!(
                                    "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                                    endpoint, error_msg
                                );
                            }

                            // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                            // Uncomment this when you have a real AWS environment
                            panic!(
                                "Failed to execute first command with IAM authentication on lazy standalone connection: {}",
                                error_msg
                            );
                        }
                    }
                }
                Err(err) => {
                    // Client creation should succeed even with lazy connection
                    panic!(
                        "Failed to create lazy standalone client with IAM authentication: {}",
                        err
                    );
                }
            }
        });
    }

    /**
     * Ensures the client **reconnects** to an ElastiCache cluster with **IAM auth** after its
     * connection is dropped.
     *
     * Force a **failure** (negative case):
     * - Set `refresh_interval_seconds` **> 900**.
     * - Sleep **> 900s and < refresh_interval_seconds** **before** killing the connection.
     *   The token will be expired and reconnect should fail.
     */
    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_iam_refresh_token(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            // Set mock AWS credentials
            setup_mock_aws_credentials();

            // Cleanup function to restore original credentials
            let cleanup = cleanup_mock_aws_credentials;

            let cluster_name = if use_cluster {
                IAM_TEST_CLUSTER_NAME
            } else {
                TEST_STANDALONE_NAME
            };
            let username = IAM_USERNAME;
            let region = IAM_TEST_REGION_US_EAST_1;

            // Create test basics with regular authentication first
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            )
            .await;

            // Get the server address
            let address = match &test_basics.server {
                BackingServer::Standalone(server) => server
                    .as_ref()
                    .map(|s| s.get_client_addr())
                    .unwrap_or(get_shared_server_address(false)),
                BackingServer::Cluster(cluster) => {
                    if let Some(cluster) = cluster.as_ref() {
                        let addresses = cluster.get_server_addresses();
                        addresses[0].clone()
                    } else {
                        // Using shared cluster
                        let addresses = get_shared_cluster_addresses(false);
                        addresses[0].clone()
                    }
                }
            };

            // Create IAM connection request with mock credentials
            let iam_credentials = IamCredentials {
                cluster_name: cluster_name.into(),
                region: region.into(),
                service_type: ServiceType::ELASTICACHE.into(),
                refresh_interval_seconds: Some(5),
                ..Default::default()
            };

            let auth_info = AuthenticationInfo {
                password: String::new().into(),
                username: username.into(),
                iam_credentials: protobuf::MessageField::some(iam_credentials),
                ..Default::default()
            };

            let addresses_info = vec![get_address_info(&address)];

            let connection_request = glide_core::connection_request::ConnectionRequest {
                addresses: addresses_info,
                tls_mode: TlsMode::InsecureTls.into(),
                cluster_mode_enabled: use_cluster,
                request_timeout: 10000,
                authentication_info: protobuf::MessageField::some(auth_info),
                ..Default::default()
            };

            // Create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // Test initial connection
                    assert_connected(&mut client).await;

                    // Test manual IAM token refresh
                    let refresh_result = client.refresh_iam_token().await;
                    assert!(
                        refresh_result.is_ok(),
                        "IAM token refresh should succeed: {refresh_result:?}"
                    );

                    // Verify that the client still works after token refresh
                    assert_connected(&mut client).await;

                    // Test multiple consecutive refreshes
                    for i in 1..=3 {
                        let refresh_result = client.refresh_iam_token().await;
                        assert!(
                            refresh_result.is_ok(),
                            "IAM token refresh #{i} should succeed: {refresh_result:?}"
                        );

                        // Verify client still works after each refresh
                        assert_connected(&mut client).await;
                    }

                    cleanup();
                }
                Err(err) => {
                    cleanup();
                    panic!("Failed to create client with IAM authentication: {}", err);
                }
            }
        });
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    fn test_iam_cluster_refresh_token_after_connection_kill_and_token_expired() {
        // Change the sleep duration inside the test to be > 900 if you want the token to be expired before reconnect
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-test"; // Replace with your ElastiCache cluster name
            let username = "iam-auth"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint = ELASTICACHE_CLUSTER_IAM_ENDPOINT; // Replace with your cluster endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request
            let connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                // None,
                Some(3600), // Use default refresh interval
                true,       // cluster mode
                ServiceType::ELASTICACHE,
            );

            // Attempt to create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // Test initial connection
                    assert_connected(&mut client).await;

                    // Set a test key-value pair to verify functionality
                    let test_key = generate_random_string(10);
                    let test_value = generate_random_string(10);

                    let set_result = client
                        .send_command(redis::cmd("SET").arg(&test_key).arg(&test_value), None)
                        .await;
                    assert!(
                        set_result.is_ok(),
                        "SET command should succeed: {set_result:?}"
                    );

                    // Verify the value was set correctly
                    let get_result = client
                        .send_command(redis::cmd("GET").arg(&test_key), None)
                        .await;
                    assert_eq!(
                        get_result.unwrap(),
                        Value::BulkString(test_value.as_bytes().to_vec().into()),
                        "GET should return the set value"
                    );

                    // Change to 910 if you want the token to be expired before reconnect
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

                    // generate a new token before reconnect
                    client.refresh_iam_token().await.unwrap();

                    // Kill all connections to simulate network interruption
                    kill_connection(&mut client).await;

                    // Test that the client can reconnect and function properly after connection kill
                    assert_connected(&mut client).await;

                    // Verify that we can still retrieve the previously set value after reconnection
                    let get_after_reconnect = client
                        .send_command(redis::cmd("GET").arg(&test_key), None)
                        .await;
                    assert_eq!(
                        get_after_reconnect.unwrap(),
                        Value::BulkString(test_value.as_bytes().to_vec().into()),
                        "GET after reconnection should return the same value"
                    );
                }
                Err(err) => {
                    // In case of failure, print error and assert that it is not a non-connection/auth error
                    let error_msg = err.to_string();
                    // If DNS lookup failed, provide a clearer message
                    if error_msg.contains("failed to lookup address")
                        || error_msg.contains("Name or service not known")
                    {
                        // Uncomment this when you have a real AWS environment
                        panic!(
                            "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                            endpoint, error_msg
                        );
                    }

                    // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                    // Uncomment this when you have a real AWS environment
                    panic!(
                        "Failed to create client with IAM authentication: {}",
                        error_msg
                    );
                }
            }
        });
    }

    /**
     * Ensures the client **reconnects** to an ElastiCache cluster with **IAM auth** after a
     * **node failover**.
     * Install aws sdk for running the test.
     * Follow the steps inside the test to trigger a node failover, while keeping the token expired.
     */
    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    fn test_iam_cluster_reconnection_after_node_kill() {
        block_on_all(async {
            remove_test_credentials();

            let cluster_name = "iam-auth-test"; // Replace with your ElastiCache cluster name
            let username = "iam-auth"; // Replace with your IAM username
            let region = IAM_TEST_REGION_US_EAST_1;
            let endpoint = ELASTICACHE_CLUSTER_IAM_ENDPOINT; // Replace with your cluster endpoint

            // Use the provided endpoint and port
            let address = redis::ConnectionAddr::Tcp(endpoint.to_string(), 6379);

            // Create IAM connection request
            let connection_request = create_iam_connection_request(
                &[address],
                cluster_name,
                username,
                region,
                Some(2400), // 40 min
                true,       // cluster mode
                ServiceType::ELASTICACHE,
            );

            // Attempt to create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // Test initial connection

                    use glide_logger::log_info;
                    assert_connected(&mut client).await;

                    // Change to 900
                    // wait enough for the token to be expired
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    log_info("Initial token is expired", "");

                    // run this script in the terminal to trigger a node failover after 900 seconds
                    //  aws elasticache test-failover \
                    //   --replication-group-id iam-auth-test \
                    //   --node-group-id 0001 \
                    //   --region us-east-1

                    // Change to 400
                    // Wait for the cluster and the client to stabilize
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                    // Test manual IAM token refresh
                    let refresh_result = client.refresh_iam_token().await;
                    assert!(
                        refresh_result.is_ok(),
                        "IAM token refresh should succeed: {refresh_result:?}"
                    );

                    // Verify that the client still works after token refresh
                    assert_connected(&mut client).await;

                    // Change to 900
                    // wait enough again for the token to be expired
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    log_info("Refresh token is expired", "");

                    // run this script in the terminal to trigger a node failover after 900 seconds
                    //  aws elasticache test-failover \
                    //   --replication-group-id iam-auth-cluster \
                    //   --node-group-id 0001 \
                    //   --region us-east-1

                    // Change to 400
                    // When failovering the client doesn't have a valid token, but
                    // when when time interval hit the 2400 seconds, it will generate a new token and reconnect
                    // Follow the logs to verify that the client reconnected successfully.
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                    // Verify that the client still works after token refresh
                    assert_connected(&mut client).await;
                }
                Err(err) => {
                    // In case of failure, print error and assert that it is not a non-connection/auth error
                    let error_msg = err.to_string();
                    // If DNS lookup failed, provide a clearer message
                    if error_msg.contains("failed to lookup address")
                        || error_msg.contains("Name or service not known")
                    {
                        // Uncomment this when you have a real AWS environment
                        panic!(
                            "DNS lookup failed: Unable to resolve the address `{}`. Please verify that the endpoint is correct and accessible from your environment.\nError: {}",
                            endpoint, error_msg
                        );
                    }

                    // Other errors will fall here, indicating problems with IAM token generation or connection/auth
                    // Uncomment this when you have a real AWS environment
                    panic!(
                        "Failed to create client with IAM authentication: {}",
                        error_msg
                    );
                }
            }
        });
    }

    #[cfg(feature = "iam_tests")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    /// Test that verifies IAM authentication persists after an automatic reconnection.
    /// This test:
    /// 1. Creates a client with mock IAM credentials
    /// 2. Verifies the connection works with IAM authentication
    /// 3. Simulates a connection drop by killing the connection
    /// 4. Sends another command which either:
    ///    - Fails due to the dropped connection, then retries and verifies reconnection with IAM auth
    ///    - Succeeds with a new client ID (indicating reconnection) and verifies still using IAM auth
    /// This ensures that IAM authentication persists across reconnections.
    fn test_iam_authentication_persistence_after_reconnection(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            // Set mock AWS credentials
            setup_mock_aws_credentials();

            // Cleanup function to restore original credentials
            let cleanup = cleanup_mock_aws_credentials;

            let cluster_name = if use_cluster {
                IAM_TEST_CLUSTER_NAME
            } else {
                TEST_STANDALONE_NAME
            };
            let username = IAM_USERNAME;
            let region = IAM_TEST_REGION_US_EAST_1;

            // Create test basics with regular authentication first
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    ..Default::default()
                },
            )
            .await;

            // Get the server address
            let address = match &test_basics.server {
                BackingServer::Standalone(server) => server
                    .as_ref()
                    .map(|s| s.get_client_addr())
                    .unwrap_or(get_shared_server_address(false)),
                BackingServer::Cluster(cluster) => {
                    if let Some(cluster) = cluster.as_ref() {
                        let addresses = cluster.get_server_addresses();
                        addresses[0].clone()
                    } else {
                        // Using shared cluster
                        let addresses = get_shared_cluster_addresses(false);
                        addresses[0].clone()
                    }
                }
            };

            // Create IAM connection request with mock credentials
            let iam_credentials = IamCredentials {
                cluster_name: cluster_name.into(),
                region: region.into(),
                service_type: ServiceType::ELASTICACHE.into(),
                refresh_interval_seconds: Some(5),
                ..Default::default()
            };

            let auth_info = AuthenticationInfo {
                password: String::new().into(),
                username: username.into(),
                iam_credentials: protobuf::MessageField::some(iam_credentials),
                ..Default::default()
            };

            let addresses_info = vec![get_address_info(&address)];

            let connection_request = glide_core::connection_request::ConnectionRequest {
                addresses: addresses_info,
                tls_mode: TlsMode::InsecureTls.into(),
                cluster_mode_enabled: use_cluster,
                request_timeout: 10000,
                authentication_info: protobuf::MessageField::some(auth_info),
                ..Default::default()
            };

            // Create client with IAM authentication
            let client_result = Client::new(connection_request.into(), None).await;

            match client_result {
                Ok(mut client) => {
                    // Verify initial connection works
                    assert_connected(&mut client).await;

                    // Get initial client info
                    let mut client_info_cmd = redis::Cmd::new();
                    client_info_cmd.arg("CLIENT").arg("INFO");
                    let initial_client_info_response = client
                        .send_command(&mut client_info_cmd, None)
                        .await
                        .unwrap();

                    let initial_client_info = match initial_client_info_response {
                        Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                        Value::VerbatimString { text, .. } => text,
                        _ => panic!(
                            "Unexpected CLIENT INFO response type: {:?}",
                            initial_client_info_response
                        ),
                    };

                    let initial_client_id = utilities::extract_client_id(&initial_client_info)
                        .expect("Failed to extract initial client ID");

                    // Set a test key to verify functionality
                    let test_key = generate_random_string(10);
                    let test_value = "iam_test_value";
                    let set_result = client
                        .send_command(redis::cmd("SET").arg(&test_key).arg(test_value), None)
                        .await;
                    assert!(
                        set_result.is_ok(),
                        "SET command should succeed: {set_result:?}"
                    );

                    // Kill the connection to simulate a network drop
                    kill_connection(&mut client).await;

                    // Wait a moment for the connection to be fully dropped
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

                    // Try to send another command - this should trigger reconnection
                    let res = client.send_command(&mut client_info_cmd, None).await;
                    match res {
                        Err(err) => {
                            // Connection was dropped as expected
                            assert!(
                                err.is_connection_dropped()
                                    || err.is_timeout()
                                    || err.kind() == redis::ErrorKind::AllConnectionsUnavailable,
                                "Expected connection dropped, timeout, or unavailable error, got: {err:?}",
                            );
                            // Retry and verify we can still connect with IAM auth after reconnection
                            let client_info = retry(|| async {
                                let mut client_clone = client.clone();
                                let mut cmd = client_info_cmd.clone();
                                let response =
                                    client_clone.send_command(&mut cmd, None).await.ok()?;
                                match response {
                                    Value::BulkString(bytes) => {
                                        Some(String::from_utf8_lossy(&bytes).to_string())
                                    }
                                    Value::VerbatimString { text, .. } => Some(text),
                                    _ => None,
                                }
                            })
                            .await;

                            // Verify we got a new client ID (reconnection happened)
                            let new_client_id = utilities::extract_client_id(&client_info)
                                .expect("Failed to extract new client ID");
                            assert_ne!(
                                initial_client_id, new_client_id,
                                "Client ID should change after reconnection"
                            );
                        }
                        Ok(response) => {
                            // Command succeeded after reconnection
                            let new_client_info = match response {
                                Value::BulkString(bytes) => {
                                    String::from_utf8_lossy(&bytes).to_string()
                                }
                                Value::VerbatimString { text, .. } => text,
                                _ => panic!("Unexpected CLIENT INFO response type: {:?}", response),
                            };
                            let new_client_id = utilities::extract_client_id(&new_client_info)
                                .expect("Failed to extract new client ID");

                            // Client ID may or may not change depending on timing
                            if new_client_id != initial_client_id {
                                println!(
                                    "Reconnection detected: client ID changed from {} to {}",
                                    initial_client_id, new_client_id
                                );
                            }
                        }
                    }

                    // Verify we can still retrieve the previously set value after reconnection
                    let get_result = client
                        .send_command(redis::cmd("GET").arg(&test_key), None)
                        .await;
                    assert!(
                        get_result.is_ok(),
                        "GET after reconnection should succeed: {get_result:?}"
                    );
                    assert_eq!(
                        get_result.unwrap(),
                        Value::BulkString(test_value.as_bytes().to_vec().into()),
                        "GET should return the same value after reconnection"
                    );

                    cleanup();
                }
                Err(err) => {
                    cleanup();
                    panic!("Failed to create client with IAM authentication: {}", err);
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_request_timeout(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    request_timeout: Some(1), // milliseconds
                    shared_server: false,
                    ..Default::default()
                },
            )
            .await;
            let mut cmd = redis::Cmd::new();
            // Create a long running command to ensure we get into timeout
            cmd.arg("EVAL")
                .arg(
                    r#"
                    while (true)
                    do
                    redis.call('ping')
                    end
                "#,
                )
                .arg("0");
            let result = test_basics.client.send_command(&mut cmd, None).await;
            assert!(result.is_err());
            let err = result.unwrap_err();
            assert!(err.is_timeout(), "{err}");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_blocking_command_doesnt_raise_timeout_error(#[values(false, true)] use_cluster: bool) {
        // We test that the request timeout is based on the value specified in the blocking command argument,
        // and not on the one set in the client configuration. To achieve this, we execute a command designed to
        // be blocked until it reaches the specified command timeout. We set the client's request timeout to
        // a shorter duration than the blocking command's timeout. Subsequently, we confirm that we receive
        // a response from the server instead of encountering a timeout error.
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    request_timeout: Some(1), // milliseconds
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let mut cmd = redis::Cmd::new();
            cmd.arg("BLPOP").arg(generate_random_string(10)).arg(0.3); // server should return null after 300 millisecond
            let result = test_basics.client.send_command(&mut cmd, None).await;
            assert!(result.is_ok());
            assert_eq!(result.unwrap(), Value::Nil);
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_blocking_command_with_negative_timeout_returns_error(
        #[values(false, true)] use_cluster: bool,
    ) {
        // We test that when blocking command is passed with a negative timeout the command will return with an error
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    request_timeout: Some(1), // milliseconds
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut cmd = redis::Cmd::new();
            cmd.arg("BLPOP").arg(generate_random_string(10)).arg(-1);
            let result = test_basics.client.send_command(&mut cmd, None).await;
            assert!(result.is_err());
            let err = result.unwrap_err();
            assert_eq!(err.kind(), redis::ErrorKind::ResponseError);
            assert!(err.to_string().contains("negative"));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_blocking_command_with_zero_timeout_blocks_indefinitely(
        #[values(false, true)] use_cluster: bool,
    ) {
        // We test that when a blocking command is passed with a timeout duration of 0, it will block the client indefinitely
        block_on_all(async {
            let config = TestConfiguration {
                request_timeout: Some(1), // millisecond
                shared_server: true,
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, config).await;
            let key = generate_random_string(10);
            let future = async move {
                let mut cmd = redis::Cmd::new();
                cmd.arg("BLPOP").arg(key).arg(0); // `0` should block indefinitely
                test_basics.client.send_command(&mut cmd, None).await
            };
            // We execute the command with Tokio's timeout wrapper to prevent the test from hanging indefinitely.
            let tokio_timeout_result =
                tokio::time::timeout(DEFAULT_RESPONSE_TIMEOUT * 2, future).await;
            assert!(tokio_timeout_result.is_err());
        });
    }

    /// Serialized `ConnectionRequest` pointing at the backing test server, for
    /// seeding a scope pool. Standalone uses the single server address; cluster
    /// uses the node addresses (the scope layer resolves the concrete node for a
    /// slot from the parent client when one is supplied).
    fn scope_request_bytes(server: &BackingServer, configuration: &TestConfiguration) -> Vec<u8> {
        use protobuf::Message as _;
        let cluster_mode_enabled = matches!(server, BackingServer::Cluster(_));
        let addresses: Vec<redis::ConnectionAddr> = match server {
            BackingServer::Standalone(server) => vec![
                server
                    .as_ref()
                    .map(|s| s.get_client_addr())
                    .unwrap_or(get_shared_server_address(configuration.use_tls)),
            ],
            BackingServer::Cluster(cluster) => cluster
                .as_ref()
                .map(|c| c.get_server_addresses())
                .unwrap_or_else(|| get_shared_cluster_addresses(configuration.use_tls)),
        };
        let mut request = create_connection_request(&addresses, configuration);
        request.cluster_mode_enabled = cluster_mode_enabled;
        request
            .write_to_bytes()
            .expect("serialize scope connection request")
    }

    /// A live scope backed by a real connection to the test server, ready to
    /// execute commands via `send_scope_command`. Callers must invoke `release`
    /// when done to avoid leaking global scope-registry state between tests.
    struct ScopeHandle {
        client: Client,
        client_id: u64,
        scope_id: u64,
        pool: std::sync::Arc<glide_core::pool::ScopeMutex>,
        released: std::cell::Cell<bool>,
    }

    impl ScopeHandle {
        /// Seat a real scoped connection and acquire a scope_id for it.
        ///
        /// `routing_slot` selects the cluster node in cluster mode; it is ignored
        /// in standalone mode. A unique `client_id` avoids collisions in the
        /// process-global scope registry across serial test runs.
        async fn setup(client: Client, bytes: Vec<u8>, routing_slot: u16) -> ScopeHandle {
            let client_id = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos() as u64;

            glide_core::scope::register_client(client_id, client.clone());
            let pool = glide_core::pool::get_or_create_scope_pool(client_id, bytes.clone()).pool;

            // Resolve the target, then reserve via try_acquire (the
            // reserve-before-create contract) to get the guard; seating the
            // connection commits it.
            let target = glide_core::scope::resolve_scope_target(Some(&client), routing_slot)
                .await
                .expect("slot owner resolvable against live topology");
            let acquisition_slot = match &target {
                glide_core::pool::ScopeTarget::Standalone => None,
                glide_core::pool::ScopeTarget::ClusterPrimary(_) => Some(routing_slot),
            };
            let reservation = {
                let mut guard = pool.lock();
                match guard.try_acquire(
                    glide_core::pool::get_scope_registry(),
                    target.clone(),
                    client.current_database(),
                    acquisition_slot,
                ) {
                    glide_core::pool::ScopeAcquire::Reserved { reservation, .. } => reservation,
                    other => panic!("expected a fresh reservation from an empty pool: {other:?}"),
                }
            };
            let _ = glide_core::scope::create_scope_connection(
                pool.clone(),
                Some(&client),
                &bytes,
                target.clone(),
                reservation,
            )
            .await;

            let scope_id = {
                let mut guard = pool.lock();
                match guard.try_acquire(
                    glide_core::pool::get_scope_registry(),
                    target,
                    client.current_database(),
                    acquisition_slot,
                ) {
                    glide_core::pool::ScopeAcquire::Reused(scope_id) => scope_id,
                    other => panic!("failed to acquire scope (connection not seated): {other:?}"),
                }
            };

            ScopeHandle {
                client,
                client_id,
                scope_id,
                pool,
                released: std::cell::Cell::new(false),
            }
        }

        async fn send(&self, cmd_name: &str, args: &mut [Vec<u8>]) -> redis::RedisResult<Value> {
            glide_core::scope::send_scope_command(self.scope_id, cmd_name, args, &self.client).await
        }

        fn release(&self) {
            if self.released.replace(true) {
                return;
            }
            let handle = tokio::runtime::Handle::current();
            glide_core::scope::release_scope(self.scope_id, self.client_id, &handle);
            glide_core::scope::unregister_client(self.client_id);
        }
    }

    impl Drop for ScopeHandle {
        /// Teardown runs unconditionally, even when a test asserts before calling
        /// `release`, so a failed assertion cannot leak this client's registration
        /// into the process-global registry and poison the next serial test.
        fn drop(&mut self) {
            self.release();
        }
    }

    /// One core-owned acquire, `None` if the deadline passes.
    #[cfg(feature = "proto")]
    async fn acquire_scope_within(
        client_id: u64,
        bytes: &[u8],
        timeout: std::time::Duration,
    ) -> Option<u64> {
        glide_core::scope::acquire_scope(
            client_id,
            bytes.to_vec(),
            &tokio::runtime::Handle::current(),
            None,
            timeout,
        )
        .await
        .ok()
    }

    /// `max_total = N` must permit exactly N concurrent scopes, with N+1 the first
    /// rejection. Exercises the whole borrow path against a real server — reserve,
    /// create, reuse, and `in_use` accounting — which the reservation-layer unit
    /// test in `pool.rs` cannot reach on its own.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_scope_pool_permits_exactly_max_total_concurrent_scopes() {
        const MAX_TOTAL: u32 = 3;

        block_on_all(async {
            let configuration = TestConfiguration {
                shared_server: true,
                ..Default::default()
            };
            let test_basics = setup_test_basics(false, configuration.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &configuration);

            let client_id = 67_950_001_u64;
            glide_core::scope::register_client(client_id, test_basics.client.clone());
            glide_core::pool::get_client_scope_pools().insert(
                client_id,
                glide_core::pool::ScopePoolHandle::new(glide_core::pool::ScopePool::new(
                    glide_core::pool::ScopePoolConfig {
                        max_total: MAX_TOTAL,
                        ..Default::default()
                    },
                    bytes.clone(),
                    client_id,
                )),
            );

            let mut held = Vec::new();
            for i in 0..MAX_TOTAL {
                let scope_id =
                    acquire_scope_within(client_id, &bytes, std::time::Duration::from_secs(10))
                        .await
                        .unwrap_or_else(|| {
                            panic!("scope {} of {MAX_TOTAL} must be acquirable", i + 1)
                        });
                held.push(scope_id);
            }

            let over_capacity =
                acquire_scope_within(client_id, &bytes, std::time::Duration::from_millis(500))
                    .await;

            let runtime = tokio::runtime::Handle::current();
            for scope_id in &held {
                glide_core::scope::release_scope(*scope_id, client_id, &runtime);
            }
            glide_core::scope::unregister_client(client_id);
            glide_core::pool::get_client_scope_pools().remove(&client_id);

            let mut distinct = held.clone();
            distinct.sort_unstable();
            distinct.dedup();
            assert_eq!(
                distinct.len(),
                MAX_TOTAL as usize,
                "each concurrent scope must get its own connection, got {held:?}"
            );
            assert!(
                over_capacity.is_none(),
                "scope {} must be rejected while {MAX_TOTAL} are held, got {over_capacity:?}",
                MAX_TOTAL + 1
            );
        });
    }

    /// A scope on a read-only standalone client, its parent's error for a `SET`
    /// of `key`, and a normal client on the same server.
    async fn read_only_scope(key: &str) -> (ScopeHandle, redis::RedisError, TestBasics) {
        let config = TestConfiguration {
            shared_server: true,
            ..Default::default()
        };
        read_only_scope_on(config, key).await
    }

    /// [`read_only_scope`] on the server `config` describes.
    async fn read_only_scope_on(
        config: TestConfiguration,
        key: &str,
    ) -> (ScopeHandle, redis::RedisError, TestBasics) {
        use protobuf::Message as _;
        let checker = setup_test_basics(false, config.clone()).await;
        let bytes = scope_request_bytes(&checker.server, &config);
        let mut request =
            glide_core::connection_request::ConnectionRequest::parse_from_bytes(&bytes).unwrap();
        request.read_only = Some(true);
        let mut parent = Client::new(request.into(), None).await.unwrap();
        let parent_err = parent
            .send_command(cmd("SET").arg(key).arg("v"), None)
            .await
            .expect_err("a read-only client rejects SET");
        (
            ScopeHandle::setup(parent, bytes, 0).await,
            parent_err,
            checker,
        )
    }

    /// A scope of a read-only standalone client rejects a write with its parent's
    /// error and sends nothing.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_scope_rejects_write() {
        block_on_all(async move {
            let key = generate_random_string(10);
            let (scope, parent_err, mut checker) = read_only_scope(&key).await;
            let id = match scope.send("CLIENT", &mut [b"ID".to_vec()]).await {
                Ok(Value::Int(id)) => id,
                other => panic!(
                    "expected CLIENT ID through the scope to return an integer, got {other:?}"
                ),
            };
            let err = scope
                .send("set", &mut [key.clone().into_bytes(), b"v".to_vec()])
                .await
                .expect_err("a read-only scope rejects SET");
            assert_eq!(err.kind(), redis::ErrorKind::ReadOnly, "got: {err}");
            assert_eq!(err.to_string(), parent_err.to_string());
            assert_eq!(
                checker
                    .client
                    .send_command(cmd("EXISTS").arg(&key), None)
                    .await,
                Ok(Value::Int(0)),
                "the rejected scope write must not reach the server"
            );
            let mut list = cmd("CLIENT");
            list.arg("LIST").arg("ID").arg(id);
            let scope_client = checker.client.send_command(&mut list, None).await;
            let scope_client: String =
                redis::from_owned_redis_value(scope_client.unwrap()).unwrap();
            assert!(
                scope_client.contains(" cmd=client"),
                "nothing must follow CLIENT ID on the scope connection: {scope_client}"
            );
            scope.release();
        });
    }

    /// A scope of a read-only standalone client still runs reads.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_scope_runs_read() {
        block_on_all(async move {
            let key = generate_random_string(10);
            let (scope, _, _checker) = read_only_scope(&key).await;
            assert_eq!(
                scope.send("GET", &mut [key.into_bytes()]).await,
                Ok(Value::Nil)
            );
            scope.release();
        });
    }

    /// A scope of a read-only standalone client accepts the transaction commands
    /// in any letter case and runs a transaction of reads.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_scope_runs_transaction_of_reads() {
        block_on_all(async move {
            let key = generate_random_string(10);
            let (scope, _, _checker) = read_only_scope(&key).await;
            let k = || vec![key.clone().into_bytes()];
            assert_eq!(scope.send("watch", &mut k()).await, Ok(Value::Okay));
            assert_eq!(scope.send("unwatch", &mut []).await, Ok(Value::Okay));
            assert_eq!(scope.send("multi", &mut []).await, Ok(Value::Okay));
            assert_eq!(scope.send("discard", &mut []).await, Ok(Value::Okay));
            assert_eq!(scope.send("multi", &mut []).await, Ok(Value::Okay));
            assert_eq!(
                scope.send("get", &mut k()).await,
                Ok(Value::SimpleString("QUEUED".to_string()))
            );
            assert_eq!(
                scope.send("exec", &mut []).await,
                Ok(Value::Array(vec![Value::Nil]))
            );
            scope.release();
        });
    }

    /// A write rejected inside MULTI fails with the parent's error and aborts the
    /// transaction the way the server does for a command it refuses to queue:
    /// later commands still queue, and EXEC fails with the server's own EXECABORT.
    /// `unanswered` holds the scope's GET behind a read on a paused server, and the
    /// write must still fail within the request timeout.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_scope_write_aborts_transaction(#[values(false, true)] unanswered: bool) {
        block_on_all(async move {
            let key = generate_random_string(10);
            let config = TestConfiguration {
                shared_server: !unanswered,
                ..Default::default()
            };
            let (scope, parent_err, mut checker) = read_only_scope_on(config, &key).await;
            assert_eq!(scope.send("multi", &mut []).await, Ok(Value::Okay));
            if unanswered {
                // A paused server refuses a GET with no key at once, so the GET
                // only goes unanswered queued behind a command the pause holds.
                let mut pause = cmd("CLIENT");
                pause.arg("PAUSE").arg(2000);
                checker.client.send_command(&mut pause, None).await.unwrap();
                let held = scope.send("GET", &mut [key.clone().into_bytes()]).await;
                assert!(held.is_err_and(|e| e.is_timeout()));
            }
            let started = std::time::Instant::now();
            let rejected = scope
                .send("SET", &mut [key.into_bytes(), b"v".to_vec()])
                .await
                .expect_err("rejected");
            assert!(started.elapsed() < DEFAULT_RESPONSE_TIMEOUT * 4);
            assert_eq!(rejected.to_string(), parent_err.to_string());
            // Once the server answers again.
            retry(|| {
                let mut client = checker.client.clone();
                async move { client.send_command(&mut cmd("PING"), None).await.ok() }
            })
            .await;
            assert_eq!(
                scope
                    .send("CLIENT", &mut [b"SETNAME".to_vec(), b"aborted".to_vec()])
                    .await,
                Ok(Value::SimpleString("QUEUED".to_string()))
            );
            let err = scope.send("exec", &mut []).await.expect_err("EXEC aborts");

            // The server's own EXECABORT, for a command it refused to queue.
            checker
                .client
                .send_command(&mut cmd("MULTI"), None)
                .await
                .unwrap();
            let _ = checker.client.send_command(&mut cmd("GET"), None).await;
            let server_err = checker
                .client
                .send_command(&mut cmd("EXEC"), None)
                .await
                .expect_err("the server aborts the transaction");
            assert_eq!(err.kind(), redis::ErrorKind::ExecAbortError, "got: {err}");
            assert_eq!(err.to_string(), server_err.to_string());
            scope.release();
        });
    }

    /// A re-AUTH pending when a rejected write aborts a scoped transaction runs
    /// once, after EXEC.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_read_only_scope_reauths_after_aborted_transaction() {
        block_on_all(async move {
            let password = "ReallySecurePassword".to_string();
            let config = TestConfiguration {
                shared_server: false,
                connection_info: Some(RedisConnectionInfo {
                    username: Some("scopeuser".to_string()),
                    password: Some(password.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let key = generate_random_string(10);
            let (scope, _, _checker) = read_only_scope_on(config, &key).await;
            assert_eq!(scope.send("MULTI", &mut []).await, Ok(Value::Okay));
            let mut parent = scope.client.clone();
            parent
                .update_connection_password(Some(password), true)
                .await
                .unwrap();
            let mut set = [key.into_bytes(), b"v".to_vec()];
            scope.send("SET", &mut set).await.expect_err("rejected");
            scope.send("EXEC", &mut []).await.expect_err("aborted");

            // Sent with no parent client, so reading the count re-authenticates nothing.
            let auth_calls = || async {
                let info = [b"commandstats".to_vec()];
                let raw =
                    glide_core::scope::execute_scope_command(scope.scope_id, "INFO", &info, None);
                auth_calls_from_info(raw.await.unwrap())
            };
            let before = auth_calls().await;
            scope.send("PING", &mut []).await.unwrap();
            assert_eq!(auth_calls().await - before, 1, "one re-AUTH, after EXEC");
            scope.release();
        });
    }

    /// A scope whose last command failed because its re-AUTH was answered QUEUED,
    /// in a transaction the scope doesn't know is open.
    ///
    /// The scope clears its transaction flag on `DISCARD extra` before sending it,
    /// and the server rejects it, so the transaction stays open. The re-AUTH is then
    /// queued instead of run. Counting it as applied would send the command into
    /// the transaction and leave the connection on the old credential.
    #[cfg(feature = "proto")]
    async fn scope_with_a_queued_reauth() -> (ScopeHandle, Vec<u8>, TestBasics) {
        scope_with_a_queued_reauth_on(&[], ("PING", vec![])).await
    }

    /// [`scope_with_a_queued_reauth`], running `before` first and failing `refused`
    /// instead of PING.
    #[cfg(feature = "proto")]
    async fn scope_with_a_queued_reauth_on(
        before: &[(&str, Vec<Vec<u8>>)],
        refused: (&str, Vec<Vec<u8>>),
    ) -> (ScopeHandle, Vec<u8>, TestBasics) {
        let password = "ReallySecurePassword".to_string();
        let config = TestConfiguration {
            shared_server: false,
            connection_info: Some(RedisConnectionInfo {
                username: Some("scopeuser".to_string()),
                password: Some(password.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let test_basics = setup_test_basics(false, config.clone()).await;
        let bytes = scope_request_bytes(&test_basics.server, &config);
        let scope = ScopeHandle::setup(test_basics.client.clone(), bytes.clone(), 0).await;
        for (name, args) in before {
            let mut args = args.clone();
            scope.send(name, &mut args).await.unwrap();
        }
        assert_eq!(scope.send("MULTI", &mut []).await, Ok(Value::Okay));
        scope
            .send("DISCARD", &mut [b"extra".to_vec()])
            .await
            .expect_err("the server rejects DISCARD with an argument");
        // An immediate AUTH advances the generation; a store-only update doesn't.
        let mut parent = scope.client.clone();
        parent
            .update_connection_password(Some(password), true)
            .await
            .unwrap();

        let (name, mut args) = refused;
        let err = scope
            .send(name, &mut args)
            .await
            .expect_err("a queued re-AUTH fails the command");
        assert_eq!(err.kind(), redis::ErrorKind::ClientError, "got: {err}");
        assert!(
            err.to_string().contains("re-authentication was queued"),
            "got: {err}"
        );
        (scope, bytes, test_basics)
    }

    /// After a queued re-AUTH, the scope knows the transaction is open: DISCARD
    /// reaches the server, and the next command re-authenticates.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_scope_reauth_queued_in_an_untracked_transaction() {
        block_on_all(async move {
            let (scope, _bytes, _test_basics) = scope_with_a_queued_reauth().await;
            assert_eq!(scope.send("DISCARD", &mut []).await, Ok(Value::Okay));
            // Sent with no parent client, so reading the count re-authenticates nothing.
            let auth_calls = || async {
                let info = [b"commandstats".to_vec()];
                let raw =
                    glide_core::scope::execute_scope_command(scope.scope_id, "INFO", &info, None);
                auth_calls_from_info(raw.await.unwrap())
            };
            let before = auth_calls().await;
            assert_eq!(
                scope.send("PING", &mut []).await,
                Ok(Value::SimpleString("PONG".to_string()))
            );
            assert_eq!(
                auth_calls().await - before,
                1,
                "the re-AUTH ran after DISCARD"
            );
            scope.release();
        });
    }

    /// A scope released right after a queued re-AUTH sends DISCARD on release, so
    /// the next borrow of its connection is outside the transaction.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_scope_released_after_a_queued_reauth_leaves_no_transaction() {
        block_on_all(async move {
            let (scope, bytes, _test_basics) = scope_with_a_queued_reauth().await;
            let runtime = tokio::runtime::Handle::current();
            // Released without unregistering the client, so its pool can lend the
            // connection again; the guard unregisters it even if an assertion fails.
            struct Unregister(u64);
            impl Drop for Unregister {
                fn drop(&mut self) {
                    glide_core::scope::unregister_client(self.0);
                }
            }
            let _unregister = Unregister(scope.client_id);
            glide_core::scope::release_scope(scope.scope_id, scope.client_id, &runtime);
            scope.released.set(true);
            retry(|| async { (scope.pool.lock().idle.len() == 1).then_some(()) }).await;

            let next =
                acquire_scope_within(scope.client_id, &bytes, std::time::Duration::from_secs(5))
                    .await
                    .expect("the released connection is lent again");
            assert_eq!(
                glide_core::scope::send_scope_command(next, "PING", &mut [], &scope.client).await,
                Ok(Value::SimpleString("PONG".to_string())),
                "the next borrow is outside the transaction"
            );
            glide_core::scope::release_scope(next, scope.client_id, &runtime);
        });
    }

    /// A keyed command refused by a queued re-AUTH doesn't pin an unkeyed cluster
    /// scope to its slot: after DISCARD, a key in another slot of the same node
    /// still goes through.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_scope_command_refused_by_a_queued_reauth_pins_no_slot() {
        block_on_all(async move {
            let password = "ReallySecurePassword".to_string();
            let config = TestConfiguration {
                shared_server: false,
                connection_info: Some(RedisConnectionInfo {
                    username: Some("scopeuser".to_string()),
                    password: Some(password.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let test_basics = setup_test_basics(true, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let client = test_basics.client.clone();
            let client_id = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos() as u64;
            glide_core::scope::register_client(client_id, client.clone());
            struct Unregister(u64);
            impl Drop for Unregister {
                fn drop(&mut self) {
                    glide_core::scope::unregister_client(self.0);
                }
            }
            let _unregister = Unregister(client_id);
            // No routing slot: the scope isn't tied to a slot until its first
            // keyed command.
            let scope_id =
                acquire_scope_within(client_id, &bytes, std::time::Duration::from_secs(5))
                    .await
                    .expect("an unkeyed cluster scope");
            let send = |name: &'static str, args: Vec<Vec<u8>>| {
                let client = client.clone();
                async move {
                    let mut args = args;
                    glide_core::scope::send_scope_command(scope_id, name, &mut args, &client).await
                }
            };

            // Two keys in different slots, both served by the scope's node.
            let nodes = match glide_core::scope::execute_scope_command(
                scope_id,
                "CLUSTER",
                &[b"NODES".to_vec()],
                None,
            )
            .await
            .unwrap()
            {
                Value::BulkString(b) => String::from_utf8(b.to_vec()).unwrap(),
                Value::VerbatimString { text, .. } => text,
                other => panic!("CLUSTER NODES: {other:?}"),
            };
            let myself = nodes
                .lines()
                .find(|line| line.contains("myself"))
                .expect("the scope's node in CLUSTER NODES");
            let ranges: Vec<(u16, u16)> = myself
                .split_whitespace()
                .skip(8)
                .filter(|field| !field.starts_with('['))
                .map(|field| match field.split_once('-') {
                    Some((a, b)) => (a.parse().unwrap(), b.parse().unwrap()),
                    None => (field.parse().unwrap(), field.parse().unwrap()),
                })
                .collect();
            let on_node = |slot: u16| ranges.iter().any(|&(a, b)| (a..=b).contains(&slot));
            let mut keys = (0..100_000)
                .map(|i| format!("{{pin{i}}}k"))
                .filter(|key| on_node(get_slot(key.as_bytes())));
            let first = keys.next().expect("a key on the scope's node");
            let second = keys
                .find(|key| get_slot(key.as_bytes()) != get_slot(first.as_bytes()))
                .expect("a second slot on the scope's node");

            assert_eq!(send("MULTI", vec![]).await, Ok(Value::Okay));
            send("DISCARD", vec![b"extra".to_vec()])
                .await
                .expect_err("the server rejects DISCARD with an argument");
            let mut parent = client.clone();
            parent
                .update_connection_password(Some(password), true)
                .await
                .unwrap();
            let err = send("GET", vec![first.into_bytes()])
                .await
                .expect_err("a queued re-AUTH fails the command");
            assert!(
                err.to_string().contains("re-authentication was queued"),
                "got: {err}"
            );
            assert_eq!(send("DISCARD", vec![]).await, Ok(Value::Okay));

            assert_eq!(
                send("GET", vec![second.into_bytes()]).await,
                Ok(Value::Nil),
                "the refused GET left no slot pinned"
            );
            glide_core::scope::release_scope(
                scope_id,
                client_id,
                &tokio::runtime::Handle::current(),
            );
        });
    }

    /// A command refused by a queued re-AUTH wasn't sent, so the scope doesn't
    /// record it: a refused `SELECT 0` after `SELECT 5` leaves the connection
    /// tracked on database 5, and release moves it back to 0.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_scope_command_refused_by_a_queued_reauth_is_not_tracked() {
        block_on_all(async move {
            let (scope, bytes, _test_basics) = scope_with_a_queued_reauth_on(
                &[("SELECT", vec![b"5".to_vec()])],
                ("SELECT", vec![b"0".to_vec()]),
            )
            .await;
            {
                let conn = glide_core::pool::get_scope_registry()
                    .get(&scope.scope_id)
                    .expect("scope entry present")
                    .connection
                    .clone();
                let conn = conn.try_lock().expect("no command in flight");
                assert_eq!(
                    conn.state.selected_db, 5,
                    "the refused SELECT 0 is not recorded"
                );
                assert!(conn.state.multi_active, "the transaction is marked open");
            }
            assert_eq!(scope.send("DISCARD", &mut []).await, Ok(Value::Okay));
            let runtime = tokio::runtime::Handle::current();
            struct Unregister(u64);
            impl Drop for Unregister {
                fn drop(&mut self) {
                    glide_core::scope::unregister_client(self.0);
                }
            }
            let _unregister = Unregister(scope.client_id);
            glide_core::scope::release_scope(scope.scope_id, scope.client_id, &runtime);
            scope.released.set(true);
            retry(|| async { (scope.pool.lock().idle.len() == 1).then_some(()) }).await;

            let next =
                acquire_scope_within(scope.client_id, &bytes, std::time::Duration::from_secs(5))
                    .await
                    .expect("the released connection is lent again");
            let info = glide_core::scope::send_scope_command(
                next,
                "CLIENT",
                &mut [b"INFO".to_vec()],
                &scope.client,
            )
            .await
            .unwrap();
            let info = match info {
                Value::BulkString(b) => String::from_utf8(b.to_vec()).unwrap(),
                Value::VerbatimString { text, .. } => text,
                other => panic!("CLIENT INFO: {other:?}"),
            };
            assert!(
                info.split_whitespace().any(|field| field == "db=0"),
                "release restored database 0: {info}"
            );
            glide_core::scope::release_scope(next, scope.client_id, &runtime);
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scoped_blocking_command_with_zero_timeout_blocks_indefinitely(
        #[values(false, true)] use_cluster: bool,
    ) {
        // A blocking command issued through a scoped connection must honour the
        // command's own timeout (0 = block forever), not the client's flat
        // request_timeout. With request_timeout set to 1ms, a naive implementation
        // would abort BLPOP almost immediately; the correct behaviour is to keep
        // blocking. We confirm this by racing the scoped BLPOP against a Tokio
        // timeout: if the scope still hasn't returned when the Tokio timeout
        // fires, the command was (correctly) still blocking.
        block_on_all(async {
            let config = TestConfiguration {
                request_timeout: Some(1), // millisecond
                shared_server: true,
                ..Default::default()
            };
            let test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(test_basics.client, bytes, routing_slot).await;

            let future = async {
                // `0` should block indefinitely; nothing is ever pushed to `key`.
                let mut args = vec![key.into_bytes(), b"0".to_vec()];
                scope.send("BLPOP", &mut args).await
            };

            // If BLPOP were incorrectly bounded by the 1ms request_timeout, this
            // future would resolve well before the Tokio timeout. An elapsed error
            // means it was still blocking, which is what we want.
            let tokio_timeout_result =
                tokio::time::timeout(DEFAULT_RESPONSE_TIMEOUT * 2, future).await;
            assert!(
                tokio_timeout_result.is_err(),
                "scoped BLPOP with a 0 timeout returned early instead of blocking: {tokio_timeout_result:?}"
            );

            scope.release();
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scoped_blocking_command_honours_finite_command_timeout(
        #[values(false, true)] use_cluster: bool,
    ) {
        // A blocking command with a FINITE timeout must honour its own command-level
        // deadline through the scope layer, not the much shorter flat request_timeout.
        // With request_timeout = 1s and BLPOP <key> 5, a naive implementation bounded
        // by request_timeout would return at ~1s; the correct behaviour (get_request_timeout
        // -> Some(5s) for the blocking arg) keeps blocking until the command's own 5s
        // deadline. We assert the call lasted clearly longer than the flat 1s timeout
        // (> 2s, generous to avoid flakiness) rather than an exact 5s.
        block_on_all(async {
            let config = TestConfiguration {
                request_timeout: Some(1000), // 1s flat request timeout
                shared_server: true,
                ..Default::default()
            };
            let test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(test_basics.client, bytes, routing_slot).await;

            let started = std::time::Instant::now();
            // `5` = block up to 5 seconds; nothing is ever pushed to `key`, so this
            // returns only when the command's own deadline elapses.
            let mut args = vec![key.into_bytes(), b"5".to_vec()];
            let result = scope.send("BLPOP", &mut args).await;
            let elapsed = started.elapsed();

            assert!(
                elapsed > std::time::Duration::from_secs(2),
                "scoped BLPOP with a 5s timeout returned after {elapsed:?}, which is at \
                 or below the 1s flat request_timeout — the per-command timeout was not honoured"
            );

            // The command must reach its own 5s server-side deadline cleanly: BLPOP on
            // an empty key at its timeout returns a nil reply. Asserting the nil success
            // (rather than merely `is_ok()` or just the timing) rejects both a spurious
            // non-nil success and any post-2s connection/protocol error, which would
            // otherwise satisfy the timing check alone.
            assert_eq!(
                result,
                Ok(Value::Nil),
                "scoped BLPOP should return a nil reply at its command deadline, got {result:?}"
            );

            scope.release();
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scoped_blocking_command_clean_protocol_error_reuses_connection(
        #[values(false, true)] use_cluster: bool,
    ) {
        // A blocking command that fails with a clean protocol error never armed a
        // server-side waiter, so its connection stays reusable and must be returned
        // to the idle pool on release — not churned. We trigger the deterministic
        // WRONGTYPE case: SET a string key, then BLPOP it (BLPOP on a non-list
        // returns WRONGTYPE immediately). Pre-fix (poison-on-any-error) the released
        // connection was discarded; post-fix it is reused.
        block_on_all(async {
            let config = TestConfiguration {
                request_timeout: Some(1000),
                shared_server: true,
                ..Default::default()
            };
            let test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(test_basics.client, bytes, routing_slot).await;

            // Make the key a string so BLPOP on it fails fast with WRONGTYPE.
            let mut set_args = vec![key.clone().into_bytes(), b"not-a-list".to_vec()];
            scope
                .send("SET", &mut set_args)
                .await
                .expect("SET should succeed");

            let mut blpop_args = vec![key.into_bytes(), b"0".to_vec()];
            let result = scope.send("BLPOP", &mut blpop_args).await;
            assert!(
                result.is_err(),
                "expected WRONGTYPE error from BLPOP on a string key, got {result:?}"
            );
            let err = result.unwrap_err();
            assert!(
                !err.is_timeout() && !err.is_io_error(),
                "WRONGTYPE must be a clean protocol error, not timeout/io: {err:?}"
            );

            scope.release();

            // A clean protocol error leaves the connection reusable: it is returned
            // to idle and still counted, rather than discarded.
            let pool = scope.pool.lock();
            assert!(
                !pool.idle.is_empty(),
                "connection with a clean protocol error was discarded instead of reused"
            );
            assert_eq!(
                pool.total_count.load(std::sync::atomic::Ordering::Acquire),
                1,
                "reusable connection was dropped from the pool total"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scoped_blocking_command_cancelled_connection_is_not_reused(
        #[values(false, true)] use_cluster: bool,
    ) {
        // When a scoped blocking command is cancelled while still in flight (its
        // future dropped before the server responds), the underlying connection
        // may still have an armed server-side waiter. Returning such a connection
        // to the idle pool would let it silently swallow a later, unrelated push
        // to the same key instead of delivering it to a legitimate consumer. The
        // fix marks the connection unrecoverable and discards it on release. We
        // assert that observable outcome: after cancelling an in-flight scoped
        // BLPOP and releasing the scope, the connection is neither returned to the
        // idle pool nor left counted, so it cannot be handed out again.
        block_on_all(async {
            let config = TestConfiguration {
                request_timeout: Some(1), // millisecond
                shared_server: true,
                ..Default::default()
            };
            let test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(test_basics.client, bytes, routing_slot).await;

            // Start a blocking BLPOP that will never complete (nothing is pushed),
            // then cancel it by letting a short Tokio timeout elapse. Dropping the
            // future mid-flight leaves the connection's blocking-in-flight marker
            // set, which release must treat as unrecoverable.
            let cancelled = {
                let key = key.clone();
                tokio::time::timeout(std::time::Duration::from_millis(300), async {
                    let mut args = vec![key.into_bytes(), b"0".to_vec()];
                    scope.send("BLPOP", &mut args).await
                })
                .await
            };
            assert!(
                cancelled.is_err(),
                "expected the in-flight scoped BLPOP to be cancelled, got {cancelled:?}"
            );

            scope.release();

            // The discarded connection must not be reusable: not parked as idle,
            // not tracked as in-use, and not counted toward the pool total.
            let pool = scope.pool.lock();
            assert!(
                pool.idle.is_empty(),
                "cancelled blocking connection was returned to the idle pool"
            );
            assert!(
                pool.in_use.is_empty(),
                "released scope is still marked in-use"
            );
            assert_eq!(
                pool.total_count.load(std::sync::atomic::Ordering::Acquire),
                0,
                "discarded blocking connection was still counted in the pool total"
            );
            drop(pool);
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scoped_release_contended_lock_reclaims_slot_synchronously(
        #[values(false, true)] use_cluster: bool,
    ) {
        // A command still holding the connection at release (a native BLPOP
        // whose binding-side await was cancelled) must not gate slot reclaim on
        // it: a decrement deferred until the lock frees leaks the slot forever
        // for an unbounded blocking command.
        //
        // Hold the connection's lock for the whole test, mirroring a
        // never-completing BLPOP, and assert total_count returns to 0 at once.
        block_on_all(async {
            let config = TestConfiguration {
                request_timeout: Some(1), // millisecond
                shared_server: true,
                ..Default::default()
            };
            let test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(test_basics.client, bytes, routing_slot).await;

            // A seated + acquired scope means the slot is counted.
            {
                let pool = scope.pool.lock();
                assert_eq!(
                    pool.total_count.load(std::sync::atomic::Ordering::Acquire),
                    1,
                    "expected one counted connection before release"
                );
            }

            // Grab and hold the connection lock the way an in-flight, never
            // completing blocking command would. This clone keeps the Arc alive
            // and the lock held for the duration of release().
            let registry = glide_core::pool::get_scope_registry();
            let conn_arc = registry
                .get(&scope.scope_id)
                .expect("scope entry present before release")
                .connection
                .clone();
            let _held = conn_arc
                .try_lock()
                .expect("test should be sole holder before release");

            // Drive release() directly so the branch is deterministic. We hold the
            // pool lock ourselves (as release_scope's Ok arm does) and stay inside
            // the runtime so the best-effort cleanup task has a reactor.
            {
                let mut pool = scope.pool.lock();
                let reclaimed = pool.release(scope.scope_id, registry);
                assert!(reclaimed, "release should report the scope was reclaimed");

                // We still hold the connection lock, so a lock-gated decrement
                // could not have run yet.
                assert_eq!(
                    pool.total_count.load(std::sync::atomic::Ordering::Acquire),
                    0,
                    "pool slot was not reclaimed synchronously on the contended \
                     release path — the blocking command's held lock leaked it"
                );
                assert!(
                    pool.in_use.is_empty(),
                    "released scope is still marked in-use"
                );
            }

            // Never released `_held`, mirroring an unbounded BLPOP that never
            // completes; the slot must already be reclaimed regardless.
            drop(_held);
        });
    }

    /// Whether the server shows connection `conn_id`, on the node owning `slot`,
    /// blocked in BLPOP. Filtered by id because the server is shared.
    async fn blocked_blpop_clients(
        client: &mut Client,
        use_cluster: bool,
        slot: u16,
        conn_id: i64,
    ) -> usize {
        let routing = use_cluster.then(|| {
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                slot,
                SlotAddr::Master,
            )))
        });
        let mut list = cmd("CLIENT");
        list.arg("LIST");
        let list = match client.send_command(&mut list, routing).await {
            Ok(Value::BulkString(b)) => String::from_utf8_lossy(&b).into_owned(),
            Ok(Value::VerbatimString { text, .. }) => text,
            other => panic!("unexpected CLIENT LIST reply: {other:?}"),
        };
        let id_field = format!("id={conn_id} ");
        list.lines()
            .filter(|l| {
                l.starts_with(&id_field)
                    && l.contains("cmd=blpop")
                    && l.split(' ')
                        .any(|f| f.starts_with("flags=") && f.contains('b'))
            })
            .count()
    }

    /// Polls until connection `conn_id` is no longer blocked in BLPOP or a deadline passes.
    async fn blocked_blpop_clients_after_settle(
        client: &mut Client,
        use_cluster: bool,
        slot: u16,
        conn_id: i64,
    ) -> usize {
        for _ in 0..40 {
            if blocked_blpop_clients(client, use_cluster, slot, conn_id).await == 0 {
                return 0;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        blocked_blpop_clients(client, use_cluster, slot, conn_id).await
    }

    /// Starts an unbounded scoped BLPOP and waits until the server shows it blocked.
    /// Returns the task and the scope connection's server-side id.
    async fn spawn_blocked_scoped_blpop(
        test_basics: &mut TestBasics,
        scope: &ScopeHandle,
        key: String,
        use_cluster: bool,
        slot: u16,
    ) -> (tokio::task::JoinHandle<redis::RedisResult<Value>>, i64) {
        let conn_id = match scope.send("CLIENT", &mut [b"ID".to_vec()]).await {
            Ok(Value::Int(id)) => id,
            other => panic!("unexpected CLIENT ID reply: {other:?}"),
        };
        let (scope_id, client) = (scope.scope_id, test_basics.client.clone());
        let blpop = tokio::spawn(async move {
            let mut args = vec![key.into_bytes(), b"0".to_vec()];
            glide_core::scope::send_scope_command(scope_id, "BLPOP", &mut args, &client).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            blocked_blpop_clients(&mut test_basics.client, use_cluster, slot, conn_id).await,
            1,
            "precondition: the scoped BLPOP is blocked server-side"
        );
        (blpop, conn_id)
    }

    /// Releasing a scope whose blocking command was abandoned
    /// closes its socket, so the server drops the waiter instead of letting it
    /// consume a later push. Covers both a binding that leaves the native command
    /// running and a caller that drops its future.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_released_scope_closes_socket_under_blocking_command(
        #[values(false, true)] use_cluster: bool,
        #[values(false, true)] future_dropped: bool,
    ) {
        block_on_all(async {
            let config = TestConfiguration {
                shared_server: true,
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let slot = glide_core::pool::slot_for_key(key.as_bytes());
            let scope = ScopeHandle::setup(test_basics.client.clone(), bytes, slot).await;
            let (blpop, conn_id) =
                spawn_blocked_scoped_blpop(&mut test_basics, &scope, key, use_cluster, slot).await;
            let blpop = if future_dropped {
                blpop.abort();
                assert!(blpop.await.expect_err("aborted").is_cancelled());
                None
            } else {
                Some(blpop)
            };

            glide_core::scope::release_scope(
                scope.scope_id,
                scope.client_id,
                &tokio::runtime::Handle::current(),
            );
            assert_eq!(
                blocked_blpop_clients_after_settle(
                    &mut test_basics.client,
                    use_cluster,
                    slot,
                    conn_id
                )
                .await,
                0,
                "the released scope's socket is still open with BLPOP blocked"
            );
            if let Some(blpop) = blpop {
                assert!(blpop.await.expect("join").is_err());
            }
        });
    }

    /// A pooled client built from the test server's request, borrowed from a pool of one.
    async fn borrowed_pooled_client(
        server: &BackingServer,
        configuration: &TestConfiguration,
    ) -> (std::sync::Arc<glide_core::pool::PoolMutex>, u64, Client) {
        use protobuf::Message as _;
        let bytes = scope_request_bytes(server, configuration);
        let request =
            glide_core::connection_request::ConnectionRequest::parse_from_bytes(&bytes).unwrap();
        let client = Client::new(request.into(), None)
            .await
            .expect("pooled client connects");
        let pool_arc = std::sync::Arc::new(glide_core::pool::PoolMutex::new(
            glide_core::pool::ClientPool::new(glide_core::pool::PoolConfig {
                max_size: 1,
                min_idle: 0,
                idle_timeout: std::time::Duration::from_secs(300),
                request_timeout: std::time::Duration::from_secs(1),
                test_on_borrow: false,
                connection_request: bytes,
                is_async: true,
                configured_database_id: 0,
                abandon_timeout: std::time::Duration::from_secs(300),
            })
            .expect("valid pool config"),
        ));
        let client_id = {
            let mut pool = pool_arc.lock();
            let id = pool.add_client(client.clone());
            assert_eq!(pool.try_acquire(), id as i64);
            id
        };
        (pool_arc, client_id, client)
    }

    fn slot_route(use_cluster: bool, slot: u16) -> Option<RoutingInfo> {
        use_cluster.then(|| {
            RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                slot,
                SlotAddr::Master,
            )))
        })
    }

    /// The server-side id of `client`'s connection to the node owning `slot`.
    async fn connection_id_for_slot(client: &mut Client, use_cluster: bool, slot: u16) -> i64 {
        match client
            .send_command(
                &mut cmd("CLIENT").arg("ID").to_owned(),
                slot_route(use_cluster, slot),
            )
            .await
        {
            Ok(Value::Int(id)) => id,
            other => panic!("unexpected CLIENT ID reply: {other:?}"),
        }
    }

    /// The `CLIENT LIST` line for `conn_id` on the node owning `slot`, empty once it is gone.
    async fn client_list_line(
        client: &mut Client,
        use_cluster: bool,
        slot: u16,
        conn_id: i64,
    ) -> String {
        let mut list = cmd("CLIENT");
        list.arg("LIST").arg("ID").arg(conn_id);
        match client
            .send_command(&mut list, slot_route(use_cluster, slot))
            .await
        {
            Ok(Value::BulkString(b)) => String::from_utf8_lossy(&b).into_owned(),
            Ok(Value::VerbatimString { text, .. }) => text,
            other => panic!("unexpected CLIENT LIST reply: {other:?}"),
        }
    }

    /// Polls until the server shows `conn_id` running `command`.
    async fn wait_until_running(
        client: &mut Client,
        use_cluster: bool,
        slot: u16,
        conn_id: i64,
        command: &str,
    ) {
        let field = format!("cmd={command} ");
        for _ in 0..40 {
            if client_list_line(client, use_cluster, slot, conn_id)
                .await
                .contains(&field)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("precondition: connection {conn_id} never showed {field}");
    }

    /// Releasing a pooled client with a blocking command in flight closes its
    /// socket, so the server drops the waiter instead of letting it take later data.
    /// A-B: pre-fix the socket stays open with BLPOP blocked.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_released_pooled_client_closes_socket_under_blocking_command(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let config = TestConfiguration {
                shared_server: true,
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let key = generate_random_string(10);
            let slot = glide_core::pool::slot_for_key(key.as_bytes());
            let (pool_arc, client_id, mut pooled) =
                borrowed_pooled_client(&test_basics.server, &config).await;
            let conn_id = connection_id_for_slot(&mut pooled, use_cluster, slot).await;

            // What a binding does around a blocking dispatch.
            glide_core::pool::get_blocking_flag(client_id)
                .expect("pooled client has a flag")
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            let blpop = tokio::spawn(async move {
                pooled
                    .send_command(cmd("BLPOP").arg(key).arg(0), None)
                    .await
            });
            wait_until_running(&mut test_basics.client, use_cluster, slot, conn_id, "blpop").await;

            glide_core::pool::release_client_async(pool_arc, client_id).await;

            assert_eq!(
                blocked_blpop_clients_after_settle(
                    &mut test_basics.client,
                    use_cluster,
                    slot,
                    conn_id
                )
                .await,
                0,
                "the released client's socket is still open with BLPOP blocked"
            );
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), blpop)
                .await
                .expect("the blocked send returns once its socket closes")
                .expect("join");
            assert!(result.is_err(), "BLPOP on a killed socket: {result:?}");
        });
    }

    /// The same for `XREADGROUP ... BLOCK 0`: an entry added after the release
    /// stays out of the released consumer's pending list. A-B: pre-fix the orphaned
    /// read takes it, so the PEL holds 1.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_released_pooled_client_xreadgroup_takes_no_later_entry() {
        block_on_all(async {
            let config = TestConfiguration {
                shared_server: true,
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(false, config.clone()).await;
            let stream = generate_random_string(10);
            test_basics
                .client
                .send_command(
                    cmd("XGROUP")
                        .arg("CREATE")
                        .arg(&stream)
                        .arg("g")
                        .arg("$")
                        .arg("MKSTREAM"),
                    None,
                )
                .await
                .expect("XGROUP CREATE");
            let (pool_arc, client_id, mut pooled) =
                borrowed_pooled_client(&test_basics.server, &config).await;
            let conn_id = connection_id_for_slot(&mut pooled, false, 0).await;

            glide_core::pool::get_blocking_flag(client_id)
                .expect("pooled client has a flag")
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            let read_stream = stream.clone();
            let read = tokio::spawn(async move {
                pooled
                    .send_command(
                        cmd("XREADGROUP")
                            .arg("GROUP")
                            .arg("g")
                            .arg("c")
                            .arg("BLOCK")
                            .arg(0)
                            .arg("STREAMS")
                            .arg(read_stream)
                            .arg(">"),
                        None,
                    )
                    .await
            });
            wait_until_running(&mut test_basics.client, false, 0, conn_id, "xreadgroup").await;

            glide_core::pool::release_client_async(pool_arc, client_id).await;
            for _ in 0..40 {
                if client_list_line(&mut test_basics.client, false, 0, conn_id)
                    .await
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            test_basics
                .client
                .send_command(cmd("XADD").arg(&stream).arg("*").arg("f").arg("v"), None)
                .await
                .expect("XADD");

            let pending = match test_basics
                .client
                .send_command(cmd("XPENDING").arg(&stream).arg("g"), None)
                .await
            {
                Ok(Value::Array(summary)) => summary.into_iter().next(),
                other => panic!("unexpected XPENDING reply: {other:?}"),
            };
            assert_eq!(
                pending,
                Some(Value::Int(0)),
                "the released consumer took an entry added after release"
            );
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), read)
                .await
                .expect("the blocked read returns once its socket closes")
                .expect("join");
            assert!(result.is_err(), "XREADGROUP on a killed socket: {result:?}");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_parent_close_closes_scoped_socket_under_blocking_command(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let config = TestConfiguration {
                shared_server: true,
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let slot = glide_core::pool::slot_for_key(key.as_bytes());
            let scope = ScopeHandle::setup(test_basics.client.clone(), bytes, slot).await;
            let (blpop, conn_id) =
                spawn_blocked_scoped_blpop(&mut test_basics, &scope, key, use_cluster, slot).await;

            glide_core::scope::unregister_client(scope.client_id);
            assert_eq!(
                blocked_blpop_clients_after_settle(
                    &mut test_basics.client,
                    use_cluster,
                    slot,
                    conn_id
                )
                .await,
                0,
                "the scope's socket outlived its parent's close"
            );
            assert!(blpop.await.expect("join").is_err());
        });
    }

    /// A blocking command whose connection the server kills poisons the scope, so
    /// release discards the connection instead of returning it to idle.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_server_killed_blocking_scope_is_discarded_on_release(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let config = TestConfiguration {
                shared_server: true,
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, config.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &config);
            let key = generate_random_string(10);
            let slot = glide_core::pool::slot_for_key(key.as_bytes());
            let scope = ScopeHandle::setup(test_basics.client.clone(), bytes, slot).await;
            let scope_conn_id = match scope.send("CLIENT", &mut [b"ID".to_vec()]).await {
                Ok(Value::Int(id)) => id,
                other => panic!("unexpected CLIENT ID reply: {other:?}"),
            };

            let (scope_id, client) = (scope.scope_id, test_basics.client.clone());
            let blpop = tokio::spawn(async move {
                let mut args = vec![key.into_bytes(), b"5".to_vec()];
                glide_core::scope::send_scope_command(scope_id, "BLPOP", &mut args, &client).await
            });
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let routing = use_cluster.then(|| {
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    slot,
                    SlotAddr::Master,
                )))
            });
            let mut kill = cmd("CLIENT");
            kill.arg("KILL").arg("ID").arg(scope_conn_id);
            test_basics
                .client
                .send_command(&mut kill, routing)
                .await
                .expect("CLIENT KILL");
            assert!(blpop.await.expect("join").is_err());

            let registry = glide_core::pool::get_scope_registry();
            let mut pool = scope.pool.lock();
            assert!(pool.release(scope.scope_id, registry));
            assert!(
                pool.idle.is_empty(),
                "a killed connection was returned to idle"
            );
            assert_eq!(
                pool.total_count.load(std::sync::atomic::Ordering::Acquire),
                0
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_request_transaction_timeout(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    request_timeout: Some(1),
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            // BLPOP doesn't block in transactions, so we'll pause the client instead.
            let mut cmd = redis::cmd("CLIENT");
            cmd.arg("PAUSE").arg(100);
            let _ = test_basics
                .client
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllNodes,
                        None,
                    ))),
                )
                .await;

            let mut pipeline = redis::pipe();
            pipeline.atomic();
            pipeline.cmd("GET").arg("foo");
            let result = test_basics
                .client
                .send_transaction(&pipeline, None, None, false)
                .await;
            assert!(result.is_err(), "Received {result:?}");
            let err = result.unwrap_err();
            assert!(err.is_timeout(), "{err}");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_client_name_after_reconnection(#[values(false, true)] use_cluster: bool) {
        const CLIENT_NAME: &str = "TEST_CLIENT_NAME";
        let mut client_info_cmd = redis::Cmd::new();
        client_info_cmd.arg("CLIENT").arg("INFO");
        block_on_all(async move {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_name: Some(CLIENT_NAME.to_string()),
                    ..Default::default()
                },
            )
            .await;

            for i in 0..2 {
                // ensure all connections have CLIENT_NAME set
                let mut client = test_basics.client.clone();
                let client_infos: HashMap<String, String> = {
                    let variant_res = client
                        .send_command(
                            &mut client_info_cmd,
                            Some(RoutingInfo::MultiNode((
                                MultipleNodeRoutingInfo::AllNodes,
                                None,
                            ))),
                        )
                        .await
                        .unwrap();

                    if use_cluster {
                        redis::from_owned_redis_value(variant_res).unwrap()
                    } else {
                        [(
                            "DONT_CARE".to_string(),
                            redis::from_owned_redis_value(variant_res).unwrap(),
                        )]
                        .into()
                    }
                };

                for client_info in client_infos.values() {
                    assert!(client_info.contains(&format!("name={CLIENT_NAME}")));
                }

                if i == 0 {
                    // first pass - kill the connections
                    kill_connection(&mut client).await;
                    // short sleep to allow the connection validation task to reconnect - 1s is enough since the detection should happen immediately
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_resp_support(
        #[values(false, true)] use_cluster: bool,
        #[values(2, 3)] protocol: i64,
    ) {
        let protocol_enum = match protocol {
            2 => redis::ProtocolVersion::RESP2,
            3 => redis::ProtocolVersion::RESP3,
            _ => panic!(),
        };
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    connection_info: Some(RedisConnectionInfo {
                        protocol: protocol_enum,
                        ..Default::default()
                    }),
                    protocol: match protocol {
                        2 => ProtocolVersion::RESP2,
                        3 => ProtocolVersion::RESP3,
                        _ => panic!(),
                    },
                    ..Default::default()
                },
            )
            .await;
            let hello: std::collections::HashMap<String, Value> = redis::from_owned_redis_value(
                test_basics
                    .client
                    .send_command(&mut redis::cmd("HELLO"), None)
                    .await
                    .expect("HELLO failed"),
            )
            .unwrap();
            assert_eq!(hello.get("proto").unwrap(), &Value::Int(protocol));

            let (key, field, value, field2, value2) = (
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
            );
            let mut pipeline = Pipeline::new();
            pipeline.hset(&key, &field, &value);
            pipeline.hset(&key, &field2, &value2);
            pipeline.hgetall(&key);

            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await
                .expect("Pipeline failed");
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::Int(1),
                    Value::Int(1),
                    Value::Map(vec![
                        (
                            Value::BulkString(field.as_bytes().to_vec().into()),
                            Value::BulkString(value.as_bytes().to_vec().into())
                        ),
                        (
                            Value::BulkString(field2.as_bytes().to_vec().into()),
                            Value::BulkString(value2.as_bytes().to_vec().into())
                        )
                    ])
                ]),
                "Pipeline result: {result:?}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_return_error(
        #[values(false, true)] use_cluster: bool,
        #[values(false, true)] raise_error: bool,
    ) {
        use redis::ErrorKind;

        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            // Generate random keys.
            let (key, value, key2) = (
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
            );

            let mut pipeline = Pipeline::new();
            pipeline.set(&key, &value).get(&key).llen(&key).get(&key2);

            let res = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    raise_error,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await;

            match raise_error {
                false => {
                    let res = match res {
                        Ok(Value::Array(arr)) => arr,
                        _ => panic!("Expected an array response, got: {res:?}"),
                    };
                    assert_eq!(
                        &res[..2],
                        &[
                            Value::Okay,
                            Value::BulkString(value.as_bytes().to_vec().into()),
                        ],
                        "Pipeline result: {res:?}"
                    );

                    assert!(
                        matches!(res[2], Value::ServerError(ref err) if err.err_code().contains("WRONGTYPE"))
                    );
                }
                true => {
                    assert!(res.is_err(), "Pipeline should fail with wrong type error");
                    let err = res.unwrap_err();
                    assert_eq!(
                        err.kind(),
                        ErrorKind::ExtensionError,
                        "Pipeline should fail with response error"
                    );
                    assert!(err.to_string().contains("WRONGTYPE"), "{err:?}");
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_with_blocking_command_returns_null(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    request_timeout: Some(3000), // allow enough time for the BLPOP to timeout
                    ..Default::default()
                },
            )
            .await;

            // Generate two random keys.
            let key = generate_random_string(10);
            let key2 = generate_random_string(10);

            // Build a pipeline:
            // 1. SET key to "value1"
            // 2. GET key (should return "value1")
            // 3. BLPOP key2 with a 2-second timeout (should return null since key2 is empty)
            // 4. GET key2 (should return null)
            let mut pipeline = Pipeline::new();
            pipeline.set(&key, "value1");
            pipeline.get(&key);
            pipeline.blpop(&key2, 1.0);
            pipeline.get(&key2);

            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await
                .expect("Pipeline failed");

            // Expected results:
            // - SET returns OK
            // - GET returns "value1"
            // - BLPOP returns null (because of timeout)
            // - GET returns null (key2 was never set)
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::Okay,
                    Value::BulkString(b"value1".to_vec().into()),
                    Value::Nil,
                    Value::Nil,
                ]),
                "Pipeline with blocking command should return null for BLPOP and GET on a non-existent key {result:?}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_blocking_command_inside_pipeline_raises_timeout_error(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    request_timeout: Some(1000),
                    ..Default::default()
                },
            )
            .await;

            // Generate random keys.
            let (key, key2) = (generate_random_string(10), generate_random_string(10));

            let mut pipeline = Pipeline::new();
            pipeline
                .set(&key, "value1")
                .get(&key)
                .blpop(&key2, 2.0)
                .get(&key2);

            // Pipeline containing BLPOP with 2s block exceeds the 1s request_timeout,
            // so it should time out.
            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    None,
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await;

            assert!(
                result.is_err(),
                "Pipeline with blocking command exceeding timeout should fail"
            );
            let err = result.unwrap_err();
            assert!(err.is_timeout(), "Expected timeout error, got: {err:?}");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_timeout(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    request_timeout: Some(1000),
                    ..Default::default()
                },
            )
            .await;

            // Generate random keys.
            let (key, key2) = (generate_random_string(10), generate_random_string(10));

            let mut pipeline = Pipeline::new();
            pipeline
                .set(&key, "value1")
                .get(&key)
                .blpop(&key2, 2.0)
                .get(&key2);

            let res = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    Some(3000),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await
                .expect("Pipeline failed");

            assert_eq!(
                res,
                Value::Array(vec![
                    Value::Okay,
                    Value::BulkString(b"value1".to_vec().into()),
                    Value::Nil,
                    Value::Nil,
                ]),
                "Pipeline result: {res:?}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_transaction_timeout(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    request_timeout: Some(1000),
                    ..Default::default()
                },
            )
            .await;

            // Generate random keys.
            let key = generate_random_string(10);

            let mut transaction = redis::pipe();
            transaction.atomic();
            transaction.blpop(&key, 2.0).get(&key);

            let res = test_basics
                .client
                .send_transaction(&transaction, None, Some(3000), true)
                .await
                .expect("Transaction failed");

            assert_eq!(
                res,
                Value::Array(vec![Value::Nil, Value::Nil,]),
                "Transaction result: {res:?}"
            );
        });
    }

    /// A cluster pipeline sent on a connection that is still reconnecting returns `Ok` with
    /// the connection errors inside the array, so a retry has to look at each entry. The
    /// rejected reply is printed, so a retry that times out still shows what came back.
    fn has_server_error(value: &Value) -> bool {
        let Value::Array(values) = value else {
            return false;
        };
        let rejected = values.iter().any(|v| matches!(v, Value::ServerError(_)));
        if rejected {
            println!("Retrying the pipeline after: {value:?}");
        }
        rejected
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_can_reconnect(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let (key, value) = (generate_random_string(10), generate_random_string(10));
            let (key2, value2) = (generate_random_string(10), generate_random_string(10));

            let mut pipeline = Pipeline::new();
            pipeline
                .set(&key, &value)
                .get(&key)
                .set(&key2, &value2)
                .get(&key2);

            // kill the connection for `key2`
            kill_connection_for_route(
                &mut test_basics.client,
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    get_slot(key2.as_bytes()),
                    SlotAddr::Master,
                ))),
            )
            .await;

            let res = retry_until_timeout(
                || async {
                    let mut client = test_basics.client.clone();
                    client
                        .send_pipeline(
                            &pipeline,
                            None,
                            false,
                            None,
                            PipelineRetryStrategy {
                                retry_server_error: true,
                                retry_connection_error: false,
                            },
                        )
                        .await
                        .ok()
                        .filter(|value| !has_server_error(value))
                },
                std::time::Duration::from_millis(10_000),
            )
            .await;

            let expected = Value::Array(vec![
                Value::Okay,
                Value::BulkString(value.as_bytes().to_vec().into()),
                Value::Okay,
                Value::BulkString(value2.as_bytes().to_vec().into()),
            ]);

            assert_eq!(res, expected, "Pipeline result: {res:?}");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_parallel_pipeline_and_kill_connection(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let key = generate_random_string(10);
            let configuration = TestConfiguration {
                shared_server: true,
                request_timeout: Some(3000),
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, configuration.clone()).await;

            let mut client_for_kill = match test_basics.server {
                BackingServer::Cluster(cluster) => {
                    create_cluster_client(cluster.as_ref(), configuration).await
                }
                BackingServer::Standalone(standalone) => {
                    create_client(&BackingServer::Standalone(standalone), configuration).await
                }
            };

            let pipeline_future = async {
                let mut pipeline = Pipeline::new();
                pipeline.blpop(&key, 2.0);
                pipeline.lpush(&key, "value");
                pipeline.lpush(&key, "value");
                pipeline.lpush(&key, "value");
                pipeline.lpush(&key, "value");
                pipeline.lpush(&key, "value");
                pipeline.lpush(&key, "value");
                pipeline.lpush(&key, "value");
                test_basics
                    .client
                    .send_pipeline(
                        &pipeline,
                        None,
                        false,
                        None,
                        PipelineRetryStrategy {
                            retry_server_error: true,
                            retry_connection_error: false,
                        },
                    )
                    .await
            };

            let kill_future = async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;

                kill_connection_for_route(
                    &mut client_for_kill,
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                        get_slot(key.as_bytes()),
                        SlotAddr::Master,
                    ))),
                )
                .await;
            };

            // Run both tasks concurrently.
            let (pipeline_result, _) = tokio::join!(pipeline_future, kill_future);

            match use_cluster {
                true => {
                    assert!(
                        pipeline_result.is_ok(),
                        "Pipeline failed: {pipeline_result:?}"
                    );
                    let result = match pipeline_result.unwrap() {
                        Value::Array(res) => res,
                        _ => panic!("Expected an array of values"),
                    };

                    assert!(
                        result.iter().all(|r| matches!(r, Value::ServerError(e) if e.err_code() == "FatalReceiveError")
                            ),
                        "Not all responses are ServerError: {result:?}"
                    );
                }
                false => {
                    assert!(
                        pipeline_result.is_err(),
                        "Pipeline should have failed: {pipeline_result:?}"
                    );
                    assert!(
                        pipeline_result
                            .unwrap_err()
                            .to_string()
                            .contains("FatalReceiveError"),
                    );
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_reconnect_after_kill_all_connections(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            // Generate random keys.
            let (key, key2) = (generate_random_string(10), generate_random_string(10));

            let mut pipeline = Pipeline::new();
            pipeline
                .set(&key, "value1")
                .get(&key)
                .set(&key2, "value2")
                .get(&key2);

            // Kill all connections.
            kill_connection(&mut test_basics.client).await;

            let res = retry_until_timeout(
                || async {
                    let mut client = test_basics.client.clone();
                    client
                        .send_pipeline(
                            &pipeline,
                            None,
                            false,
                            None,
                            PipelineRetryStrategy {
                                retry_server_error: true,
                                retry_connection_error: false,
                            },
                        )
                        .await
                        .ok()
                        .filter(|value| !has_server_error(value))
                },
                std::time::Duration::from_millis(10_000),
            )
            .await;

            let expected = Value::Array(vec![
                Value::Okay,
                Value::BulkString("value1".as_bytes().to_vec().into()),
                Value::Okay,
                Value::BulkString("value2".as_bytes().to_vec().into()),
            ]);

            assert_eq!(res, expected, "Pipeline result: {res:?}");
        });
    }
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_empty_pipeline(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let pipeline = Pipeline::new();
            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    None,
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await;

            assert!(result.is_err(), "Pipeline should fail with empty pipeline");
        });
    }
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_multi_slot_routing(#[values(true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let keys = vec![
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
                generate_random_string(10),
            ];

            let items = keys.iter().map(|key| (key, key)).collect::<Vec<_>>();
            let expected = keys
                .iter()
                .map(|key| Value::BulkString(key.as_bytes().to_vec().into()))
                .collect::<Vec<_>>();
            let mut pipeline = Pipeline::new();
            pipeline.mset(&items);
            pipeline.mget(&keys);

            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await
                .expect("Pipeline failed");
            assert_eq!(
                result,
                Value::Array(vec![Value::Okay, Value::Array(expected)]),
                "Pipeline result: {result:?}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_all_nodes_routing(#[values(true, false)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let mut config_set_cmd = cmd("CONFIG");
            config_set_cmd.arg("SET").arg("appendonly").arg("no");
            let mut config_get_cmd = cmd("CONFIG");
            config_get_cmd.arg("GET").arg("appendonly");
            let mut pipeline = Pipeline::new();
            pipeline.add_command(config_set_cmd); // AllNodes cmd
            pipeline.add_command(config_get_cmd); // RandomNode cmd

            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await
                .expect("Pipeline failed");

            assert_eq!(
                result,
                Value::Array(vec![
                    Value::Okay,
                    Value::Map(vec![(
                        Value::BulkString(b"appendonly".to_vec().into()),
                        Value::BulkString(b"no".to_vec().into()),
                    )])
                ]),
                "Pipeline result: {result:?}"
            );
        });
    }

    fn route_to_key(key: &[u8]) -> SingleNodeRoutingInfo {
        SingleNodeRoutingInfo::SpecificNode(Route::new(get_slot(key), SlotAddr::Master))
    }

    fn per_command_route_retry_strategy() -> PipelineRetryStrategy {
        PipelineRetryStrategy {
            retry_server_error: false,
            retry_connection_error: false,
        }
    }

    /// A non-atomic cluster batch sends a command added with its own route to that route's
    /// node, and every other command where its keys send it, replying in order (#7697).
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_per_command_routes(#[values(true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;

            // "a" (slot 15495) and "b" (slot 3300) are on different primaries in the
            // three-shard test cluster
            let route_a = route_to_key(b"a");
            let route_b = route_to_key(b"b");
            let mut myid = cmd("CLUSTER");
            myid.arg("MYID");
            let id_a = client
                .send_command(
                    &mut myid.clone(),
                    Some(RoutingInfo::SingleNode(route_a.clone())),
                )
                .await
                .expect("CLUSTER MYID to a's node");
            let id_b = client
                .send_command(
                    &mut myid.clone(),
                    Some(RoutingInfo::SingleNode(route_b.clone())),
                )
                .await
                .expect("CLUSTER MYID to b's node");
            assert_ne!(id_a, id_b, "a and b should be on different primaries");

            // The address of a's node, for a ByAddress route
            let mut nodes = cmd("CLUSTER");
            nodes.arg("NODES");
            let nodes = client
                .send_command(&mut nodes, Some(RoutingInfo::SingleNode(route_a.clone())))
                .await
                .expect("CLUSTER NODES");
            let nodes = String::from_redis_value(&nodes).expect("CLUSTER NODES text");
            let address = nodes
                .lines()
                .find(|line| line.contains("myself"))
                .and_then(|line| line.split(' ').nth(1))
                .and_then(|address| address.split('@').next())
                .expect("address of a's node");
            let (host, port) = address.rsplit_once(':').expect("host:port");
            let by_address = SingleNodeRoutingInfo::ByAddress {
                host: host.to_string(),
                port: port.parse().expect("port"),
            };

            let key = generate_random_string(10);
            let mut pipeline = Pipeline::new();
            pipeline.add_command_with_route(myid.clone(), route_b);
            pipeline.add_command(cmd("SET").arg(&key).arg("value").clone());
            pipeline.add_command_with_route(myid.clone(), route_a);
            pipeline.add_command(cmd("GET").arg(&key).clone());
            pipeline.add_command_with_route(myid.clone(), by_address);
            // A fan-out command and a randomly routed one next to the routed commands
            pipeline.add_command(cmd("DBSIZE"));
            pipeline.add_command_with_route(myid.clone(), SingleNodeRoutingInfo::Random);

            let result = client
                .send_pipeline(
                    &pipeline,
                    None,
                    true,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    per_command_route_retry_strategy(),
                )
                .await
                .expect("pipeline with per-command routes");

            let Value::Array(values) = result else {
                panic!("Pipeline result: {result:?}");
            };
            assert_eq!(
                values[..5],
                [
                    id_b,
                    Value::Okay,
                    id_a.clone(),
                    Value::BulkString(b"value".to_vec().into()),
                    id_a,
                ],
                "Pipeline result: {values:?}"
            );
            assert!(
                matches!(values[5], Value::Int(n) if n >= 1),
                "DBSIZE: {:?}",
                values[5]
            );
            assert!(
                matches!(values[6], Value::BulkString(_)),
                "Random-routed CLUSTER MYID: {:?}",
                values[6]
            );
            assert_eq!(values.len(), 7);
        });
    }

    /// A standalone client ignores per-command routes in a non-atomic batch, as it ignores a
    /// batch-level route, and rejects them in an atomic batch (#7697).
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_per_command_routes_standalone(#[values(false)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;

            let mut pipeline = Pipeline::new();
            pipeline.add_command_with_route(cmd("PING"), route_to_key(b"a"));
            pipeline.add_command(cmd("PING"));

            let result = client
                .send_pipeline(
                    &pipeline,
                    None,
                    true,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    per_command_route_retry_strategy(),
                )
                .await
                .expect("standalone pipeline with a per-command route");
            assert_eq!(
                result,
                Value::Array(vec![
                    Value::SimpleString("PONG".to_string()),
                    Value::SimpleString("PONG".to_string()),
                ]),
                "Pipeline result: {result:?}"
            );

            let mut atomic = pipeline.clone();
            atomic.atomic();
            let err = client
                .send_transaction(&atomic, None, Some(PIPELINE_TEST_TIMEOUT_MS), true)
                .await
                .expect_err("atomic standalone batch with a per-command route");
            assert_eq!(err.kind(), redis::ErrorKind::ClientError);
        });
    }

    /// Per-command routes are rejected in an atomic batch and next to a batch-level route
    /// (#7697).
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_per_command_route_errors(#[values(true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let client = &mut test_basics.client;

            let mut myid = cmd("CLUSTER");
            myid.arg("MYID");
            let mut pipeline = Pipeline::new();
            pipeline.add_command_with_route(myid, route_to_key(b"a"));

            let mut atomic = pipeline.clone();
            atomic.atomic();
            let err = client
                .send_transaction(&atomic, None, Some(PIPELINE_TEST_TIMEOUT_MS), true)
                .await
                .expect_err("atomic batch with a per-command route");
            assert_eq!(err.kind(), redis::ErrorKind::ClientError);
            assert!(
                err.to_string()
                    .contains("per-command routes are not supported in atomic batches"),
                "{err}"
            );

            let err = client
                .send_pipeline(
                    &pipeline,
                    Some(RoutingInfo::SingleNode(route_to_key(b"b"))),
                    true,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    per_command_route_retry_strategy(),
                )
                .await
                .expect_err("batch-level route with a per-command route");
            assert_eq!(err.kind(), redis::ErrorKind::ClientError);
            assert!(
                err.to_string()
                    .contains("a batch can't have both a batch-level route and per-command routes"),
                "{err}"
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_all_primary_routing(#[values(true, false)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let mut pipeline = Pipeline::new();
            pipeline.add_command(cmd("PING"));
            pipeline.set(generate_random_string(10), "value");
            pipeline.add_command(cmd("FLUSHALL"));
            pipeline.add_command(cmd("DBSIZE")); // AllPrimary cmd + SUM aggregation

            // Execute the pipeline.
            let result = test_basics
                .client
                .send_pipeline(
                    &pipeline,
                    None,
                    false,
                    Some(PIPELINE_TEST_TIMEOUT_MS),
                    PipelineRetryStrategy {
                        retry_server_error: true,
                        retry_connection_error: false,
                    },
                )
                .await
                .expect("Pipeline execution failed");

            let expected = Value::Array(vec![
                Value::SimpleString("PONG".to_string()),
                Value::Okay,
                Value::Okay,
                Value::Int(0),
            ]);

            assert_eq!(result, expected, "Pipeline result: {result:?}");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_pipeline_failed_commands_skip_conversion(
        #[values(false, true)] use_cluster: bool,
        #[values(false, true)] atomic: bool,
    ) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let mut pipeline = Pipeline::new();
            if atomic {
                pipeline.atomic();
            }
            pipeline.set("key", "value");
            pipeline.hgetall("key");

            let result = if atomic {
                test_basics
                    .client
                    .send_transaction(&pipeline, None, None, false)
                    .await
                    .expect("Transaction failed")
            } else {
                test_basics
                    .client
                    .send_pipeline(
                        &pipeline,
                        None,
                        false,
                        Some(PIPELINE_TEST_TIMEOUT_MS),
                        PipelineRetryStrategy {
                            retry_server_error: false,
                            retry_connection_error: false,
                        },
                    )
                    .await
                    .expect("Pipeline failed")
            };

            let arr = match result {
                Value::Array(ref arr) => arr,
                _ => panic!("Expected array result, got: {result:?}"),
            };

            assert_eq!(arr[0], Value::Okay, "Pipeline result: {arr:?}");
            assert!(
                matches!(&arr[1], Value::ServerError(err) if err.err_code().contains("WRONGTYPE")),
                "Pipeline result: {arr:?}"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_client_telemetry_standalone() {
        Telemetry::reset();
        block_on_all(async move {
            // create a server with 2 clients
            let server_config = TestConfiguration {
                use_tls: false,
                ..Default::default()
            };

            let test_basics = utilities::setup_test_basics_internal(&server_config).await;
            let server = BackingServer::Standalone(test_basics.server);

            // setup_test_basics_internal internally, starts a single client connection
            assert_eq!(Telemetry::total_connections(), 1);
            assert_eq!(Telemetry::total_clients(), 1);

            {
                // Create 2 more clients, confirm that they are tracked
                let _client1 = create_client(&server, server_config.clone()).await;
                let _client2 = create_client(&server, server_config).await;

                // Each client maintains a single connection
                assert_eq!(Telemetry::total_connections(), 3);
                assert_eq!(Telemetry::total_clients(), 3);

                // Connections are dropped here
            }

            // Confirm 1 connection & client remain
            assert_eq!(Telemetry::total_connections(), 1);
            assert_eq!(Telemetry::total_clients(), 1);
        });
    }

    /// The standalone client is cloned out of the client wrapper on every command.
    /// The "client dropped" telemetry decrement must fire once per client, not once
    /// per per-command clone (it used to drive `total_clients` to 0 after the first
    /// command).
    #[test]
    #[serial_test::serial]
    fn test_client_telemetry_standalone_survives_commands() {
        Telemetry::reset();
        block_on_all(async move {
            let server_config = TestConfiguration {
                use_tls: false,
                ..Default::default()
            };
            let test_basics = utilities::setup_test_basics_internal(&server_config).await;
            let server = BackingServer::Standalone(test_basics.server);
            // The `Client` wrapper is what clones the standalone client per command.
            let mut client = create_client(&server, server_config).await;
            assert_eq!(Telemetry::total_clients(), 2);
            for i in 0..50 {
                client
                    .send_command(redis::cmd("SET").arg(format!("k{i}")).arg("v"), None)
                    .await
                    .expect("SET");
                client
                    .send_command(redis::cmd("GET").arg(format!("k{i}")), None)
                    .await
                    .expect("GET");
            }
            assert_eq!(
                Telemetry::total_clients(),
                2,
                "per-command clones must not decrement total_clients"
            );
            assert_eq!(Telemetry::total_connections(), 2);
            drop(client);
            assert_eq!(Telemetry::total_clients(), 1);
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_client_telemetry_cluster() {
        Telemetry::reset();
        block_on_all(async {
            let local_set = tokio::task::LocalSet::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            // We use 2 tasks to let "dispose" be called. In addition, the task that checks for the cleanup
            // does not start until the cluster is up and running. We use a channel to communicate this between
            // the tasks
            local_set.spawn_local(async move {
                let cluster = cluster::setup_default_cluster().await;
                async_assert_eq!(Telemetry::total_connections(), 0);
                async_assert_eq!(Telemetry::total_clients(), 0);

                // Each client opens 12 connections
                println!("Creating 1st cluster client...");
                let _c1 = cluster::setup_default_client(&cluster).await;
                async_assert_eq!(Telemetry::total_connections(), 12);
                async_assert_eq!(Telemetry::total_clients(), 1);

                println!("Creating 2nd cluster client...");
                let _c2 = cluster::setup_default_client(&cluster).await;
                async_assert_eq!(Telemetry::total_connections(), 24);
                async_assert_eq!(Telemetry::total_clients(), 2);

                let _ = tx.send(1).await;
                // client is dropped and eventually disposed here
            });

            local_set.spawn_local(async move {
                let _ = rx.recv().await;
                println!("Cluster terminated. Wait for the telemetry to clear");
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                assert_eq!(Telemetry::total_connections(), 0);
                assert_eq!(Telemetry::total_clients(), 0);
            });
            local_set.await;
        });
    }

    /// Closing one of two cluster clients counts only its own connections out of
    /// `total_connections`. The other client stays connected, so a double count-out
    /// can't hide behind the counter saturating at 0.
    #[test]
    #[serial_test::serial]
    fn test_client_telemetry_cluster_close_one_of_two_clients() {
        Telemetry::reset();
        block_on_all(async {
            let cluster = cluster::setup_default_cluster().await;
            let _c1 = cluster::setup_default_client(&cluster).await;
            // Each client opens 12 connections: a user and a management connection per node.
            assert_eq!(Telemetry::total_connections(), 12);
            let c2 = cluster::setup_default_client(&cluster).await;
            assert_eq!(Telemetry::total_connections(), 24);
            assert_eq!(Telemetry::total_clients(), 2);

            drop(c2);
            // The client is disposed and its connections dropped in the background.
            retry(|| async {
                (Telemetry::total_clients() == 1 && Telemetry::total_connections() != 24)
                    .then_some(())
            })
            .await;
            assert_eq!(Telemetry::total_connections(), 12);
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_multi_key_no_args_in_cluster() {
        block_on_all(async {
            let cluster = cluster::setup_default_cluster().await;
            println!("Creating 1st cluster client...");
            let mut c1 = cluster::setup_default_client(&cluster).await;
            let result = c1.send_command(&mut redis::cmd("MSET"), None).await;
            assert!(result.is_err());
            let e = result.unwrap_err();
            assert!(e.kind().clone().eq(&redis::ErrorKind::ResponseError));
            assert!(e.to_string().contains("wrong number of arguments"));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_request_transaction_and_convert_all_values(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    protocol: glide_core::connection_request::ProtocolVersion::RESP2,
                    ..Default::default()
                },
            )
            .await;

            let key = generate_random_string(10);
            let mut pipeline = redis::pipe();
            pipeline.atomic();
            pipeline.hset(&key, "bar", "vaz");
            pipeline.hgetall(&key);
            pipeline.hexists(&key, "bar");
            pipeline.del(&key);
            pipeline.set(&key, "0");
            pipeline.cmd("INCRBYFLOAT").arg(&key).arg("0.5");
            pipeline.del(&key);

            let result = test_basics
                .client
                .send_transaction(&pipeline, None, None, false)
                .await;
            assert_eq!(
                result,
                Ok(Value::Array(vec![
                    Value::Int(1),
                    Value::Map(vec![(
                        Value::BulkString(b"bar".to_vec().into()),
                        Value::BulkString(b"vaz".to_vec().into()),
                    )]),
                    Value::Boolean(true),
                    Value::Int(1),
                    Value::Okay,
                    Value::Double(0.5),
                    Value::Int(1),
                ]),)
            );
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    /// Test that verifies the client maintains the correct database ID after an automatic reconnection
    /// when the database was changed using the SELECT command.
    /// This test:
    /// 1. Creates a client connected to database 0 (default)
    /// 2. Uses SELECT command to change to database 5
    /// 3. Verifies the connection is now on database 5
    /// 4. Simulates a connection drop by killing the connection
    /// 5. Sends another command which either:
    ///    - Fails due to the dropped connection, then retries and verifies reconnection to db=5
    ///    - Succeeds with a new client ID (indicating reconnection) and verifies still on db=5
    /// This ensures that database selection via SELECT command persists across reconnections.
    fn test_select_command_database_persistence_after_reconnection(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    database_id: 0, // Start with default database
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            if use_cluster {
                // Skip test if server version is less than 9.0 (database isolation not supported in cluster)
                if !utilities::version_greater_or_equal(&mut test_basics.client, "9.0.0").await {
                    return;
                }
            }

            let mut client_info_cmd = redis::Cmd::new();
            client_info_cmd.arg("CLIENT").arg("INFO");

            let mut select_cmd = redis::Cmd::new();
            select_cmd.arg("SELECT").arg("5");

            // Client IDs are per node, so in cluster mode pin CLIENT INFO to a single node.
            // With random routing, IDs from different nodes can coincide or differ spuriously.
            let client_info_route = use_cluster.then(|| {
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    0,
                    SlotAddr::Master,
                )))
            });

            // Verify initial connection is to database 0
            let initial_client_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, client_info_route.clone())
                .await
                .unwrap();

            let initial_client_info = match initial_client_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response type: {:?}",
                    initial_client_info_response
                ),
            };
            assert!(initial_client_info.contains("db=0"));

            // Extract initial client ID
            let initial_client_id = utilities::extract_client_id(&initial_client_info)
                .expect("Failed to extract initial client ID");

            // Execute SELECT command to change to database 5
            let select_result = test_basics
                .client
                .send_command(&mut select_cmd, None)
                .await
                .unwrap();
            assert_eq!(select_result, Value::Okay);

            // Verify we're now on database 5
            let post_select_client_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, client_info_route.clone())
                .await
                .unwrap();

            let post_select_client_info = match post_select_client_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response type: {:?}",
                    post_select_client_info_response
                ),
            };
            assert!(post_select_client_info.contains("db=5"));

            // Kill the connection to simulate a network drop
            kill_connection(&mut test_basics.client).await;
            // Allow TCP close to propagate before sending the next command
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            // Try to send another command - this should trigger reconnection
            let res = test_basics
                .client
                .send_command(&mut client_info_cmd, client_info_route.clone())
                .await;
            match res {
                Err(err) => {
                    // Connection was dropped as expected
                    assert!(
                        err.is_connection_dropped()
                            || err.is_timeout()
                            || err.kind() == redis::ErrorKind::AllConnectionsUnavailable,
                        "Expected connection dropped, timeout, or unavailable error, got: {err:?}",
                    );
                    // Retry and verify we're still on database 5 after reconnection
                    let client_info = retry(|| async {
                        let mut client = test_basics.client.clone();
                        let mut cmd = client_info_cmd.clone();
                        let response = client.send_command(&mut cmd, None).await.ok()?;
                        match response {
                            Value::BulkString(bytes) => {
                                Some(String::from_utf8_lossy(&bytes).to_string())
                            }
                            Value::VerbatimString { text, .. } => Some(text),
                            _ => None,
                        }
                    })
                    .await;
                    assert!(client_info.contains("db=5"));
                }
                Ok(response) => {
                    // Command succeeded, so it ran on a new connection: the server stops serving
                    // a killed connection once CLIENT KILL replies. Verify the client ID changed.
                    let new_client_info = match response {
                        Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                        Value::VerbatimString { text, .. } => text,
                        _ => panic!("Unexpected CLIENT INFO response type: {:?}", response),
                    };
                    let new_client_id = utilities::extract_client_id(&new_client_info)
                        .expect("Failed to extract new client ID");
                    assert_ne!(
                        initial_client_id, new_client_id,
                        "Client ID should change after reconnection if command succeeds"
                    );
                    // Check that the database ID is still 5 (from SELECT command)
                    assert!(new_client_info.contains("db=5"));
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    /// Test that verifies the client maintains the correct client name after an automatic reconnection
    /// when the client name was changed using the CLIENT SETNAME command.
    /// This test:
    /// 1. Creates a client with a name "1stName"
    /// 2. Uses CLIENT SETNAME command to change to "2ndName"
    /// 3. Verifies the connection is now with the "2ndName"
    /// 4. Simulates a connection drop by killing the connection
    /// 5. Sends another command which either:
    ///    - Fails due to the dropped connection, then retries and verifies reconnection has the name "2ndName" set
    ///    - Succeeds with a new client ID (indicating reconnection) and verifies still has the name "2ndName" set
    /// This ensures that client name via CLIENT SETNAME command persists across reconnections.
    fn test_client_set_name_command_persistence_after_reconnection(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    client_name: Some("1stName".to_string()),
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            let mut client_info_cmd = redis::Cmd::new();
            client_info_cmd.arg("CLIENT").arg("INFO");

            let mut client_setname_cmd = redis::Cmd::new();
            client_setname_cmd
                .arg("Client")
                .arg("SETNAME")
                .arg("2ndName");

            // Verify initial connection client name
            let initial_client_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, None)
                .await
                .unwrap();

            let initial_client_info = match initial_client_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response type: {:?}",
                    initial_client_info_response
                ),
            };
            assert!(initial_client_info.contains("name=1stName"));

            // Execute CLIENT SETNAME command to change to 2ndName
            let client_setname_result = test_basics
                .client
                .send_command(&mut client_setname_cmd, None)
                .await
                .unwrap();
            assert_eq!(client_setname_result, Value::Okay);

            // Verify we're now on 2ndName
            let post_client_setname_client_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, None)
                .await
                .unwrap();

            let post_client_setname_client_info = match post_client_setname_client_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response type: {:?}",
                    post_client_setname_client_info_response
                ),
            };
            assert!(post_client_setname_client_info.contains("name=2ndName"));

            // Kill the connection to simulate a network drop
            kill_connection(&mut test_basics.client).await;

            // Retry until reconnection completes, then verify name=2ndName persisted
            let client_info = retry_until_timeout(
                || async {
                    let mut client = test_basics.client.clone();
                    let mut cmd = client_info_cmd.clone();
                    let response = client.send_command(&mut cmd, None).await.ok()?;
                    match response {
                        Value::BulkString(bytes) => {
                            Some(String::from_utf8_lossy(&bytes).to_string())
                        }
                        Value::VerbatimString { text, .. } => Some(text),
                        _ => None,
                    }
                },
                std::time::Duration::from_secs(3),
            )
            .await;
            assert!(client_info.contains("name=2ndName"));
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    /// Test that verifies the client maintains the correct username after an automatic reconnection
    /// when authentication is changed using the AUTH command.
    /// This test:
    /// 1. Creates a client with default authentication
    /// 2. Uses ACL SETUSER to create a new user "testuser"
    /// 3. Uses AUTH command to authenticate as "testuser"
    /// 4. Verifies the connection is authenticated with the correct username
    /// 5. Simulates a connection drop by killing the connection
    /// 6. Sends another command which either:
    ///    - Fails due to the dropped connection, then retries and verifies reconnection with same username
    ///    - Succeeds with a new client ID (indicating reconnection) and verifies still authenticated with same username
    /// This ensures that username authentication via AUTH command persists across reconnections.
    fn test_username_persistence_after_reconnection(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    shared_server: false,
                    connection_info: Some(redis::RedisConnectionInfo {
                        password: Some("ReallySecurePassword".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;

            let mut client_info_cmd = redis::Cmd::new();
            client_info_cmd.arg("CLIENT").arg("INFO");

            // Verify initial connection (should be default user)
            let initial_client_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, None)
                .await
                .unwrap();

            let initial_client_info = match initial_client_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response type: {:?}",
                    initial_client_info_response
                ),
            };
            assert!(initial_client_info.contains("user=default"));

            // Extract initial client ID
            let initial_client_id = utilities::extract_client_id(&initial_client_info)
                .expect("Failed to extract initial client ID");

            // Create a new user using ACL SETUSER (automatically routes to all nodes)
            let mut acl_setuser_cmd = redis::Cmd::new();
            acl_setuser_cmd
                .arg("ACL")
                .arg("SETUSER")
                .arg("testuser")
                .arg("on")
                .arg(">testpassword")
                .arg("~*")
                .arg("+@all");

            let acl_result = test_basics
                .client
                .send_command(&mut acl_setuser_cmd, None)
                .await
                .unwrap();

            // ACL SETUSER routes to all nodes with AllSucceeded policy, which returns a single OK
            assert_eq!(acl_result, Value::Okay);

            // Execute AUTH command to authenticate as testuser (automatically routes to all nodes)
            let mut auth_cmd = redis::Cmd::new();
            auth_cmd.arg("AUTH").arg("testuser").arg("testpassword");

            let auth_result = test_basics
                .client
                .send_command(&mut auth_cmd, None)
                .await
                .unwrap();

            // AUTH routes to all nodes with AllSucceeded policy, which returns a single OK
            assert_eq!(auth_result, Value::Okay);

            // Verify we're now authenticated as testuser
            let post_auth_client_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, None)
                .await
                .unwrap();

            let post_auth_client_info = match post_auth_client_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response type: {:?}",
                    post_auth_client_info_response
                ),
            };
            assert!(post_auth_client_info.contains("user=testuser"));

            // Kill the connection to simulate a network drop
            kill_connection(&mut test_basics.client).await;

            // Wait a moment for the connection to be fully dropped
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            // Try to send another command - this should trigger reconnection
            let res = test_basics
                .client
                .send_command(&mut client_info_cmd, None)
                .await;
            match res {
                Err(err) => {
                    // Connection was dropped as expected
                    assert!(
                        err.is_connection_dropped()
                            || err.is_timeout()
                            || err.kind() == redis::ErrorKind::AllConnectionsUnavailable,
                        "Expected connection dropped, timeout, or unavailable error, got: {err:?}",
                    );
                    // Retry and verify we're still authenticated with same username after reconnection
                    let client_info = retry(|| async {
                        let mut client = test_basics.client.clone();
                        let mut cmd = client_info_cmd.clone();
                        let response = client.send_command(&mut cmd, None).await.ok()?;
                        match response {
                            Value::BulkString(bytes) => {
                                Some(String::from_utf8_lossy(&bytes).to_string())
                            }
                            Value::VerbatimString { text, .. } => Some(text),
                            _ => None,
                        }
                    })
                    .await;
                    assert!(client_info.contains("user=testuser"));
                }
                Ok(response) => {
                    // Command succeeded after reconnection, verify username persists
                    let new_client_info = match response {
                        Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                        Value::VerbatimString { text, .. } => text,
                        _ => panic!("Unexpected CLIENT INFO response type: {:?}", response),
                    };
                    let new_client_id = utilities::extract_client_id(&new_client_info)
                        .expect("Failed to extract new client ID");

                    // Client ID may or may not change depending on timing
                    // The important thing is that the username persists
                    if new_client_id != initial_client_id {
                        // Reconnection happened and we got a new client ID
                        println!(
                            "Reconnection detected: client ID changed from {} to {}",
                            initial_client_id, new_client_id
                        );
                    }

                    // Check that the username is still testuser after reconnection
                    assert!(new_client_info.contains("user=testuser"));
                }
            }

            // Cleanup: delete the test user (automatically routes to all nodes)
            let mut acl_deluser_cmd = redis::Cmd::new();
            acl_deluser_cmd.arg("ACL").arg("DELUSER").arg("testuser");
            let _ = test_basics
                .client
                .send_command(&mut acl_deluser_cmd, None)
                .await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    /// Test that verifies the client maintains the correct protocol version after an automatic reconnection
    /// when the protocol is changed using the HELLO command.
    /// This test:
    /// 1. Creates a client with RESP2 protocol
    /// 2. Uses HELLO command to change to RESP3
    /// 3. Verifies the connection is using RESP3 (proto=3)
    /// 4. Simulates a connection drop by killing the connection
    /// 5. Retries HELLO until reconnection succeeds and verifies RESP3 persisted
    /// This ensures that protocol version changed via HELLO command persists across reconnections.
    fn test_protocol_persistence_after_reconnection(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    connection_info: Some(RedisConnectionInfo {
                        protocol: redis::ProtocolVersion::RESP2,
                        ..Default::default()
                    }),
                    protocol: ProtocolVersion::RESP2,
                    ..Default::default()
                },
            )
            .await;

            let mut hello_cmd = redis::Cmd::new();
            hello_cmd.arg("HELLO");

            // Verify initial connection is using RESP2
            let initial_hello_response = test_basics
                .client
                .send_command(&mut hello_cmd, None)
                .await
                .unwrap();

            let initial_hello: std::collections::HashMap<String, Value> =
                redis::from_owned_redis_value(initial_hello_response).unwrap();
            assert_eq!(initial_hello.get("proto").unwrap(), &Value::Int(2));

            // Use HELLO command to change to RESP3
            let mut hello_3_cmd = redis::Cmd::new();
            hello_3_cmd.arg("HELLO").arg("3");
            let hello_3_response = test_basics
                .client
                .send_command(&mut hello_3_cmd, None)
                .await
                .unwrap();

            let hello_3_result: std::collections::HashMap<String, Value> =
                redis::from_owned_redis_value(hello_3_response).unwrap();
            assert_eq!(hello_3_result.get("proto").unwrap(), &Value::Int(3));

            // Kill the connection to simulate a network drop
            kill_connection(&mut test_basics.client).await;

            // Retry until reconnection completes, then verify RESP3 persisted
            let hello_info = retry_until_timeout(
                || async {
                    let mut client = test_basics.client.clone();
                    let mut cmd = hello_cmd.clone();
                    let response = client.send_command(&mut cmd, None).await.ok()?;
                    redis::from_owned_redis_value::<std::collections::HashMap<String, Value>>(
                        response,
                    )
                    .ok()
                },
                std::time::Duration::from_secs(3),
            )
            .await;
            assert_eq!(hello_info.get("proto").unwrap(), &Value::Int(3));
        });
    }

    // =========================================================================
    // RESET command - tracked state tests
    // Verifies handle_reset_command correctly updates glide-core tracked state
    // so reconnections restore the post-RESET state, not the pre-RESET state.
    // =========================================================================

    /// Parse a CLIENT INFO response Value into one line per node.
    fn parse_client_info_values(val: Value) -> Vec<String> {
        match val {
            Value::BulkString(bytes) => vec![String::from_utf8_lossy(&bytes).to_string()],
            Value::VerbatimString { text, .. } => vec![text],
            other => {
                let map: HashMap<String, String> = redis::from_owned_redis_value(other).unwrap();
                map.into_values().collect()
            }
        }
    }

    /// Send CLIENT INFO to every node and return each node's line.
    async fn client_infos(client: &mut Client) -> Vec<String> {
        let mut cmd = redis::Cmd::new();
        cmd.arg("CLIENT").arg("INFO");
        let val = client
            .send_command(
                &mut cmd,
                Some(RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    None,
                ))),
            )
            .await
            .unwrap();
        parse_client_info_values(val)
    }

    /// Send CLIENT INFO and return as String (handles both standalone and cluster responses).
    async fn reset_test_get_client_info(client: &mut Client) -> String {
        client_infos(client)
            .await
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// Kill connection and retry CLIENT INFO until reconnect succeeds.
    async fn reset_test_get_info_after_reconnect(client: &mut Client) -> String {
        kill_connection(client).await;
        retry(|| async {
            let mut c = client.clone();
            let mut cmd = redis::Cmd::new();
            cmd.arg("CLIENT").arg("INFO");
            let val = c
                .send_command(
                    &mut cmd,
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllNodes,
                        None,
                    ))),
                )
                .await
                .ok()?;
            parse_client_info_values(val).into_iter().next()
        })
        .await
    }

    /// Send RESET command.
    async fn reset_test_send_reset(client: &mut Client) {
        let mut cmd = redis::Cmd::new();
        cmd.arg("RESET");
        client.send_command(&mut cmd, None).await.unwrap();
    }

    /// RESET reverts tracked DB to 0 after reconnection.
    /// SELECT 2 (tracked DB=2) -> RESET (tracked DB=0) -> kill -> reconnect on DB=0.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_reverts_database_to_zero(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            if use_cluster && !version_greater_or_equal(&mut test_basics.client, "9.0.0").await {
                return;
            }
            let mut select = redis::Cmd::new();
            select.arg("SELECT").arg("2");
            test_basics
                .client
                .send_command(&mut select, None)
                .await
                .unwrap();
            reset_test_send_reset(&mut test_basics.client).await;
            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            assert!(
                info.contains("db=0"),
                "expected db=0 after RESET+reconnect, got: {info}"
            );
        });
    }

    /// RESET with initial DB=3 in config -> reconnect uses DB=0 (post-RESET), not DB=3.
    /// Verifies handle_reset_command overrides ConnectionRequest.database_id.
    /// Cluster variant requires Valkey 9.0+ (multi-DB cluster support).
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_overrides_initial_database_config(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            if use_cluster {
                // Cluster multi-DB requires Valkey 9.0+. Check version with a db=0 client
                // before attempting to create a db=3 client.
                let mut version_check = setup_test_basics(
                    true,
                    TestConfiguration {
                        shared_server: true,
                        ..Default::default()
                    },
                )
                .await;
                if !version_greater_or_equal(&mut version_check.client, "9.0.0").await {
                    return;
                }
            }
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    database_id: 3,
                    ..Default::default()
                },
            )
            .await;
            let initial = reset_test_get_client_info(&mut test_basics.client).await;
            assert!(
                initial.contains("db=3"),
                "expected db=3 initially, got: {initial}"
            );
            reset_test_send_reset(&mut test_basics.client).await;
            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            assert!(
                info.contains("db=0"),
                "expected db=0 after RESET overrides initial config, got: {info}"
            );
        });
    }

    /// RESET clears tracked client name after reconnection.
    /// CLIENT SETNAME foo (tracked) -> RESET (tracked None) -> kill -> reconnect with empty name.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_clears_client_name(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let mut setname = redis::Cmd::new();
            setname.arg("CLIENT").arg("SETNAME").arg("reset-test-name");
            test_basics
                .client
                .send_command(&mut setname, None)
                .await
                .unwrap();
            reset_test_send_reset(&mut test_basics.client).await;
            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            assert!(
                info.contains("name= ") || info.contains("name=\n"),
                "expected empty name after RESET+reconnect, got: {info}"
            );
        });
    }

    /// RESET with initial client_name in config -> reconnect uses empty name (post-RESET).
    /// Verifies handle_reset_command overrides ConnectionRequest.client_name.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_overrides_initial_client_name_config(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    client_name: Some("initial-name".to_string()),
                    ..Default::default()
                },
            )
            .await;
            let initial = reset_test_get_client_info(&mut test_basics.client).await;
            assert!(
                initial.contains("name=initial-name"),
                "expected initial-name, got: {initial}"
            );
            reset_test_send_reset(&mut test_basics.client).await;
            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            assert!(
                info.contains("name= ") || info.contains("name=\n"),
                "expected empty name after RESET overrides initial config, got: {info}"
            );
        });
    }

    /// RESET reverts tracked protocol to RESP2 after reconnection (standalone only).
    /// HELLO 3 (tracked RESP3) -> RESET (tracked RESP2) -> kill -> reconnect with RESP2.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_reverts_protocol_to_resp2() {
        block_on_all(async move {
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            if !version_greater_or_equal(&mut test_basics.client, "7.0.0").await {
                return;
            }
            let mut hello = redis::Cmd::new();
            hello.arg("HELLO").arg("3");
            test_basics
                .client
                .send_command(&mut hello, None)
                .await
                .unwrap();
            reset_test_send_reset(&mut test_basics.client).await;
            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            assert!(
                info.contains("resp=2"),
                "expected resp=2 after RESET+reconnect, got: {info}"
            );
        });
    }

    /// Case 1: RESET on auth server -> next command fails with NOAUTH.
    /// Per spec: "Deauthenticates the connection, requiring a call to AUTH to reauthenticate."
    /// The caller is responsible for re-authenticating after RESET.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_deauths_connection(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    connection_info: Some(redis::RedisConnectionInfo {
                        password: Some("ReallySecurePassword".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("RESET");
            let result = test_basics
                .client
                .clone()
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();
            // RESET routes to AllNodes; unwrap the aggregated response.
            let reset_values: Vec<Value> = match result {
                Value::SimpleString(_) => vec![result],
                Value::Array(arr) => arr,
                Value::Map(map) => map.into_iter().map(|(_, v)| v).collect(),
                other => panic!("unexpected RESET response: {other:?}"),
            };
            assert!(
                reset_values
                    .iter()
                    .all(|v| *v == Value::SimpleString("RESET".to_string())),
                "expected all RESET responses to be SimpleString(\"RESET\"), got: {reset_values:?}"
            );
            // Next command on the deauthed connection must fail with NOAUTH
            let mut ping_cmd = redis::Cmd::new();
            ping_cmd.arg("PING");
            let err = test_basics
                .client
                .clone()
                .send_command(&mut ping_cmd, None)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("NOAUTH"),
                "expected NOAUTH after RESET, got: {err}"
            );
        });
    }

    /// Case 2: RESET on auth server -> kill connection -> glide reconnects and re-auths automatically.
    /// glide-core stores the original credentials and uses them during reconnect handshake.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_reconnect_reauths_with_stored_credentials(
        #[values(false, true)] use_cluster: bool,
    ) {
        block_on_all(async {
            let config = TestConfiguration {
                use_tls: true,
                connection_info: Some(redis::RedisConnectionInfo {
                    password: Some("ReallySecurePassword".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, config.clone()).await;
            // Issue RESET - deauths the live connection
            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("RESET");
            test_basics
                .client
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();
            // Kill all connections via a direct authenticated connection, because the glide
            // client connection is deauthed after RESET and cannot send CLIENT KILL itself.
            let addrs: Vec<redis::ConnectionAddr> = match &test_basics.server {
                BackingServer::Standalone(server) => vec![
                    server
                        .as_ref()
                        .map(|s| s.get_client_addr())
                        .unwrap_or(get_shared_server_address(true)),
                ],
                BackingServer::Cluster(cluster) => cluster
                    .as_ref()
                    .map(|c| c.get_server_addresses())
                    .unwrap_or_else(|| get_shared_cluster_addresses(true)),
            };
            for addr in &addrs {
                kill_connection_via_addr(addr, Some("ReallySecurePassword")).await;
            }
            // Retry for up to 10s: glide reconnects and re-auths with stored credentials
            let key = generate_random_string(6);
            retry_until_timeout(
                || async {
                    let mut set_cmd = redis::Cmd::new();
                    set_cmd.arg("SET").arg(key.as_str()).arg("val");
                    test_basics
                        .client
                        .clone()
                        .send_command(&mut set_cmd, None)
                        .await
                        .ok()
                },
                std::time::Duration::from_secs(10),
            )
            .await;
        });
    }

    /// Case 3: RESET on auth server -> user manually calls AUTH -> client works again.
    /// The user is responsible for re-authenticating after RESET when auth is required.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_manual_reauth_restores_client(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    use_tls: true,
                    connection_info: Some(redis::RedisConnectionInfo {
                        password: Some("ReallySecurePassword".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await;
            let mut reset_cmd = redis::Cmd::new();
            reset_cmd.arg("RESET");
            test_basics
                .client
                .clone()
                .send_command(&mut reset_cmd, None)
                .await
                .unwrap();
            // Manually re-authenticate after RESET
            let mut auth_cmd = redis::Cmd::new();
            auth_cmd.arg("AUTH").arg("ReallySecurePassword");
            let auth_result = test_basics
                .client
                .clone()
                .send_command(&mut auth_cmd, None)
                .await
                .unwrap();
            assert_eq!(auth_result, Value::Okay);
            // Client should now work normally
            let key = generate_random_string(6);
            send_set_and_get(test_basics.client.clone(), key).await;
        });
    }

    /// RESET exits pubsub mode: after RESET, regular commands are accepted.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_exits_pubsub_mode(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            reset_test_send_reset(&mut test_basics.client).await;
            let key = generate_random_string(6);
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg(&key).arg("value");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .expect("SET should work after RESET");
        });
    }

    /// RESET clears pubsub desired subscriptions: handle_reset_command calls
    /// remove_desired_subscriptions for all kinds so the synchronizer does not
    /// resubscribe on reconnect.  We verify this indirectly: RESET followed by
    /// a kill-and-reconnect cycle must not leave the connection in pubsub mode.
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_reset_clears_pubsub_desired_state(#[values(false, true)] use_cluster: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            // RESET clears desired subscriptions in the synchronizer.
            reset_test_send_reset(&mut test_basics.client).await;
            // After reconnect the connection must not be in pubsub mode.
            let key = generate_random_string(6);
            let mut set_cmd = redis::Cmd::new();
            set_cmd.arg("SET").arg(&key).arg("value");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .expect("SET should work after RESET (no pubsub resubscription on reconnect)");
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_watchdog_timeout_fires_for_slow_command(#[values(false)] use_cluster: bool) {
        // Verify the watchdog fires a timeout for a command that exceeds the configured
        // request_timeout. Uses CLIENT PAUSE to make the server stop processing, then
        // sends a GET that will timeout.
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                use_cluster,
                TestConfiguration {
                    request_timeout: Some(100), // 100ms client timeout
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;

            // Pause the server for 2 seconds — all commands will block
            let mut pause_cmd = redis::Cmd::new();
            pause_cmd.arg("CLIENT").arg("PAUSE").arg("2000");
            let _ = test_basics.client.send_command(&mut pause_cmd, None).await;

            // Now send a GET — it will be queued at the server and not processed
            // until the pause ends, but our 100ms timeout fires first.
            let mut cmd = redis::Cmd::new();
            cmd.arg("GET").arg("watchdog_test_key");
            let result = test_basics.client.send_command(&mut cmd, None).await;
            assert!(
                result.is_err(),
                "Command should have timed out but got: {:?}",
                result
            );
            let err = result.unwrap_err();
            assert!(
                err.is_timeout(),
                "Error should be a timeout, got: {:?}",
                err
            );

            // Unpause so we don't affect other tests
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_mtls_cert_rotation_reconnect(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            // TODO #6532: the cluster arm is skipped because the Rust cluster
            // harness (tests/utilities/cluster.rs, `execute_cluster_script`) never
            // passes `--tls-auth-clients` to cluster_manager.py, which defaults it
            // off, so a cluster started here cannot enforce client-cert auth. Once
            // the harness passes the flag through, run the full rotation+reconnect
            // flow here for use_cluster == true instead of returning early.
            if use_cluster {
                println!(
                    "Skipping cluster arm: the Rust cluster harness does not pass \
                     --tls-auth-clients, so this cluster does not require client \
                     certs; cluster mTLS cert rotation is exercised in redis-rs \
                     test_cluster_async::mtls_test"
                );
                return;
            }

            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);

            let client_cert = tempdir.path().join("client.crt");
            let client_key = tempdir.path().join("client.key");

            rotate_client_cert_and_key(&tls_paths, &client_cert, &client_key);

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
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();

            let configuration = TestConfiguration {
                use_tls: true,
                shared_server: false,
                client_cert_path: Some(client_cert.to_string_lossy().to_string()),
                client_key_path: Some(client_key.to_string_lossy().to_string()),
                root_certs: vec![ca_cert_bytes],
                cert_reload_interval_seconds: Some(1),
                ..Default::default()
            };

            let connection_request =
                create_connection_request(std::slice::from_ref(&server_addr), &configuration);

            let client = Client::new(connection_request.into(), None)
                .await
                .expect("Failed to create mTLS client");
            let mut test_basics = TestBasics {
                server: BackingServer::Standalone(Some(server)),
                client,
            };

            let mut set_cmd = redis::cmd("SET");
            set_cmd.arg("mtls_test_key").arg("value_before_rotation");
            test_basics
                .client
                .send_command(&mut set_cmd, None)
                .await
                .expect("SET should succeed pre-rotation");

            let mut get_cmd = redis::cmd("GET");
            get_cmd.arg("mtls_test_key");
            let get_result = test_basics
                .client
                .send_command(&mut get_cmd, None)
                .await
                .expect("GET should succeed pre-rotation");
            assert_eq!(
                get_result,
                Value::BulkString(b"value_before_rotation".to_vec().into())
            );

            let mut client_info_cmd = redis::Cmd::new();
            client_info_cmd.arg("CLIENT").arg("INFO");
            let initial_info_response = test_basics
                .client
                .send_command(&mut client_info_cmd, None)
                .await
                .expect("CLIENT INFO should succeed");
            let initial_info = match initial_info_response {
                Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Value::VerbatimString { text, .. } => text,
                _ => panic!(
                    "Unexpected CLIENT INFO response: {:?}",
                    initial_info_response
                ),
            };
            let initial_client_id =
                extract_client_id(&initial_info).expect("Failed to extract initial client ID");

            rotate_client_cert_and_key(&tls_paths, &client_cert, &client_key);

            tokio::time::sleep(std::time::Duration::from_secs(2)).await;

            kill_connection(&mut test_basics.client).await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            let post_rotation_info = retry(|| async {
                let mut client = test_basics.client.clone();
                let mut cmd = redis::Cmd::new();
                cmd.arg("CLIENT").arg("INFO");
                let response = client.send_command(&mut cmd, None).await.ok()?;
                match response {
                    Value::BulkString(bytes) => Some(String::from_utf8_lossy(&bytes).to_string()),
                    Value::VerbatimString { text, .. } => Some(text),
                    _ => None,
                }
            })
            .await;

            let new_client_id =
                extract_client_id(&post_rotation_info).expect("Failed to extract new client ID");
            assert_ne!(
                initial_client_id, new_client_id,
                "Client ID should differ after reconnect (was {}, now {})",
                initial_client_id, new_client_id
            );

            let mut set_cmd2 = redis::cmd("SET");
            set_cmd2.arg("mtls_test_key").arg("value_after_rotation");
            test_basics
                .client
                .send_command(&mut set_cmd2, None)
                .await
                .expect("SET should succeed after rotation + reconnect");

            let mut get_cmd2 = redis::cmd("GET");
            get_cmd2.arg("mtls_test_key");
            let get_result2 = test_basics
                .client
                .send_command(&mut get_cmd2, None)
                .await
                .expect("GET should succeed after rotation + reconnect");
            assert_eq!(
                get_result2,
                Value::BulkString(b"value_after_rotation".to_vec().into())
            );
        });
    }

    /// A scope off an mTLS parent must connect with the parent's certificate
    /// material. The server runs with `--tls-auth-clients yes` and a private CA,
    /// so a scoped connection that drops the parent's `tls_params` fails the
    /// handshake twice over: it offers no client certificate, and it verifies the
    /// server against system roots rather than the test CA.
    ///
    /// Standalone only, for the same reason as `test_mtls_cert_rotation_reconnect`
    /// (see TODO #6532): the Rust cluster harness never passes
    /// `--tls-auth-clients` to `cluster_manager.py`, which defaults it off, so a
    /// cluster started here cannot require client certificates.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_scope_inherits_parent_mtls_cert_material() {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);

            let client_cert = tempdir.path().join("client.crt");
            let client_key = tempdir.path().join("client.key");
            rotate_client_cert_and_key(&tls_paths, &client_cert, &client_key);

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
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            let configuration = TestConfiguration {
                use_tls: true,
                shared_server: false,
                client_cert_path: Some(client_cert.to_string_lossy().to_string()),
                client_key_path: Some(client_key.to_string_lossy().to_string()),
                root_certs: vec![tls_paths.read_ca_cert_as_bytes()],
                cert_reload_interval_seconds: Some(1),
                ..Default::default()
            };

            let client = Client::new(
                create_connection_request(std::slice::from_ref(&server_addr), &configuration)
                    .into(),
                None,
            )
            .await
            .expect("Failed to create mTLS client");

            let backing = BackingServer::Standalone(Some(server));
            let bytes = scope_request_bytes(&backing, &configuration);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(client, bytes, routing_slot).await;

            let mut set_args = vec![key.clone().into_bytes(), b"scoped_mtls".to_vec()];
            scope
                .send("SET", &mut set_args)
                .await
                .expect("scoped SET over mTLS should succeed");

            let mut get_args = vec![key.into_bytes()];
            let value = scope
                .send("GET", &mut get_args)
                .await
                .expect("scoped GET over mTLS should succeed");
            assert_eq!(value, Value::BulkString(b"scoped_mtls".to_vec().into()));

            scope.release();
        });
    }

    /// `ACL WHOAMI` / `CLIENT INFO`-style single-line reply as a `String`.
    #[cfg(feature = "proto")]
    fn reply_as_string(value: Value) -> String {
        match value {
            Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
            Value::VerbatimString { text, .. } => text,
            Value::SimpleString(text) => text,
            other => panic!("expected a string reply, got: {other:?}"),
        }
    }

    /// The ACL user the connection is authenticated as.
    #[cfg(feature = "proto")]
    async fn acl_whoami(client: &mut Client) -> String {
        let mut cmd = redis::cmd("ACL");
        cmd.arg("WHOAMI");
        reply_as_string(
            client
                .send_command(&mut cmd, None)
                .await
                .expect("ACL WHOAMI should succeed"),
        )
    }

    /// `ACL WHOAMI` over a scoped connection.
    #[cfg(feature = "proto")]
    async fn scope_acl_whoami(scope: &ScopeHandle) -> String {
        let mut args = vec![b"WHOAMI".to_vec()];
        reply_as_string(
            scope
                .send("ACL", &mut args)
                .await
                .expect("scoped ACL WHOAMI should succeed"),
        )
    }

    /// A scope off a cluster parent must verify the node's certificate against the
    /// parent's private CA. No `--tls-auth-clients` is needed to discriminate:
    /// the cluster's server certificates are signed by the test CA, so a scope
    /// that drops the parent's `root_certs` either fails the fail-fast guard or
    /// verifies against system trust and fails the handshake. Covers the cluster
    /// half of the inheritance, which the standalone mTLS test cannot reach.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scope_inherits_parent_cluster_root_certs() {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();

            let cluster = RedisCluster::new_with_tls(3, 0, Some(tls_paths));
            let cluster_addresses = cluster.get_server_addresses();

            // `root_certs` alone, no client certificate: `create_connection_request`
            // switches the request to SecureTls, so the private CA is the only way
            // to verify the nodes.
            let configuration = TestConfiguration {
                use_tls: true,
                shared_server: false,
                cluster_mode: ClusterMode::Enabled,
                root_certs: vec![ca_cert_bytes],
                ..Default::default()
            };

            let client = Client::new(
                create_connection_request(&cluster_addresses, &configuration).into(),
                None,
            )
            .await
            .expect("Failed to create cluster client with a private CA");

            let backing = BackingServer::Cluster(Some(cluster));
            let bytes = scope_request_bytes(&backing, &configuration);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(client, bytes, routing_slot).await;

            let mut set_args = vec![key.clone().into_bytes(), b"scoped_cluster_tls".to_vec()];
            scope
                .send("SET", &mut set_args)
                .await
                .expect("scoped SET against a private-CA cluster should succeed");

            let mut get_args = vec![key.into_bytes()];
            let value = scope
                .send("GET", &mut get_args)
                .await
                .expect("scoped GET against a private-CA cluster should succeed");
            assert_eq!(
                value,
                Value::BulkString(b"scoped_cluster_tls".to_vec().into())
            );

            scope.release();
        });
    }

    /// Inline (byte-based) certificate material configures no reload handle, so a
    /// scope can only inherit it from the parent's static `tls_params` snapshot.
    /// The server runs `--tls-auth-clients yes`, so a scope that drops the
    /// snapshot offers no client certificate and never connects.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_scope_inherits_parent_inline_mtls_cert_material() {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);

            let client_cert = tempdir.path().join("client.crt");
            let client_key = tempdir.path().join("client.key");
            rotate_client_cert_and_key(&tls_paths, &client_cert, &client_key);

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
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            // Bytes, not paths, and no `cert_reload`: the parent ends up with a
            // `tls_params` snapshot and no reload handle.
            let configuration = TestConfiguration {
                use_tls: true,
                shared_server: false,
                client_cert: Some(std::fs::read(&client_cert).expect("read client cert")),
                client_key: Some(std::fs::read(&client_key).expect("read client key")),
                root_certs: vec![tls_paths.read_ca_cert_as_bytes()],
                ..Default::default()
            };

            let client = Client::new(
                create_connection_request(std::slice::from_ref(&server_addr), &configuration)
                    .into(),
                None,
            )
            .await
            .expect("Failed to create inline-mTLS client");

            let backing = BackingServer::Standalone(Some(server));
            let bytes = scope_request_bytes(&backing, &configuration);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let scope = ScopeHandle::setup(client, bytes, routing_slot).await;

            let mut set_args = vec![key.clone().into_bytes(), b"scoped_inline_mtls".to_vec()];
            scope
                .send("SET", &mut set_args)
                .await
                .expect("scoped SET over inline mTLS should succeed");

            let mut get_args = vec![key.into_bytes()];
            let value = scope
                .send("GET", &mut get_args)
                .await
                .expect("scoped GET over inline mTLS should succeed");
            assert_eq!(
                value,
                Value::BulkString(b"scoped_inline_mtls".to_vec().into())
            );

            scope.release();
        });
    }

    /// A lazy parent has no certificate material until its first command
    /// connects, so the material is recorded on the lazy-initialization path
    /// rather than at construction. Run one ordinary command, then take a scope:
    /// the scope must inherit what that connect adopted. Both modes, because
    /// standalone and cluster record it at different sites.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scope_inherits_lazy_parent_cert_material(#[values(false, true)] use_cluster: bool) {
        block_on_all(async move {
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();

            let (backing, addresses) = if use_cluster {
                let cluster = RedisCluster::new_with_tls(3, 0, Some(tls_paths));
                let addresses = cluster.get_server_addresses();
                (BackingServer::Cluster(Some(cluster)), addresses)
            } else {
                let server = RedisServer::new_with_tls(true, Some(tls_paths));
                let addresses = vec![server.get_client_addr()];
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                (BackingServer::Standalone(Some(server)), addresses)
            };

            let configuration = TestConfiguration {
                use_tls: true,
                shared_server: false,
                lazy_connect: true,
                cluster_mode: if use_cluster {
                    ClusterMode::Enabled
                } else {
                    ClusterMode::Disabled
                },
                root_certs: vec![ca_cert_bytes],
                ..Default::default()
            };

            let mut client = Client::new(
                create_connection_request(&addresses, &configuration).into(),
                None,
            )
            .await
            .expect("Failed to create lazy private-CA client");

            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            // The connect that records the certificate material happens here, not
            // in `Client::new`.
            let mut warmup = redis::cmd("GET");
            warmup.arg(&key);
            client
                .send_command(&mut warmup, None)
                .await
                .expect("the first command connects the lazy client");

            let bytes = scope_request_bytes(&backing, &configuration);
            let scope = ScopeHandle::setup(client, bytes, routing_slot).await;

            let mut set_args = vec![key.clone().into_bytes(), b"scoped_lazy_tls".to_vec()];
            scope
                .send("SET", &mut set_args)
                .await
                .expect("scoped SET off a lazily connected parent should succeed");

            let mut get_args = vec![key.into_bytes()];
            let value = scope
                .send("GET", &mut get_args)
                .await
                .expect("scoped GET off a lazily connected parent should succeed");
            assert_eq!(value, Value::BulkString(b"scoped_lazy_tls".to_vec().into()));

            scope.release();
        });
    }

    /// A scope must present the certificate the parent has *adopted*, not the one
    /// it connected with. `tls-auth-clients-user CN` makes that observable: the
    /// server authenticates each connection as the ACL user named by its client
    /// certificate's Common Name, so `ACL WHOAMI` reports which certificate was
    /// used. The parent starts as `alice`; after the files rotate to `bob` and the
    /// reload interval elapses, a new scope must report `bob`, while the parent's
    /// and the first scope's existing connections — which never re-handshake —
    /// still report `alice`.
    ///
    /// Requires Valkey 9.0, where `tls-auth-clients-user` was added; older servers
    /// refuse to start with the directive, so gate on the binary's version.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(LONG_CLUSTER_TEST_TIMEOUT)]
    fn test_scope_adopts_rotated_parent_cert_material() {
        block_on_all(async move {
            match installed_server_version() {
                Some((major, minor, _)) if (major, minor) >= (9, 0) => {}
                other => {
                    println!(
                        "Skipping: tls-auth-clients-user requires Valkey 9.0, found {other:?}"
                    );
                    return;
                }
            }

            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);

            let client_cert = tempdir.path().join("client.crt");
            let client_key = tempdir.path().join("client.key");
            rotate_client_cert_and_key_with_cn(&tls_paths, &client_cert, &client_key, "alice");

            // Both ACL users must exist before the first handshake: with
            // `tls-auth-clients-user CN` the server rejects a certificate whose CN
            // names no user, and there is no earlier connection to create them on.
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
                |cmd| {
                    cmd.arg("--tls-auth-clients-user").arg("CN");
                    for user in ["alice", "bob"] {
                        cmd.arg("--user")
                            .arg(user)
                            .arg("on")
                            .arg("nopass")
                            .arg("~*")
                            .arg("&*")
                            .arg("+@all");
                    }
                    cmd.spawn().expect("Failed to spawn server")
                },
            );
            let server_addr = server.get_client_addr();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            let configuration = TestConfiguration {
                use_tls: true,
                shared_server: false,
                client_cert_path: Some(client_cert.to_string_lossy().to_string()),
                client_key_path: Some(client_key.to_string_lossy().to_string()),
                root_certs: vec![tls_paths.read_ca_cert_as_bytes()],
                cert_reload_interval_seconds: Some(1),
                ..Default::default()
            };

            let mut client = Client::new(
                create_connection_request(std::slice::from_ref(&server_addr), &configuration)
                    .into(),
                None,
            )
            .await
            .expect("Failed to create mTLS client");

            assert_eq!(
                acl_whoami(&mut client).await,
                "alice",
                "the server authenticates the parent as its certificate's CN"
            );

            let backing = BackingServer::Standalone(Some(server));
            let bytes = scope_request_bytes(&backing, &configuration);
            let key = generate_random_string(10);
            let routing_slot = glide_core::pool::slot_for_key(key.as_bytes());

            let first_scope = ScopeHandle::setup(client.clone(), bytes.clone(), routing_slot).await;
            assert_eq!(scope_acl_whoami(&first_scope).await, "alice");

            rotate_client_cert_and_key_with_cn(&tls_paths, &client_cert, &client_key, "bob");
            // Past the 1s reload interval, so the parent's reload handle has
            // adopted the new pair.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;

            // `first_scope` is deliberately still borrowed, so this scope is a
            // fresh creation reading the parent's material now.
            let second_scope = ScopeHandle::setup(client.clone(), bytes, routing_slot).await;
            assert_eq!(
                scope_acl_whoami(&second_scope).await,
                "bob",
                "a scope created after the rotation must present the adopted certificate, \
                 not the parent's connect-time snapshot"
            );
            assert_eq!(
                acl_whoami(&mut client).await,
                "alice",
                "the parent's live connection does not re-handshake on rotation"
            );
            assert_eq!(
                scope_acl_whoami(&first_scope).await,
                "alice",
                "a live scope keeps the material it was created with until released"
            );

            second_scope.release();
            first_scope.release();
        });
    }

    /// Sets fake AWS credentials so `IAMTokenManager::new` can locally sign a SigV4
    /// token without reaching real AWS. Distinct from the `iam_tests`-gated
    /// `setup_mock_aws_credentials` above: this test runs under plain `proto`
    /// (no real ElastiCache/MemoryDB endpoint needed) since the local server
    /// accepts any AUTH password for the configured user (see `nopass` below).
    #[cfg(feature = "proto")]
    fn setup_test_credentials() {
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test_access_key");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test_secret_key");
            std::env::set_var("AWS_SESSION_TOKEN", "test_session_token");
        }
    }

    /// Starts a local server with an IAM-style `nopass` user and returns the
    /// server, its address, and the protobuf request configured for IAM auth.
    #[cfg(feature = "proto")]
    async fn setup_iam_local_server(
        iam_username: &str,
    ) -> (
        tempfile::TempDir,
        RedisServer,
        redis::ConnectionAddr,
        glide_core::connection_request::ConnectionRequest,
    ) {
        use ::protobuf::MessageField;
        use glide_core::connection_request as protobuf;
        use protobuf::{AuthenticationInfo as ProtoAuthInfo, IamCredentials, NodeAddress};
        use protobuf::{
            ConnectionRequest as ProtoConnectionRequest, ServiceType as ProtoServiceType,
        };

        // IAM auth requires TLS, so the server is TLS-enabled and the request
        // verifies it against the test CA — the scope exercises IAM `AUTH` over an
        // encrypted channel. `nopass` means ACL ignores the supplied password
        // entirely (verified empirically: `AUTH iamuser <anything>` succeeds), the
        // closest local stand-in for how a real ElastiCache/MemoryDB IAM-enabled
        // user accepts a valid-looking SigV4-signed token without real AWS access.
        let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
        let tls_paths = build_tls_file_paths(&tempdir);
        let ca_cert_bytes = tls_paths.read_ca_cert_as_bytes();
        let server = RedisServer::new_with_addr_tls_modules_and_spawner(
            redis::ConnectionAddr::TcpTls {
                host: "127.0.0.1".to_string(),
                port: get_available_port(),
                insecure: false,
                tls_params: None,
            },
            Some(tls_paths),
            &[],
            // No mTLS: IAM authenticates with a password-style AUTH, not a client
            // certificate, so the server must not require one.
            false,
            |cmd| cmd.spawn().expect("Failed to spawn server"),
        );
        let addr = server.get_client_addr();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (host, port) = match &addr {
            redis::ConnectionAddr::TcpTls { host, port, .. } => (host.clone(), *port),
            other => panic!("Expected a TLS test server address, got: {other:?}"),
        };

        // Connect the ACL-setup client over TLS too (insecure: skip verification —
        // this raw helper connection is not the subject under test).
        let setup_client = redis::Client::open(redis::ConnectionInfo {
            addr: redis::ConnectionAddr::TcpTls {
                host: host.clone(),
                port,
                insecure: true,
                tls_params: None,
            },
            redis: RedisConnectionInfo::default(),
        })
        .unwrap();
        let setup_conn = retry(|| async {
            setup_client
                .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                .await
                .ok()
        })
        .await;
        let mut acl_cmd = redis::cmd("ACL");
        acl_cmd
            .arg("SETUSER")
            .arg(iam_username)
            .arg("on")
            .arg("allkeys")
            .arg("+@all")
            .arg("nopass");
        setup_conn
            .send_packed_command(&acl_cmd)
            .await
            .expect("ACL SETUSER should succeed");

        let mut proto_request = ProtoConnectionRequest::new();
        proto_request.addresses.push(NodeAddress {
            host: host.clone().into(),
            port: port.into(),
            ..Default::default()
        });
        // Verify the server against the test CA (SecureTls); IAM auth requires TLS.
        proto_request.root_certs.push(ca_cert_bytes.into());
        proto_request.tls_mode = protobuf::TlsMode::SecureTls.into();
        let mut iam_credentials = IamCredentials::new();
        iam_credentials.cluster_name = "test-scope-iam-cluster".into();
        iam_credentials.region = "us-east-1".into();
        iam_credentials.service_type = ProtoServiceType::ELASTICACHE.into();
        let mut auth_info = ProtoAuthInfo::new();
        auth_info.username = iam_username.into();
        auth_info.iam_credentials = MessageField(Some(Box::new(iam_credentials)));
        proto_request.authentication_info = MessageField(Some(Box::new(auth_info)));

        (tempdir, server, addr, proto_request)
    }

    /// Reads `cmdstat_auth`'s `calls=` counter from `INFO commandstats`.
    #[cfg(feature = "proto")]
    async fn auth_call_count(conn: &mut redis::aio::MultiplexedConnection) -> u64 {
        let info_cmd = redis::cmd("INFO").arg("commandstats").to_owned();
        let raw = conn
            .send_packed_command(&info_cmd)
            .await
            .expect("INFO commandstats should succeed");
        auth_calls_from_info(raw)
    }

    /// `cmdstat_auth`'s `calls=` counter in an `INFO commandstats` reply, 0 when
    /// no AUTH has been seen.
    #[cfg(feature = "proto")]
    fn auth_calls_from_info(raw: Value) -> u64 {
        let text = match raw {
            Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
            Value::VerbatimString { text, .. } => text,
            Value::SimpleString(s) => s,
            other => panic!("Unexpected INFO reply shape: {other:?}"),
        };
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("cmdstat_auth:") {
                for field in rest.split(',') {
                    if let Some(calls) = field.strip_prefix("calls=") {
                        return calls.parse().expect("calls= should be numeric");
                    }
                }
            }
        }
        0
    }

    /// Starts a local server that requires `password` from the default user. Returns
    /// the server, an admin connection (authenticated before the password was set, so
    /// it can keep reconfiguring the server), and a request carrying that password.
    #[cfg(feature = "proto")]
    async fn setup_password_local_server(
        password: &str,
    ) -> (
        RedisServer,
        redis::aio::MultiplexedConnection,
        glide_core::connection_request::ConnectionRequest,
    ) {
        use ::protobuf::MessageField;
        use glide_core::connection_request as protobuf;
        use protobuf::AuthenticationInfo as ProtoAuthInfo;
        use protobuf::ConnectionRequest as ProtoConnectionRequest;
        use protobuf::TlsMode;

        let server = RedisServer::new(standalone_server_type(false));
        let addr = server.get_client_addr();
        let node_address = get_address_info(&addr);

        let admin_client = redis::Client::open(redis::ConnectionInfo {
            addr,
            redis: RedisConnectionInfo::default(),
        })
        .unwrap();
        let mut admin_conn = retry(|| async {
            admin_client
                .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                .await
                .ok()
        })
        .await;
        set_requirepass(&mut admin_conn, password).await;

        let mut proto_request = ProtoConnectionRequest::new();
        proto_request.addresses.push(node_address);
        proto_request.tls_mode = TlsMode::NoTls.into();
        let mut auth_info = ProtoAuthInfo::new();
        auth_info.password = password.into();
        proto_request.authentication_info = MessageField(Some(Box::new(auth_info)));

        (server, admin_conn, proto_request)
    }

    #[cfg(feature = "proto")]
    async fn set_requirepass(admin_conn: &mut redis::aio::MultiplexedConnection, password: &str) {
        let mut set = redis::cmd("CONFIG");
        set.arg("SET").arg("requirepass").arg(password);
        admin_conn
            .send_packed_command(&set)
            .await
            .expect("CONFIG SET requirepass should succeed");
    }

    /// `ACL WHOAMI` through a scope's raw connection, which is authenticated by
    /// whatever `create_scope_connection` did and nothing else.
    #[cfg(feature = "proto")]
    async fn scope_whoami(scope_id: u64) -> String {
        let args: Vec<Vec<u8>> = vec![b"WHOAMI".to_vec()];
        let value = glide_core::scope::execute_scope_command(scope_id, "ACL", &args, None)
            .await
            .expect("ACL WHOAMI through the scope should succeed");
        match value {
            Value::BulkString(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
            Value::SimpleString(s) => s,
            other => panic!("Unexpected ACL WHOAMI response shape: {other:?}"),
        }
    }

    /// A scope created after the owning Client's password was rotated must
    /// authenticate with the new password. The request bytes passed to the acquire
    /// were serialized before the rotation, so they carry the old password.
    #[cfg(feature = "proto")]
    #[rstest]
    #[case::immediate_auth(true)]
    #[case::store_only(false)]
    #[serial_test::serial]
    fn test_new_scope_authenticates_with_the_rotated_password(#[case] immediate_auth: bool) {
        use ::protobuf::Message as _;
        use glide_core::scope;

        block_on_all(async move {
            let (_server, mut admin_conn, proto_request) =
                setup_password_local_server("old-password").await;
            let bytes = proto_request
                .write_to_bytes()
                .expect("serialize scope connection request");
            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with the initial password should succeed");

            set_requirepass(&mut admin_conn, "new-password").await;
            client
                .update_connection_password(Some("new-password".to_string()), immediate_auth)
                .await
                .expect("update_connection_password should succeed");

            let client_id = 3u64;
            scope::register_client(client_id, client.clone());
            let runtime = tokio::runtime::Handle::current();
            let scope_id = scope::acquire_scope(
                client_id,
                bytes,
                &runtime,
                None,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("a scope created after the rotation must authenticate with the new password");

            let args: Vec<Vec<u8>> = vec![];
            let pong = scope::execute_scope_command(scope_id, "PING", &args, None)
                .await
                .expect("the scope connection must be authenticated");
            assert_eq!(pong, Value::SimpleString("PONG".to_string()));

            scope::release_scope(scope_id, client_id, &runtime);
            scope::unregister_client(client_id);
        });
    }

    /// Updating the password via `update_connection_password` while a connection
    /// is dropped must allow the reconnect loop to recover with the new password (#7698).
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
    fn test_update_connection_password_during_reconnect_loop() {
        block_on_all(async {
            let (_server, mut admin_conn, proto_request) =
                setup_password_local_server("old-password").await;
            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with initial password should succeed");

            set_requirepass(&mut admin_conn, "new-password").await;

            // Drop the client's connection, keeping admin_conn, so the client enters the reconnect loop
            admin_conn
                .send_packed_command(redis::cmd("CLIENT").arg("KILL").arg("SKIPME").arg("YES"))
                .await
                .expect("CLIENT KILL should succeed");

            // Wait until the server has rejected a reconnect attempt with the old password
            retry_until_timeout(
                || async {
                    let log: Vec<Value> = redis::from_owned_redis_value(
                        admin_conn
                            .send_packed_command(redis::cmd("ACL").arg("LOG"))
                            .await
                            .expect("ACL LOG should succeed"),
                    )
                    .expect("ACL LOG should return an array");
                    (!log.is_empty()).then_some(())
                },
                std::time::Duration::from_secs(10),
            )
            .await;

            client
                .update_connection_password(Some("new-password".to_string()), false)
                .await
                .expect("update_connection_password should succeed");

            retry_until_timeout(
                || async {
                    client
                        .clone()
                        .send_command(&mut redis::cmd("PING"), None)
                        .await
                        .ok()
                },
                std::time::Duration::from_secs(10),
            )
            .await;
        });
    }

    /// A raw `AUTH <user> <password>` sent through the Client changes what a
    /// reconnect authenticates with, so it must change what a new scope
    /// authenticates with, for the username as well as the password.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_new_scope_authenticates_as_the_user_of_a_raw_auth_command() {
        use ::protobuf::Message as _;
        use glide_core::scope;

        block_on_all(async {
            let (_server, admin_conn, proto_request) =
                setup_password_local_server("old-password").await;
            let bytes = proto_request
                .write_to_bytes()
                .expect("serialize scope connection request");
            let client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with the initial password should succeed");

            let mut setuser = redis::cmd("ACL");
            setuser
                .arg("SETUSER")
                .arg("rotated-user")
                .arg("on")
                .arg("allkeys")
                .arg("+@all")
                .arg(">user-password");
            admin_conn
                .send_packed_command(&setuser)
                .await
                .expect("ACL SETUSER should succeed");

            let mut auth = redis::cmd("AUTH");
            auth.arg("rotated-user").arg("user-password");
            client
                .clone()
                .send_command(&mut auth, None)
                .await
                .expect("AUTH through the Client should succeed");

            let client_id = 4u64;
            scope::register_client(client_id, client.clone());
            let runtime = tokio::runtime::Handle::current();
            let scope_id = scope::acquire_scope(
                client_id,
                bytes,
                &runtime,
                None,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("scope acquire after a raw AUTH");

            assert_eq!(
                scope_whoami(scope_id).await,
                "rotated-user",
                "the scope must authenticate as the user the Client authenticated as"
            );

            scope::release_scope(scope_id, client_id, &runtime);
            scope::unregister_client(client_id);
        });
    }
    /// A one-argument `AUTH <password>` authenticates the default user. A scope
    /// built afterwards must authenticate as `default` too, not pair the
    /// previously stored username with the default user's password.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_new_scope_authenticates_as_default_after_a_one_argument_auth() {
        use ::protobuf::Message as _;
        use glide_core::scope;

        block_on_all(async {
            let (_server, admin_conn, proto_request) =
                setup_password_local_server("old-password").await;
            let bytes = proto_request
                .write_to_bytes()
                .expect("serialize scope connection request");
            let client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with the initial password should succeed");

            let mut setuser = redis::cmd("ACL");
            setuser
                .arg("SETUSER")
                .arg("rotated-user")
                .arg("on")
                .arg("allkeys")
                .arg("+@all")
                .arg(">user-password");
            admin_conn
                .send_packed_command(&setuser)
                .await
                .expect("ACL SETUSER should succeed");

            let mut auth_user = redis::cmd("AUTH");
            auth_user.arg("rotated-user").arg("user-password");
            client
                .clone()
                .send_command(&mut auth_user, None)
                .await
                .expect("AUTH as the named user should succeed");

            let mut auth_default = redis::cmd("AUTH");
            auth_default.arg("old-password");
            client
                .clone()
                .send_command(&mut auth_default, None)
                .await
                .expect("one-argument AUTH as the default user should succeed");

            let client_id = 6u64;
            scope::register_client(client_id, client.clone());
            let runtime = tokio::runtime::Handle::current();
            let scope_id = scope::acquire_scope(
                client_id,
                bytes,
                &runtime,
                None,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("scope acquire after a one-argument AUTH");

            assert_eq!(
                scope_whoami(scope_id).await,
                "default",
                "the scope must authenticate as the default user, like the Client"
            );

            scope::release_scope(scope_id, client_id, &runtime);
            scope::unregister_client(client_id);
        });
    }

    /// `HELLO 3 AUTH <user> <password>` sent through the Client changes what a
    /// reconnect authenticates with, so it must change what a new scope
    /// authenticates with, for the username as well as the password.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_new_scope_authenticates_as_the_user_of_a_hello_auth_command() {
        use ::protobuf::Message as _;
        use glide_core::scope;

        block_on_all(async {
            let (_server, admin_conn, proto_request) =
                setup_password_local_server("old-password").await;
            let bytes = proto_request
                .write_to_bytes()
                .expect("serialize scope connection request");
            let client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with the initial password should succeed");

            let mut setuser = redis::cmd("ACL");
            setuser
                .arg("SETUSER")
                .arg("hello-user")
                .arg("on")
                .arg("allkeys")
                .arg("+@all")
                .arg(">user-password");
            admin_conn
                .send_packed_command(&setuser)
                .await
                .expect("ACL SETUSER should succeed");

            let mut hello = redis::cmd("HELLO");
            hello
                .arg("3")
                .arg("AUTH")
                .arg("hello-user")
                .arg("user-password");
            client
                .clone()
                .send_command(&mut hello, None)
                .await
                .expect("HELLO ... AUTH through the Client should succeed");

            let client_id = 5u64;
            scope::register_client(client_id, client.clone());
            let runtime = tokio::runtime::Handle::current();
            let scope_id = scope::acquire_scope(
                client_id,
                bytes,
                &runtime,
                None,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("scope acquire after HELLO ... AUTH");

            assert_eq!(
                scope_whoami(scope_id).await,
                "hello-user",
                "the scope must authenticate as the user the Client authenticated as"
            );

            scope::release_scope(scope_id, client_id, &runtime);
            scope::unregister_client(client_id);
        });
    }

    /// Regression test for the initial AUTH on a scoped connection
    /// (`create_scope_connection`), isolated from the command-time rotation
    /// re-authentication that otherwise masks it.
    ///
    /// The command is sent through `execute_scope_command` with `client: None`,
    /// the raw path that cannot re-authenticate, so the identity observed here is
    /// whatever `create_scope_connection`'s init pipeline established and nothing
    /// else. (`send_scope_command` requires a parent and would re-auth.)
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_scope_initial_connect_authenticates_as_iam_user() {
        use ::protobuf::Message as _;
        use glide_core::scope;

        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, _addr, proto_request) =
                setup_iam_local_server(iam_username).await;
            let connection_request_bytes = proto_request
                .write_to_bytes()
                .expect("serialize scope connection request");

            let client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");

            let client_id = 2u64;
            scope::register_client(client_id, client.clone());

            let runtime = tokio::runtime::Handle::current();
            let scope_id = scope::acquire_scope(
                client_id,
                connection_request_bytes.clone(),
                &runtime,
                None,
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("scope acquire with IAM credentials");

            let args: Vec<Vec<u8>> = vec![b"WHOAMI".to_vec()];
            let response = scope::execute_scope_command(scope_id, "ACL", &args, None).await;

            let value = response.expect("ACL WHOAMI through the scope should succeed");
            let whoami = match value {
                Value::BulkString(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                Value::SimpleString(s) => s,
                other => panic!("Unexpected ACL WHOAMI response shape: {other:?}"),
            };
            assert_eq!(
                whoami, iam_username,
                "create_scope_connection must AUTH as the IAM identity on initial connect"
            );

            scope::release_scope(scope_id, client_id, &runtime);
            scope::unregister_client(client_id);
        });
    }

    /// Regression test for the real, binding-facing scope path with IAM
    /// configured. Checks `create_scope_connection`'s init AUTH via the
    /// server's `cmdstat_auth` counter, read before any scope command is sent
    /// — an identity-only check here can't catch a missing init AUTH, since
    /// `send_command_on_connection`'s rotation-detection would silently repair
    /// it on the first command. Then confirms the two mechanisms work
    /// together via `ScopeHandle`'s `Some(&client)` send.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_scope_full_path_authenticates_as_iam_user_with_client() {
        use ::protobuf::Message as _;

        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, addr, proto_request) =
                setup_iam_local_server(iam_username).await;
            let bytes = proto_request
                .clone()
                .write_to_bytes()
                .expect("serialize scope connection request");

            let client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");

            let admin_client = redis::Client::open(redis::ConnectionInfo {
                addr: addr.clone(),
                redis: RedisConnectionInfo::default(),
            })
            .unwrap();
            let mut admin_conn = retry(|| async {
                admin_client
                    .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                    .await
                    .ok()
            })
            .await;
            let auth_calls_before_setup = auth_call_count(&mut admin_conn).await;

            let scope = ScopeHandle::setup(client, bytes, 0).await;

            // Read before sending any scope command, so a later self-healing
            // re-auth can't cover for a missing init AUTH here.
            let auth_calls_after_setup = auth_call_count(&mut admin_conn).await;
            assert_eq!(
                auth_calls_after_setup - auth_calls_before_setup,
                1,
                "create_scope_connection should send exactly one AUTH while establishing \
                 the scoped connection (before={auth_calls_before_setup}, \
                 after={auth_calls_after_setup})"
            );

            let mut args: Vec<Vec<u8>> = vec![b"WHOAMI".to_vec()];
            let response = scope.send("ACL", &mut args).await;

            let value = response.expect("ACL WHOAMI through the scope should succeed");
            let whoami = match value {
                Value::BulkString(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                Value::SimpleString(s) => s,
                other => panic!("Unexpected ACL WHOAMI response shape: {other:?}"),
            };
            assert_eq!(
                whoami, iam_username,
                "scope should authenticate as the IAM identity end-to-end through the \
                 real Some(&client) path"
            );

            scope.release();
        });
    }

    /// Scope connections authenticate with the owning Client's current password,
    /// not the password the pool was seeded with. After
    /// `update_connection_password`, a scope connection built afterwards AUTHs
    /// with the new password. An idle scope connection re-AUTHs before its next
    /// command only after `immediate_auth` succeeded; a store-only update is for
    /// reconnects, so it leaves the idle connection's session alone, exactly as
    /// it leaves the client's own connection, and the connection keeps working
    /// even while the server does not hold the new password yet.
    ///
    /// The store-only case therefore updates the client *before* rotating the
    /// server; the `immediate_auth` case must rotate the server first.
    ///
    /// The server keeps an already-authenticated session valid across a password
    /// change, so command success on the reused connection proves nothing by
    /// itself; the idle half is observed on the node's `cmdstat_auth` counter,
    /// read raw through the scope (`client: None`, which cannot re-AUTH). Both
    /// halves also check the session's identity with `ACL WHOAMI`: the old
    /// password is removed from the server, but `default` is `nopass`, so a build
    /// that skipped AUTH would still answer commands.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_scope_authenticates_with_the_updated_password(
        #[values(false, true)] use_cluster: bool,
        #[values(false, true)] immediate_auth: bool,
    ) {
        use glide_core::scope;

        // A dedicated ACL user, so the rotation never touches `default`: the
        // cluster teardown script authenticates as `default`.
        const USERNAME: &str = "scopeuser";
        const OLD_PASSWORD: &str = "ReallySecurePassword";
        const NEW_PASSWORD: &str = "EvenMoreSecurePassword";

        block_on_all(async move {
            let configuration = TestConfiguration {
                shared_server: false,
                connection_info: Some(RedisConnectionInfo {
                    username: Some(USERNAME.to_string()),
                    password: Some(OLD_PASSWORD.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut test_basics = setup_test_basics(use_cluster, configuration.clone()).await;
            let bytes = scope_request_bytes(&test_basics.server, &configuration);
            let client = test_basics.client.clone();

            let client_id = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos() as u64;
            scope::register_client(client_id, client.clone());
            let runtime = tokio::runtime::Handle::current();
            let acquire =
                || acquire_scope_within(client_id, &bytes, std::time::Duration::from_secs(5));
            let whoami = |scope_id: u64| async move {
                match scope::execute_scope_command(scope_id, "ACL", &[b"WHOAMI".to_vec()], None)
                    .await
                    .expect("raw ACL WHOAMI through the scope")
                {
                    Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                    Value::SimpleString(s) => s,
                    other => panic!("Unexpected ACL WHOAMI reply shape: {other:?}"),
                }
            };

            // Scope A is released so it sits idle across the rotation.
            let scope_a = acquire()
                .await
                .expect("scope acquirable with the seeded password");
            scope::send_scope_command(scope_a, "PING", &mut [], &client)
                .await
                .expect("scope works before the password changes");
            scope::release_scope(scope_a, client_id, &runtime);
            let pool = glide_core::pool::get_or_create_scope_pool(client_id, bytes.clone()).pool;
            retry(|| async { (pool.lock().idle.len() == 1).then_some(()) }).await;

            // `<OLD_PASSWORD` removes the old password, so any later AUTH with it
            // is rejected.
            async fn rotate_server_password(client: &mut Client) {
                let mut rotate = redis::cmd("ACL");
                rotate
                    .arg("SETUSER")
                    .arg(USERNAME)
                    .arg(format!(">{NEW_PASSWORD}"))
                    .arg(format!("<{OLD_PASSWORD}"));
                assert_eq!(
                    client.send_command(&mut rotate, None).await.unwrap(),
                    Value::Okay
                );
            }
            if immediate_auth {
                rotate_server_password(&mut test_basics.client).await;
            }
            test_basics
                .client
                .update_connection_password(Some(NEW_PASSWORD.to_string()), immediate_auth)
                .await
                .expect("update_connection_password should succeed");

            // Idle half. Both INFO reads go through the raw path on the same
            // connection, so the counter is that node's and the reads add no AUTH.
            let reused_a = acquire()
                .await
                .expect("the idle scope connection is reusable");
            let info_args: Vec<Vec<u8>> = vec![b"commandstats".to_vec()];
            let auth_calls_before = auth_calls_from_info(
                scope::execute_scope_command(reused_a, "INFO", &info_args, None)
                    .await
                    .expect("raw INFO through the reused scope"),
            );
            scope::send_scope_command(reused_a, "PING", &mut [], &client)
                .await
                .expect("the reused scope connection works after the password update");
            let auth_calls_after = auth_calls_from_info(
                scope::execute_scope_command(reused_a, "INFO", &info_args, None)
                    .await
                    .expect("raw INFO through the reused scope"),
            );
            assert_eq!(
                auth_calls_after - auth_calls_before,
                u64::from(immediate_auth),
                "the reused scope connection re-AUTHs once after immediate_auth and never after a store-only update"
            );
            assert_eq!(
                whoami(reused_a).await,
                USERNAME,
                "the reused scope connection must still be authenticated as the client's user"
            );

            if !immediate_auth {
                rotate_server_password(&mut test_basics.client).await;
            }

            // Build half: holding the reused idle connection forces the second
            // acquire to build a new one.
            let scope_b = acquire().await.expect(
                "a scope connection built after the rotation must AUTH with the new password",
            );
            scope::send_scope_command(scope_b, "PING", &mut [], &client)
                .await
                .expect("the newly built scope connection works");
            assert_eq!(
                whoami(scope_b).await,
                USERNAME,
                "the newly built scope connection must be authenticated as the client's user"
            );

            scope::release_scope(reused_a, client_id, &runtime);
            scope::release_scope(scope_b, client_id, &runtime);
            scope::unregister_client(client_id);
        });
    }

    /// A rejected IAM re-authentication must not leave the connection in the pool:
    /// the bookmark advances only on success, so a retained connection would retry
    /// the same failing AUTH for the next borrower.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_failed_iam_reauth_discards_the_scoped_connection() {
        use ::protobuf::Message as _;

        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, addr, proto_request) =
                setup_iam_local_server(iam_username).await;
            let bytes = proto_request
                .clone()
                .write_to_bytes()
                .expect("serialize scope connection request");

            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");
            let scope = ScopeHandle::setup(client.clone(), bytes, 0).await;

            let mut args: Vec<Vec<u8>> = vec![b"WHOAMI".to_vec()];
            scope
                .send("ACL", &mut args)
                .await
                .expect("the scope should work before the credentials change");

            // Revoke `nopass` so the generated IAM token no longer authenticates.
            let admin_client = redis::Client::open(redis::ConnectionInfo {
                addr,
                redis: RedisConnectionInfo::default(),
            })
            .unwrap();
            let admin_conn = retry(|| async {
                admin_client
                    .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                    .await
                    .ok()
            })
            .await;
            let mut revoke = redis::cmd("ACL");
            revoke
                .arg("SETUSER")
                .arg(iam_username)
                .arg("on")
                .arg("allkeys")
                .arg("+@all")
                .arg("resetpass")
                .arg(">not-the-iam-token");
            admin_conn
                .send_packed_command(&revoke)
                .await
                .expect("ACL SETUSER should succeed");

            client
                .refresh_iam_token()
                .await
                .expect("refresh_iam_token should succeed with IAM configured");

            let mut args: Vec<Vec<u8>> = vec![b"WHOAMI".to_vec()];
            let err = scope
                .send("ACL", &mut args)
                .await
                .expect_err("the rotation's AUTH is rejected, so the command must fail");
            assert_eq!(
                err.kind(),
                redis::ErrorKind::AuthenticationFailed,
                "a failed re-auth must be identifiable by the caller, got: {err:?}"
            );

            scope.release();

            let pool = scope.pool.lock();
            assert!(
                pool.idle.is_empty(),
                "a connection whose re-auth failed must not be returned to idle"
            );
            assert_eq!(
                pool.total_count.load(std::sync::atomic::Ordering::Acquire),
                0,
                "discarding the connection must free its slot"
            );
        });
    }

    /// Regression test for the scope path's IAM rotation re-authentication.
    ///
    /// Drives the real consumer, `Client::send_command_on_connection`, with two
    /// independent `AuthGeneration` bookmarks on two separate connections,
    /// and asserts that a single token rotation makes each connection send its own
    /// `AUTH`. That is precisely what the shared `token_changed` flag could not do:
    /// whichever consumer looked first cleared it and the other silently missed the
    /// rotation.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_iam_rotation_reauthenticates_each_connection_independently() {
        use glide_core::client::AuthGeneration;

        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, addr, proto_request) =
                setup_iam_local_server(iam_username).await;

            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");

            // Two raw connections standing in for two scoped connections, plus an
            // admin connection used only to read the server's AUTH counter.
            let raw_client = redis::Client::open(redis::ConnectionInfo {
                addr: addr.clone(),
                redis: RedisConnectionInfo::default(),
            })
            .unwrap();
            let open_conn = || async {
                retry(|| async {
                    raw_client
                        .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                        .await
                        .ok()
                })
                .await
            };
            let mut conn_a = open_conn().await;
            let mut conn_b = open_conn().await;
            let mut admin_conn = open_conn().await;

            // Each connection owns its own bookmark, exactly as `ScopedConnection`
            // does; `NEVER` makes the first command on each connection authenticate.
            let mut bookmark_a = AuthGeneration::NEVER;
            let mut bookmark_b = AuthGeneration::NEVER;

            let whoami_cmd = redis::cmd("ACL").arg("WHOAMI").to_owned();
            let whoami = |value: redis::RedisResult<Value>| -> String {
                match value.expect("ACL WHOAMI through send_command_on_connection should succeed") {
                    Value::BulkString(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                    Value::SimpleString(s) => s,
                    other => panic!("Unexpected ACL WHOAMI response shape: {other:?}"),
                }
            };

            // Initial authentication on both connections. This also covers the
            // malformed single-argument `AUTH` bug: a one-arg AUTH is rejected by
            // the server, so an identity assertion here fails without the username.
            let a_initial = client
                .send_command_on_connection(&whoami_cmd, &mut conn_a, &mut bookmark_a, false)
                .await;
            assert_eq!(whoami(a_initial), iam_username);
            let b_initial = client
                .send_command_on_connection(&whoami_cmd, &mut conn_b, &mut bookmark_b, false)
                .await;
            assert_eq!(whoami(b_initial), iam_username);

            let auth_calls_before_rotation = auth_call_count(&mut admin_conn).await;

            // One rotation. Both bookmarks are now stale by exactly one generation.
            client
                .refresh_iam_token()
                .await
                .expect("refresh_iam_token should succeed with IAM configured");

            // Connection A observes the rotation first and updates its bookmark.
            let a_after = client
                .send_command_on_connection(&whoami_cmd, &mut conn_a, &mut bookmark_a, false)
                .await;
            assert_eq!(whoami(a_after), iam_username);

            // Connection B must still observe the same rotation. Under the shared
            // `token_changed` flag, A's re-auth above cleared it and this connection
            // sends no AUTH at all.
            let b_after = client
                .send_command_on_connection(&whoami_cmd, &mut conn_b, &mut bookmark_b, false)
                .await;
            assert_eq!(whoami(b_after), iam_username);

            let auth_calls_after_rotation = auth_call_count(&mut admin_conn).await;
            assert_eq!(
                auth_calls_after_rotation - auth_calls_before_rotation,
                2,
                "a single token rotation must make each connection send its own AUTH \
                 (before={auth_calls_before_rotation}, after={auth_calls_after_rotation})"
            );

            // And no further AUTH once both bookmarks are current again.
            let a_settled = client
                .send_command_on_connection(&whoami_cmd, &mut conn_a, &mut bookmark_a, false)
                .await;
            assert_eq!(whoami(a_settled), iam_username);
            assert_eq!(
                auth_call_count(&mut admin_conn).await,
                auth_calls_after_rotation,
                "an up-to-date bookmark must not re-authenticate"
            );
        });
    }

    /// Marks a client pool-managed and drives commands through the real
    /// `send_command` dispatch gate (`prepare_for_borrow`). Mirrors the scope
    /// path's `test_iam_rotation_reauthenticates_each_connection_independently`,
    /// but for the pooled-client borrow path: a single token rotation must make
    /// the borrowed client re-AUTH exactly once on its next command, and an
    /// up-to-date generation must send no AUTH.
    ///
    /// A-B: neutralize the `is_pool_managed` gate (or the generation compare) in
    /// `prepare_for_borrow` and the post-rotation AUTH count stays 0.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_pool_borrow_reauthenticates_after_rotation() {
        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, addr, proto_request) =
                setup_iam_local_server(iam_username).await;

            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");
            // The borrow reconcile applies only to pool-managed clients; this is
            // the marking that `ClientPool::add_client`/`add_client_reserved` do.
            client.mark_pool_managed();

            let admin_client = redis::Client::open(redis::ConnectionInfo {
                addr: addr.clone(),
                redis: RedisConnectionInfo::default(),
            })
            .unwrap();
            let mut admin_conn = retry(|| async {
                admin_client
                    .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                    .await
                    .ok()
            })
            .await;

            // First command authenticates as the IAM user (also covers the
            // single-arg AUTH bug: a username-less AUTH would fail this identity
            // assertion).
            let whoami_cmd = redis::cmd("ACL").arg("WHOAMI").to_owned();
            let whoami = |value: redis::RedisResult<Value>| -> String {
                match value.expect("ACL WHOAMI through send_command should succeed") {
                    Value::BulkString(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                    Value::SimpleString(s) => s,
                    other => panic!("Unexpected ACL WHOAMI response shape: {other:?}"),
                }
            };
            let initial = client
                .clone()
                .send_command(&mut whoami_cmd.clone(), None)
                .await;
            assert_eq!(whoami(initial), iam_username);

            let auth_before = auth_call_count(&mut admin_conn).await;

            // One rotation: the borrowed client's generation is now stale by one.
            client
                .refresh_iam_token()
                .await
                .expect("refresh_iam_token should succeed with IAM configured");

            // Next command on borrow must re-AUTH exactly once, and still be the
            // IAM user.
            let after = client
                .clone()
                .send_command(&mut whoami_cmd.clone(), None)
                .await;
            assert_eq!(whoami(after), iam_username);
            let auth_after = auth_call_count(&mut admin_conn).await;
            assert_eq!(
                auth_after - auth_before,
                1,
                "a single rotation must make the borrowed client re-AUTH exactly once \
                 (before={auth_before}, after={auth_after})"
            );

            // No further AUTH once the generation is current again.
            let settled = client
                .clone()
                .send_command(&mut whoami_cmd.clone(), None)
                .await;
            assert_eq!(whoami(settled), iam_username);
            assert_eq!(
                auth_call_count(&mut admin_conn).await,
                auth_after,
                "an up-to-date generation must not re-authenticate"
            );
        });
    }

    /// After a rotation, many commands issued concurrently on clones of one
    /// borrowed client must coalesce to exactly one AUTH: `iam_reconcile_lock`
    /// serializes the re-AUTH and later acquirers re-read the generation and skip.
    ///
    /// A-B: remove the lock (or the post-lock generation re-check) in
    /// `prepare_for_borrow` and the AUTH count jumps to ~N instead of 1.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_pool_borrow_concurrent_commands_send_single_auth() {
        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, addr, proto_request) =
                setup_iam_local_server(iam_username).await;

            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");
            client.mark_pool_managed();

            let admin_client = redis::Client::open(redis::ConnectionInfo {
                addr: addr.clone(),
                redis: RedisConnectionInfo::default(),
            })
            .unwrap();
            let mut admin_conn = retry(|| async {
                admin_client
                    .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                    .await
                    .ok()
            })
            .await;

            // Warm the connection so the initial AUTH is not part of the count.
            let mut ping = redis::cmd("PING");
            client
                .clone()
                .send_command(&mut ping, None)
                .await
                .expect("initial PING should succeed");

            let auth_before = auth_call_count(&mut admin_conn).await;

            // One rotation, then fire N commands concurrently on clones. All see
            // the same stale generation at once.
            client
                .refresh_iam_token()
                .await
                .expect("refresh_iam_token should succeed with IAM configured");

            const CONCURRENCY: usize = 300;
            let mut handles = Vec::with_capacity(CONCURRENCY);
            for _ in 0..CONCURRENCY {
                let mut c = client.clone();
                handles.push(tokio::spawn(async move {
                    let mut cmd = redis::cmd("ACL").arg("WHOAMI").to_owned();
                    c.send_command(&mut cmd, None).await
                }));
            }
            for h in handles {
                let who = h.await.expect("task should not panic");
                let name = match who.expect("WHOAMI should succeed") {
                    Value::BulkString(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                    Value::SimpleString(s) => s,
                    other => panic!("Unexpected WHOAMI shape: {other:?}"),
                };
                assert_eq!(name, iam_username);
            }

            let auth_after = auth_call_count(&mut admin_conn).await;
            assert_eq!(
                auth_after - auth_before,
                1,
                "{CONCURRENCY} concurrent commands after one rotation must coalesce to a \
                 single AUTH (before={auth_before}, after={auth_after})"
            );
        });
    }

    /// A rejected borrow-time re-AUTH must make the command fail (identifiably),
    /// not silently dispatch on the stale-auth connection. Mirrors the scope
    /// path's `test_failed_iam_reauth_discards_the_scoped_connection`.
    ///
    /// A-B: drop the `result?`/AUTH error propagation in the reconcile and the
    /// command succeeds (or the bookmark advances) despite the failed AUTH.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_pool_borrow_failed_reauth_fails_command() {
        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            let (_tempdir, _server, addr, proto_request) =
                setup_iam_local_server(iam_username).await;

            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("Client::new with IAM config should succeed against local server");
            client.mark_pool_managed();

            // Works before the credential change.
            let mut whoami = redis::cmd("ACL").arg("WHOAMI").to_owned();
            client
                .clone()
                .send_command(&mut whoami, None)
                .await
                .expect("the borrowed client should work before the credentials change");

            // Revoke `nopass` so the generated IAM token no longer authenticates.
            let admin_client = redis::Client::open(redis::ConnectionInfo {
                addr,
                redis: RedisConnectionInfo::default(),
            })
            .unwrap();
            let admin_conn = retry(|| async {
                admin_client
                    .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                    .await
                    .ok()
            })
            .await;
            let mut revoke = redis::cmd("ACL");
            revoke
                .arg("SETUSER")
                .arg(iam_username)
                .arg("on")
                .arg("allkeys")
                .arg("+@all")
                .arg("resetpass")
                .arg(">not-the-iam-token");
            admin_conn
                .send_packed_command(&revoke)
                .await
                .expect("ACL SETUSER should succeed");

            client
                .refresh_iam_token()
                .await
                .expect("refresh_iam_token should succeed with IAM configured");

            // The borrow reconcile's AUTH is now rejected, so the command must fail.
            let mut whoami = redis::cmd("ACL").arg("WHOAMI").to_owned();
            let err = client
                .clone()
                .send_command(&mut whoami, None)
                .await
                .expect_err("a rejected borrow re-auth must make the command fail");
            assert_eq!(
                err.kind(),
                redis::ErrorKind::AuthenticationFailed,
                "a failed re-auth must be identifiable by the caller, got: {err:?}"
            );
        });
    }

    /// The `cluster_scan` dispatch path also runs the borrow reconcile
    /// (`cluster_scan` calls `reconcile_iam_before_dispatch` before dispatching),
    /// so a pool-managed IAM client must re-AUTH on a `cluster_scan` after a
    /// rotation rather than scan on a stale-auth connection. Runs against a real
    /// local cluster (3 shards) to exercise the AllNodes routing and the cluster
    /// `cluster_scan` entry point that the standalone `send_command` tests above
    /// do not reach.
    ///
    /// A-B: neutralize the `is_pool_managed` gate in `reconcile_iam_before_dispatch`
    /// and the post-rotation AUTH count stays 0 (the scan runs stale).
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    fn test_pool_borrow_cluster_scan_reauthenticates_after_rotation() {
        use redis::{ClusterScanArgs, ScanStateRC};

        block_on_all(async {
            setup_test_credentials();

            let iam_username = "iamuser";
            // IAM auth requires TLS, so stand up a TLS cluster. The request uses
            // InsecureTls (skip verification) so no CA has to be threaded through.
            let tempdir = tempfile::tempdir().expect("Failed to create temp dir");
            let tls_paths = build_tls_file_paths(&tempdir);
            let cluster =
                crate::utilities::cluster::RedisCluster::new_with_tls(3, 0, Some(tls_paths));
            let addresses = cluster.get_server_addresses();

            // Grant the `nopass` IAM user on every node (mirrors the standalone
            // `setup_iam_local_server`; `nopass` lets a valid-looking token AUTH
            // without real AWS).
            for addr in &addresses {
                let (host, port) = match addr {
                    redis::ConnectionAddr::TcpTls { host, port, .. } => (host.clone(), *port),
                    other => panic!("Expected a TLS cluster node address, got: {other:?}"),
                };
                let admin = redis::Client::open(redis::ConnectionInfo {
                    addr: redis::ConnectionAddr::TcpTls {
                        host,
                        port,
                        insecure: true,
                        tls_params: None,
                    },
                    redis: RedisConnectionInfo::default(),
                })
                .unwrap();
                let conn = retry(|| async {
                    admin
                        .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                        .await
                        .ok()
                })
                .await;
                let mut acl = redis::cmd("ACL");
                acl.arg("SETUSER")
                    .arg(iam_username)
                    .arg("on")
                    .arg("allkeys")
                    .arg("+@all")
                    .arg("nopass");
                conn.send_packed_command(&acl)
                    .await
                    .expect("ACL SETUSER should succeed on each cluster node");
            }

            // Build a cluster-mode, pool-managed IAM client against the cluster.
            let proto_request = {
                use ::protobuf::MessageField;
                use glide_core::connection_request as protobuf;
                use protobuf::{
                    AuthenticationInfo as ProtoAuthInfo,
                    ConnectionRequest as ProtoConnectionRequest, IamCredentials, NodeAddress,
                    ServiceType as ProtoServiceType, TlsMode,
                };
                let mut req = ProtoConnectionRequest::new();
                for addr in &addresses {
                    if let redis::ConnectionAddr::TcpTls { host, port, .. } = addr {
                        req.addresses.push(NodeAddress {
                            host: host.clone().into(),
                            port: (*port as u32),
                            ..Default::default()
                        });
                    }
                }
                req.tls_mode = TlsMode::InsecureTls.into();
                req.cluster_mode_enabled = true;
                req.request_timeout = 10000;
                let mut iam = IamCredentials::new();
                iam.cluster_name = "test-scope-iam-cluster".into();
                iam.region = "us-east-1".into();
                iam.service_type = ProtoServiceType::ELASTICACHE.into();
                let mut auth = ProtoAuthInfo::new();
                auth.username = iam_username.into();
                auth.iam_credentials = MessageField(Some(Box::new(iam)));
                req.authentication_info = MessageField(Some(Box::new(auth)));
                req
            };

            let mut client = Client::new(proto_request.into(), None)
                .await
                .expect("cluster IAM client should connect");
            client.mark_pool_managed();

            // Counts cmdstat_auth:calls summed across all nodes via the client's
            // own AllNodes routing.
            async fn cluster_auth_calls(client: &mut Client) -> u64 {
                use redis::cluster_routing::{
                    MultipleNodeRoutingInfo, ResponsePolicy, RoutingInfo,
                };
                let mut info = redis::cmd("INFO");
                info.arg("commandstats");
                let routing = Some(RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllNodes,
                    None::<ResponsePolicy>,
                )));
                let res = client
                    .send_command(&mut info, routing)
                    .await
                    .expect("INFO commandstats should succeed");
                let mut total = 0u64;
                let mut collect = |s: &str| {
                    for line in s.lines() {
                        if let Some(rest) = line.strip_prefix("cmdstat_auth:") {
                            for f in rest.split(',') {
                                if let Some(c) = f.strip_prefix("calls=") {
                                    total += c.parse::<u64>().unwrap_or(0);
                                }
                            }
                        }
                    }
                };
                match res {
                    Value::Map(m) => {
                        for (_, v) in m {
                            if let Ok(s) = redis::from_owned_redis_value::<String>(v) {
                                collect(&s);
                            }
                        }
                    }
                    Value::Array(a) => {
                        for v in a {
                            if let Ok(s) = redis::from_owned_redis_value::<String>(v) {
                                collect(&s);
                            }
                        }
                    }
                    other => {
                        if let Ok(s) = redis::from_owned_redis_value::<String>(other) {
                            collect(&s);
                        }
                    }
                }
                total
            }

            // Prime the connections (initial AUTH) with a first scan.
            let scan_state = ScanStateRC::new();
            client
                .cluster_scan(&scan_state, ClusterScanArgs::default())
                .await
                .expect("initial cluster_scan should succeed");

            let auth_before = cluster_auth_calls(&mut client).await;

            // One rotation makes the borrowed client's generation stale.
            client
                .refresh_iam_token()
                .await
                .expect("refresh_iam_token should succeed with IAM configured");

            // The next cluster_scan runs the borrow reconcile before dispatching,
            // re-AUTHing the connections (AllNodes -> one AUTH per node).
            let scan_state = ScanStateRC::new();
            client
                .cluster_scan(&scan_state, ClusterScanArgs::default())
                .await
                .expect("cluster_scan after rotation should succeed");

            let auth_after = cluster_auth_calls(&mut client).await;
            assert!(
                auth_after > auth_before,
                "a cluster_scan after rotation must trigger the borrow re-AUTH \
                 (before={auth_before}, after={auth_after}); if equal, the \
                 cluster_scan path did not run the reconcile"
            );
        });
    }

    /// Regression test for #7301, on a real 3-shard cluster (so AllNodes routing
    /// spans multiple primaries):
    ///
    /// 1. (all versions) A MULTI opened on `AllNodes` must be cleared on every node
    ///    on release: re-acquire and assert `PING` to each primary returns `PONG`
    ///    (an open MULTI replies `QUEUED`). Fails deterministically on the pre-fix
    ///    single-node DISCARD, which leaves ≥2 of 3 primaries dirty. Releasing that
    ///    no-MULTI borrow must also re-idle despite every node's "DISCARD without
    ///    MULTI".
    /// 2. (all versions) A MULTI opened on a SINGLE primary must still re-idle: the
    ///    release DISCARD fans out to `AllNodes`, so the owner answers `+OK` while
    ///    the siblings answer "DISCARD without MULTI" and the aggregate is `Err` —
    ///    which must be tolerated, not read as a reset failure that discards the
    ///    connection. Exercises the classify-by-message branch on a live cluster.
    ///    Then (2b) `CLIENT REPLY OFF` and (2c) a MULTI whose DISCARD the holder
    ///    denies must be discarded, while (2d) a clean borrow and (2e) a WATCH
    ///    borrow must be reused with an unused primary paused, the WATCH cleared.
    /// 3. (Valkey 9.0+ multi-db clusters) A borrow that `SELECT`ed another db must
    ///    be restored to the configured db on release — guards against the wrong
    ///    fix of skipping `SELECT` by topology, which would leak db 7.
    #[cfg(feature = "proto")]
    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_cluster_pool_release_returns_clean_connection_to_idle() {
        use glide_core::pool::{ClientPool, PoolConfig, PoolMutex, release_client_async};
        use protobuf::Message as _;
        use std::sync::Arc;
        use std::time::Duration;

        block_on_all(async {
            // Dedicated 3-shard cluster: a known N≥2 so the AllNodes-vs-one-node
            // DISCARD difference is deterministic (not dependent on shared-cluster
            // size or which node Random happened to pick).
            let cluster =
                crate::utilities::cluster::RedisCluster::new(false, &None, Some(3), Some(0));
            let addresses = cluster.get_server_addresses();
            let configuration = TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                request_timeout: Some(10_000),
                ..Default::default()
            };
            let connection_request = create_connection_request(&addresses, &configuration);
            let request_bytes = connection_request
                .write_to_bytes()
                .expect("serialize cluster connection request");

            // configured db 0 — the same bytes the client connects with, exactly
            // as every binding derives PoolConfig.configured_database_id.
            let pool_config = PoolConfig {
                max_size: 4,
                min_idle: 0,
                idle_timeout: Duration::from_secs(300),
                request_timeout: Duration::from_secs(10),
                test_on_borrow: false,
                connection_request: request_bytes.clone(),
                is_async: true,
                configured_database_id: 0,
                abandon_timeout: Duration::ZERO,
            };
            let pool_arc = Arc::new(PoolMutex::new(
                ClientPool::new(pool_config).expect("valid pool config"),
            ));

            // ── borrow helpers ──────────────────────────────────────────────
            let add_and_acquire = |pool_arc: &Arc<PoolMutex>, client: Client| {
                let mut pool = pool_arc.lock();
                let id = pool.add_client(client);
                assert_eq!(pool.try_acquire(), id as i64, "the fresh client is idle");
                id
            };
            // The pool lock is released before anything is awaited on the client.
            let borrowed = |pool_arc: &Arc<PoolMutex>, client_id: u64| -> Client {
                pool_arc
                    .lock()
                    .in_use
                    .get(&client_id)
                    .expect("borrowed entry")
                    .client
                    .clone()
            };

            let all_nodes = || RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None));

            // ── 1. open MULTI on every primary, release, require all clean ──
            let client = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            {
                let mut client = borrowed(&pool_arc, client_id);
                client
                    .send_command(&mut redis::cmd("MULTI"), Some(all_nodes()))
                    .await
                    .expect("MULTI on all primaries");
            }
            release_client_async(pool_arc.clone(), client_id).await;
            {
                let mut pool = pool_arc.lock();
                assert_eq!(
                    pool.idle_count(),
                    1,
                    "a clean cluster release must return the connection to idle, not discard it"
                );
                assert!(
                    pool.drain_discarded_ids().is_empty(),
                    "nothing should be discarded"
                );
                assert_eq!(
                    pool.try_acquire(),
                    client_id as i64,
                    "same connection reused"
                );
            }
            {
                let mut client = borrowed(&pool_arc, client_id);
                let reply = client
                    .send_command(&mut redis::cmd("PING"), Some(all_nodes()))
                    .await
                    .expect("PING all primaries on the reused connection");
                // Every per-node reply must be PONG. A primary that still had the
                // prior borrow's MULTI open would answer QUEUED.
                let nodes: Vec<Value> = match reply {
                    Value::Map(m) => m.into_iter().map(|(_, v)| v).collect(),
                    other => panic!("expected per-node map from AllNodes PING: {other:?}"),
                };
                assert!(
                    nodes.len() >= 2,
                    "need ≥2 primaries to distinguish AllNodes from single-node DISCARD"
                );
                for v in nodes {
                    assert_eq!(
                        v,
                        Value::SimpleString("PONG".into()),
                        "a primary still had MULTI open after release — DISCARD did not reach \
                         every node (got {v:?} instead of PONG)"
                    );
                }
            }
            release_client_async(pool_arc.clone(), client_id).await;
            {
                let mut pool = pool_arc.lock();
                assert_eq!(
                    pool.idle_count(),
                    1,
                    "a no-MULTI cluster release must re-idle"
                );
                assert!(pool.drain_discarded_ids().is_empty());
                // Keep it borrowed so section 2 starts from the same pool state.
                assert_eq!(pool.try_acquire(), client_id as i64);
            }

            // ── 2. MULTI open on a SINGLE primary: release must still re-idle ──
            // The production shape the AllNodes DISCARD aggregation must tolerate:
            // the owning node answers +OK, every other node answers "DISCARD
            // without MULTI", so the aggregate is Err even though the reset
            // succeeded. Section 1's all-nodes MULTI makes every DISCARD succeed
            // (aggregate Ok), so only this single-node case exercises the
            // classify-by-message branch on a live cluster.
            let client = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            let one_primary = {
                let key = format!("{{{}}}:pool7301multi", generate_random_string(8));
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                    get_slot(key.as_bytes()),
                    SlotAddr::Master,
                )))
            };
            {
                let mut client = borrowed(&pool_arc, client_id);
                client
                    .send_command(&mut redis::cmd("MULTI"), Some(one_primary.clone()))
                    .await
                    .expect("MULTI on a single primary");
            }
            release_client_async(pool_arc.clone(), client_id).await;
            {
                let mut pool = pool_arc.lock();
                assert_eq!(
                    pool.idle_count(),
                    1,
                    "a single-node-MULTI release must re-idle: the siblings' \
                     \"DISCARD without MULTI\" aggregate error must be tolerated, not \
                     treated as a reset failure"
                );
                assert!(
                    pool.drain_discarded_ids().is_empty(),
                    "nothing should be discarded"
                );
                assert_eq!(
                    pool.try_acquire(),
                    client_id as i64,
                    "same connection reused"
                );
            }
            {
                let mut client = borrowed(&pool_arc, client_id);
                let reply = client
                    .send_command(&mut redis::cmd("PING"), Some(all_nodes()))
                    .await
                    .expect("PING all primaries on the reused connection");
                let nodes: Vec<Value> = match reply {
                    Value::Map(m) => m.into_iter().map(|(_, v)| v).collect(),
                    other => panic!("expected per-node map from AllNodes PING: {other:?}"),
                };
                for v in nodes {
                    assert_eq!(
                        v,
                        Value::SimpleString("PONG".into()),
                        "the owning primary still had MULTI open after release \
                         (got {v:?} instead of PONG)"
                    );
                }
            }

            // ── 2b. a node left unable to reply must be discarded, not re-idled ──
            // Short timeout: CLIENT REPLY OFF itself times out.
            let short_timeout = create_connection_request(
                &addresses,
                &TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    request_timeout: Some(500),
                    ..Default::default()
                },
            );
            let client = Client::new(short_timeout.into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            {
                let mut client = borrowed(&pool_arc, client_id);
                let _ = client
                    .send_command(
                        redis::cmd("CLIENT").arg("REPLY").arg("OFF"),
                        Some(one_primary.clone()),
                    )
                    .await;
            }
            release_client_async(pool_arc.clone(), client_id).await;
            {
                let mut pool = pool_arc.lock();
                assert_eq!(
                    pool.drain_discarded_ids(),
                    vec![client_id],
                    "a CLIENT REPLY OFF node must fail the reset and be discarded"
                );
            }

            // ── 2c. a MULTI left open on one primary must be discarded ──
            // Only the holder denies DISCARD, so the release DISCARD gets NOPERM there
            // and "without MULTI" elsewhere, and the aggregate keeps whichever comes
            // first. A holder on each primary puts a sibling first at least once, which
            // only the post-DISCARD PING catches. A-B: re-idled without it.
            let mut admin = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster admin client");
            for slot in [0u16, 8000, 16000] {
                let user = format!("nodisc{slot}");
                let holder = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                    Route::new(slot, SlotAddr::Master),
                ));
                admin
                    .send_command(
                        redis::cmd("ACL")
                            .arg("SETUSER")
                            .arg(&user)
                            .arg("on")
                            .arg("nopass")
                            .arg("+@all"),
                        Some(all_nodes()),
                    )
                    .await
                    .expect("create the user on every node");
                admin
                    .send_command(
                        redis::cmd("ACL").arg("SETUSER").arg(&user).arg("-discard"),
                        Some(holder.clone()),
                    )
                    .await
                    .expect("deny DISCARD on the holder only");

                let as_user = create_connection_request(
                    &addresses,
                    &TestConfiguration {
                        cluster_mode: ClusterMode::Enabled,
                        request_timeout: Some(10_000),
                        connection_info: Some(redis::RedisConnectionInfo {
                            username: Some(user.clone()),
                            password: Some("unused".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
                let client = Client::new(as_user.into(), None)
                    .await
                    .expect("cluster client as the restricted user");
                let client_id = add_and_acquire(&pool_arc, client);
                {
                    let mut client = borrowed(&pool_arc, client_id);
                    client
                        .send_command(&mut redis::cmd("MULTI"), Some(holder.clone()))
                        .await
                        .expect("MULTI on the holder");
                    let denied = client
                        .send_command(&mut redis::cmd("DISCARD"), Some(holder.clone()))
                        .await;
                    assert_eq!(
                        denied.map_err(|e| e.kind()),
                        Err(redis::ErrorKind::PermissionDenied),
                        "slot {slot}: the holder must deny DISCARD"
                    );
                }
                release_client_async(pool_arc.clone(), client_id).await;
                let mut pool = pool_arc.lock();
                assert_eq!(
                    pool.drain_discarded_ids(),
                    vec![client_id],
                    "slot {slot}: a MULTI left open on the holder must be discarded"
                );
            }

            // ── 2d. a clean borrow must be reused while a primary it never used is
            // paused. A-B: discarded when release sent DISCARD/PING to every node ──
            let short_timeout = create_connection_request(
                &addresses,
                &TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    request_timeout: Some(500),
                    ..Default::default()
                },
            );
            let client = Client::new(short_timeout.into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            let paused = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                0,
                SlotAddr::Master,
            )));
            admin
                .send_command(
                    redis::cmd("CLIENT").arg("PAUSE").arg(2000),
                    Some(paused.clone()),
                )
                .await
                .expect("pause one primary");
            release_client_async(pool_arc.clone(), client_id).await;
            {
                let mut pool = pool_arc.lock();
                assert!(pool.drain_discarded_ids().is_empty(), "nothing to reset");
                // Re-borrow it so later sections start from the same pool state.
                assert_eq!(
                    pool.try_acquire(),
                    client_id as i64,
                    "the clean client must be re-idled"
                );
            }
            // Let the pause lapse before later sections use that primary.
            tokio::time::sleep(Duration::from_millis(2100)).await;

            // ── 2e. a WATCH borrow must be reused while a primary it never used is
            // paused, and its WATCH must still be cleared. A-B: discarded when the
            // release UNWATCH went to every primary ──
            // Cross-slot: two slots on one healthy primary and one on another, so
            // the release UNWATCH must reach both primaries, once each.
            let tag_in = |lo: u16, hi: u16, skip: Option<u16>| {
                (0..)
                    .map(|i| format!("{{w{i}}}"))
                    .find(|tag| {
                        let slot = get_slot(tag.as_bytes());
                        (lo..=hi).contains(&slot) && Some(slot) != skip
                    })
                    .expect("a hash tag in the slot range")
            };
            let shard3_a = tag_in(10_923, 16_383, None);
            let shard3_b = tag_in(10_923, 16_383, Some(get_slot(shard3_a.as_bytes())));
            let shard2 = tag_in(5_461, 10_922, None);
            let watched: Vec<String> = [&shard3_a, &shard3_b, &shard2]
                .iter()
                .map(|tag| format!("{tag}:watched"))
                .collect();
            let mut watch = redis::cmd("WATCH");
            for key in &watched {
                watch.arg(key);
            }
            borrowed(&pool_arc, client_id)
                .send_command(&mut watch, None)
                .await
                .expect("WATCH keys on two healthy primaries");
            admin
                .send_command(
                    redis::cmd("CLIENT").arg("PAUSE").arg(2000),
                    Some(paused.clone()),
                )
                .await
                .expect("pause another primary");
            release_client_async(pool_arc.clone(), client_id).await;
            {
                let mut pool = pool_arc.lock();
                assert!(
                    pool.drain_discarded_ids().is_empty(),
                    "a WATCH borrow is resettable"
                );
                assert_eq!(
                    pool.try_acquire(),
                    client_id as i64,
                    "the client must be re-idled"
                );
            }
            tokio::time::sleep(Duration::from_millis(2100)).await;
            let mut client = borrowed(&pool_arc, client_id);
            for tag in [&shard3_a, &shard2] {
                admin
                    .send_command(
                        redis::cmd("SET").arg(format!("{tag}:watched")).arg("x"),
                        None,
                    )
                    .await
                    .expect("touch a watched key from another connection");
                let primary = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                    Route::new(get_slot(tag.as_bytes()), SlotAddr::Master),
                ));
                client
                    .send_command(&mut redis::cmd("MULTI"), Some(primary.clone()))
                    .await
                    .expect("MULTI");
                client
                    .send_command(redis::cmd("SET").arg(format!("{tag}:other")).arg("v"), None)
                    .await
                    .expect("queue SET");
                let exec = client
                    .send_command(&mut redis::cmd("EXEC"), Some(primary))
                    .await
                    .expect("EXEC");
                assert_ne!(
                    exec,
                    Value::Nil,
                    "{tag}: the WATCH must be cleared on release"
                );
            }

            // ── 2f. a WATCH borrow released with its circuit breaker open must be
            // reused with the breaker still open: the targeted UNWATCH skips the
            // breaker. A-B: discarded when it went through the breaker ──
            let mut breaker_request = create_connection_request(
                &addresses,
                &TestConfiguration {
                    cluster_mode: ClusterMode::Enabled,
                    request_timeout: Some(500),
                    ..Default::default()
                },
            );
            breaker_request.client_circuit_breaker = protobuf::MessageField::some(
                glide_core::connection_request::ClientCircuitBreakerConfig {
                    window_size_ms: 60_000,
                    failure_rate_threshold: 0.5,
                    min_errors: 1,
                    open_timeout_ms: 60_000,
                    count_timeouts: true,
                    consecutive_successes: 1,
                    ..Default::default()
                },
            );
            let client = Client::new(breaker_request.into(), None)
                .await
                .expect("cluster client with a breaker");
            let breaker_id = add_and_acquire(&pool_arc, client);
            let mut client = borrowed(&pool_arc, breaker_id);
            client
                .send_command(redis::cmd("WATCH").arg(format!("{shard3_a}:watched")), None)
                .await
                .expect("WATCH on a healthy shard");
            // Trip the breaker with a timeout on another primary.
            admin
                .send_command(
                    redis::cmd("CLIENT").arg("PAUSE").arg(1000),
                    Some(paused.clone()),
                )
                .await
                .expect("pause another primary");
            let on_paused = format!("{}:k", tag_in(0, 5_460, None));
            let _ = client
                .send_command(redis::cmd("GET").arg(on_paused), None)
                .await;
            assert!(
                !client.is_circuit_breaker_healthy(),
                "the timeout trips the breaker"
            );
            release_client_async(pool_arc.clone(), breaker_id).await;
            {
                let mut pool = pool_arc.lock();
                assert!(
                    pool.drain_discarded_ids().is_empty(),
                    "the WATCH borrow is resettable"
                );
                assert_eq!(
                    pool.try_acquire(),
                    breaker_id as i64,
                    "the client must be re-idled"
                );
            }
            assert!(
                !client.is_circuit_breaker_healthy(),
                "its open breaker is kept"
            );
            tokio::time::sleep(Duration::from_millis(1100)).await;

            // ── 2g. a WATCH routed by address may be on a replica, which the release
            // UNWATCH can't reliably reach, so the client must be discarded. A-B:
            // re-idled when the replica-routed WATCH wasn't flagged ──
            let (host, port) = match &addresses[0] {
                redis::ConnectionAddr::Tcp(host, port) => (host.clone(), *port),
                other => panic!("tcp address expected: {other:?}"),
            };
            let by_address = || {
                Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                    host: host.clone(),
                    port,
                }))
            };
            let client = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            let _ = borrowed(&pool_arc, client_id)
                .send_command(redis::cmd("WATCH").arg("by-address"), by_address())
                .await;
            release_client_async(pool_arc.clone(), client_id).await;
            assert_eq!(
                pool_arc.lock().drain_discarded_ids(),
                vec![client_id],
                "a WATCH that may be on a replica must be discarded"
            );

            // Same for a batch's WATCH. A-B: re-idled when a batch WATCH was always
            // treated as any primary.
            let client = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            let mut watch_batch = redis::pipe();
            watch_batch.cmd("WATCH").arg("by-address");
            let _ = borrowed(&pool_arc, client_id)
                .send_pipeline(
                    &watch_batch,
                    by_address(),
                    false,
                    None,
                    redis::PipelineRetryStrategy::default(),
                )
                .await;
            release_client_async(pool_arc.clone(), client_id).await;
            assert_eq!(
                pool_arc.lock().drain_discarded_ids(),
                vec![client_id],
                "a batch WATCH that may be on a replica must be discarded"
            );

            // Same for a WATCH with its own route in a batch without a batch-level route.
            // A-B: re-idled when `send_pipeline` didn't pass the command's route to the
            // WATCH tracking, which then classified the WATCH from its key as a primary.
            let client = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            let mut routed_watch_batch = redis::pipe();
            routed_watch_batch.add_command_with_route(
                redis::cmd("WATCH").arg("by-address").to_owned(),
                SingleNodeRoutingInfo::ByAddress {
                    host: host.clone(),
                    port,
                },
            );
            let _ = borrowed(&pool_arc, client_id)
                .send_pipeline(
                    &routed_watch_batch,
                    None,
                    false,
                    None,
                    redis::PipelineRetryStrategy::default(),
                )
                .await;
            release_client_async(pool_arc.clone(), client_id).await;
            assert_eq!(
                pool_arc.lock().drain_discarded_ids(),
                vec![client_id],
                "a batch WATCH routed by its own route that may be on a replica must be discarded"
            );

            // A `Random`-routed batch goes to any node, replicas included (only a
            // single command is narrowed to a random primary). A-B: re-idled when
            // `Random` was classified as any primary for a batch too.
            let client = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            let client_id = add_and_acquire(&pool_arc, client);
            let _ = borrowed(&pool_arc, client_id)
                .send_pipeline(
                    &watch_batch,
                    Some(RoutingInfo::SingleNode(SingleNodeRoutingInfo::Random)),
                    false,
                    None,
                    redis::PipelineRetryStrategy::default(),
                )
                .await;
            release_client_async(pool_arc.clone(), client_id).await;
            assert_eq!(
                pool_arc.lock().drain_discarded_ids(),
                vec![client_id],
                "a Random-routed batch WATCH must be discarded"
            );

            // ── 3. db drift must be restored (Valkey 9.0+ multi-db cluster) ──
            let mut version_probe = Client::new(connection_request.clone().into(), None)
                .await
                .expect("cluster client creation");
            if utilities::version_greater_or_equal(&mut version_probe, "9.0.0").await {
                let client = Client::new(connection_request.into(), None)
                    .await
                    .expect("cluster client creation");
                let client_id = add_and_acquire(&pool_arc, client);
                // Drift to db 7 on a single primary (reachable in production via
                // customCommand), using a hash-tagged key's slot.
                let key = format!("{{{}}}:pool7301", generate_random_string(8));
                let route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                    Route::new(get_slot(key.as_bytes()), SlotAddr::Master),
                ));
                {
                    let mut client = borrowed(&pool_arc, client_id);
                    let mut select7 = redis::cmd("SELECT");
                    select7.arg("7");
                    client
                        .send_command(&mut select7, Some(route.clone()))
                        .await
                        .expect("SELECT 7 on a 9.0+ cluster");
                }
                release_client_async(pool_arc.clone(), client_id).await;
                {
                    let mut pool = pool_arc.lock();
                    assert_eq!(
                        pool.idle_count(),
                        1,
                        "drifted-db release must still re-idle"
                    );
                    assert_eq!(
                        pool.try_acquire(),
                        client_id as i64,
                        "same connection reused"
                    );
                }
                {
                    let mut client = borrowed(&pool_arc, client_id);
                    let mut info = redis::cmd("CLIENT");
                    info.arg("INFO");
                    let reply = client
                        .send_command(&mut info, Some(route))
                        .await
                        .expect("CLIENT INFO on the reused connection");
                    let info = match reply {
                        Value::BulkString(b) => String::from_utf8_lossy(&b).to_string(),
                        Value::VerbatimString { text, .. } => text,
                        other => panic!("unexpected CLIENT INFO reply: {other:?}"),
                    };
                    assert!(
                        info.contains("db=0"),
                        "release must restore the configured db 0 after a borrow drifted to \
                         db 7, not leak the drifted db to the next borrower: {info}"
                    );
                }
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_batch_select_is_recorded_before_error_conversion(#[values(false, true)] atomic: bool) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    ..Default::default()
                },
            )
            .await;
            let key = format!("str-key-{}", generate_random_string(8));
            let mut pipeline = redis::Pipeline::new();
            pipeline
                .cmd("SELECT")
                .arg(3)
                .cmd("SET")
                .arg(&key)
                .arg("hello")
                .cmd("LPUSH")
                .arg(&key)
                .arg("value");

            let result = if atomic {
                pipeline.atomic();
                test_basics
                    .client
                    .send_transaction(&pipeline, None, None, true)
                    .await
            } else {
                test_basics
                    .client
                    .send_pipeline(&pipeline, None, true, None, Default::default())
                    .await
            };
            let error = result.expect_err("LPUSH on a string must fail");
            assert!(
                error.to_string().contains("WRONGTYPE"),
                "expected a WRONGTYPE error, got: {error}"
            );
            assert_eq!(
                test_basics.client.current_database(),
                3,
                "the successful SELECT must be recorded before the later error is raised"
            );
        });
    }

    #[rstest]
    #[case::reset_then_select(&["RESET", "SELECT 3"], 3, "", "resp=2", false, false)]
    #[case::select_then_reset(&["SELECT 3", "RESET"], 0, "", "resp=2", false, false)]
    #[case::select_then_rejected_select(
        &["SELECT 3", "SELECT 999"],
        3, "before-batch", "resp=3", true, false
    )]
    #[case::reset_then_hello(
        &["RESET", "HELLO 3 SETNAME after-reset"],
        0, "after-reset", "resp=3", false, false
    )]
    #[case::client_setname(
        &["CLIENT SETNAME after-batch"],
        0, "after-batch", "resp=3", false, false
    )]
    #[case::rejected_client_setname(
        &["CLIENT SETNAME bad name"],
        0, "before-batch", "resp=3", true, false
    )]
    #[case::transaction_client_setname(
        &["CLIENT SETNAME after-batch"],
        0, "after-batch", "resp=3", false, true
    )]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_batch_connection_state_survives_reconnect(
        #[case] commands: &[&str],
        #[case] database: u32,
        #[case] name: &str,
        #[case] protocol: &str,
        #[case] rejected_command: bool,
        #[case] atomic: bool,
    ) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(
                false,
                TestConfiguration {
                    shared_server: true,
                    client_name: Some("before-batch".to_string()),
                    protocol: ProtocolVersion::RESP3,
                    ..Default::default()
                },
            )
            .await;
            // `CLIENT INFO` reports `resp=` from 7.0 on.
            let reports_protocol = version_greater_or_equal(&mut test_basics.client, "7.0.0").await;

            let mut pipeline = redis::Pipeline::new();
            for command in commands {
                if let Some(name) = command.strip_prefix("CLIENT SETNAME ") {
                    pipeline.cmd("CLIENT").arg("SETNAME").arg(name);
                    continue;
                }
                let mut args = command.split_ascii_whitespace();
                pipeline.cmd(args.next().expect("test command name"));
                for arg in args {
                    pipeline.arg(arg);
                }
            }
            let result = if atomic {
                pipeline.atomic();
                test_basics
                    .client
                    .send_transaction(&pipeline, None, None, !rejected_command)
                    .await
            } else {
                test_basics
                    .client
                    .send_pipeline(&pipeline, None, !rejected_command, None, Default::default())
                    .await
            }
            .expect("the batch should return its replies");
            if rejected_command {
                assert!(
                    matches!(result, Value::Array(values) if matches!(values.last(), Some(Value::ServerError(_)))),
                    "expected the final batch command to be rejected"
                );
            }
            assert_eq!(test_basics.client.current_database(), database);

            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            for expected in [
                Some(format!("db={database}")),
                Some(format!("name={name}")),
                reports_protocol.then(|| protocol.to_string()),
            ]
            .into_iter()
            .flatten()
            {
                assert!(
                    info.split_ascii_whitespace().any(|field| field == expected),
                    "expected {expected} after reconnect, got: {info}"
                );
            }
        });
    }

    #[rstest]
    #[serial_test::serial]
    #[timeout(SHORT_CLUSTER_TEST_TIMEOUT)]
    fn test_batch_auth_user_survives_reconnect(
        #[values(false, true)] use_hello: bool,
        #[values(false, true)] valid_password: bool,
    ) {
        block_on_all(async {
            let mut test_basics = setup_test_basics(false, Default::default()).await;
            let mut set_user = redis::cmd("ACL");
            set_user
                .arg("SETUSER")
                .arg("batch-user")
                .arg("on")
                .arg(">batch-password")
                .arg("~*")
                .arg("+@all");
            test_basics
                .client
                .send_command(&mut set_user, None)
                .await
                .expect("create the test ACL user");

            let mut pipeline = redis::Pipeline::new();
            if use_hello {
                pipeline.cmd("HELLO").arg(3).arg("AUTH");
            } else {
                pipeline.cmd("AUTH");
            }
            let password = if valid_password {
                "batch-password"
            } else {
                "wrong-password"
            };
            pipeline.arg("batch-user").arg(password);
            let result = test_basics
                .client
                .send_pipeline(&pipeline, None, false, None, Default::default())
                .await
                .expect("batch should return the authentication reply");
            let Value::Array(replies) = result else {
                panic!("expected a batch reply array");
            };
            assert_eq!(replies.len(), 1);
            assert_eq!(matches!(replies[0], Value::ServerError(_)), !valid_password);

            let info = reset_test_get_info_after_reconnect(&mut test_basics.client).await;
            let user = if valid_password {
                "user=batch-user"
            } else {
                "user=default"
            };
            assert!(
                info.split_ascii_whitespace().any(|field| field == user),
                "expected {user} after reconnect, got: {info}"
            );
        });
    }
}
