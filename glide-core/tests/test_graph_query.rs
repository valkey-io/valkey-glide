// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Typed graph queries: the shared reply fixtures, and the graph hook against
//! real FalkorDB servers.
//!
//! The fixture tests run everywhere. The server tests are ignored by default:
//! they need the servers that `utils/start-falkordb-docker.sh` starts:
//!
//! ```sh
//! IMAGE=falkordb/falkordb:6.4.0 utils/start-falkordb-docker.sh
//! source utils/.falkordb-endpoints.env
//! cd glide-core && cargo test --features proto --test test_graph_query -- --include-ignored
//! ```
//!
//! `graph_fixtures/query_plain_values.json` holds FalkorDB's compact replies,
//! the tagged form core returns the bindings, and the values every binding
//! must decode; `graph_fixtures/README.md` describes its format. After a
//! change to the tagged form, regenerate its `tagged` fields with
//! `GRAPH_FIXTURES_BLESS=1` and review the diff.

mod constants;
mod utilities;

use glide_core::graph::{
    GRAPH_REPLY_FORMAT_VERSION, GraphQuery, GraphQueryKind, GraphReply, GraphValue,
    decode_query_reply,
};
use redis::Value;
use serde_json::{Value as Json, json};

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/graph_fixtures/query_plain_values.json"
);

fn load_fixtures() -> Json {
    serde_json::from_str(&std::fs::read_to_string(FIXTURES).expect("read the fixtures"))
        .expect("the fixtures are JSON")
}

/// A `redis::Value` from the fixtures' typed JSON.
fn value_from_json(j: &Json) -> Value {
    let (kind, v) = j
        .as_object()
        .and_then(|o| o.iter().next())
        .unwrap_or_else(|| panic!("not a typed value: {j}"));
    match kind.as_str() {
        "nil" => Value::Nil,
        "int" => Value::Int(v.as_i64().expect("int")),
        "bulk" => Value::BulkString(v.as_str().expect("bulk").as_bytes().to_vec().into()),
        "simple" => Value::SimpleString(v.as_str().expect("simple").to_string()),
        // A non-finite double is a string: "inf", "-inf" or "nan".
        "double" => Value::Double(match v.as_str() {
            Some(text) => text.parse().expect("inf, -inf or nan"),
            None => v.as_f64().expect("double"),
        }),
        "bool" => Value::Boolean(v.as_bool().expect("bool")),
        "array" => Value::Array(
            v.as_array()
                .expect("array")
                .iter()
                .map(value_from_json)
                .collect(),
        ),
        "map" => Value::Map(
            v.as_array()
                .expect("map")
                .iter()
                .map(|pair| {
                    let pair = pair.as_array().expect("[key, value]");
                    (value_from_json(&pair[0]), value_from_json(&pair[1]))
                })
                .collect(),
        ),
        other => panic!("unknown typed value kind {other}"),
    }
}

/// The fixtures' typed JSON for a `redis::Value`.
fn value_to_json(v: &Value) -> Json {
    match v {
        Value::Nil => json!({ "nil": null }),
        Value::Int(i) => json!({ "int": i }),
        Value::BulkString(b) => json!({ "bulk": String::from_utf8(b.to_vec()).expect("UTF-8") }),
        Value::SimpleString(s) => json!({ "simple": s }),
        Value::Double(d) => json!({ "double": double_json(*d) }),
        Value::Boolean(b) => json!({ "bool": b }),
        Value::Array(items) => {
            json!({ "array": items.iter().map(value_to_json).collect::<Vec<_>>() })
        }
        Value::Map(pairs) => json!({
            "map": pairs
                .iter()
                .map(|(k, v)| json!([value_to_json(k), value_to_json(v)]))
                .collect::<Vec<_>>()
        }),
        other => panic!("no typed JSON form for {other:?}"),
    }
}

/// `json` with every "-nan" string replaced by "nan". glibc prints the NaN that
/// x86-64 computes for 0.0/0.0 as "-nan" (its sign bit is set), and ARM's as
/// "nan"; the fixtures hold "nan". Both decode to NaN.
fn without_nan_sign(json: Json) -> Json {
    match json {
        Json::String(s) if s == "-nan" => json!("nan"),
        Json::Array(items) => items.into_iter().map(without_nan_sign).collect(),
        Json::Object(fields) => Json::Object(
            fields
                .into_iter()
                .map(|(k, v)| (k, without_nan_sign(v)))
                .collect(),
        ),
        other => other,
    }
}

/// A double as fixture JSON: a number, or "inf", "-inf" or "nan", which JSON
/// numbers can't hold.
fn double_json(d: f64) -> Json {
    if d.is_nan() {
        json!("nan")
    } else if d.is_infinite() {
        json!(if d > 0.0 { "inf" } else { "-inf" })
    } else {
        json!(d)
    }
}

/// A decoded value as the fixtures' `expected` JSON. Maps compare without
/// order here; the `tagged` comparison checks their order.
fn graph_to_json(v: &GraphValue) -> Json {
    match v {
        GraphValue::Null => Json::Null,
        GraphValue::String(s) => json!(std::str::from_utf8(s).expect("UTF-8")),
        GraphValue::Integer(i) => json!(i),
        GraphValue::Boolean(b) => json!(b),
        GraphValue::Double(d) if !d.is_finite() => json!({ "double": double_json(*d) }),
        GraphValue::Double(d) => json!(d),
        GraphValue::List(items) => Json::Array(items.iter().map(graph_to_json).collect()),
        GraphValue::Map(entries) => Json::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), graph_to_json(v)))
                .collect(),
        ),
        other => panic!("no expected form for {other:?}"),
    }
}

fn check_expected(name: &str, decoded: &GraphReply, expected: &Json) {
    assert_eq!(
        json!(decoded.columns()),
        expected["columns"],
        "{name}: columns"
    );
    let rows: Vec<Json> = decoded
        .rows()
        .iter()
        .map(|row| Json::Array(row.iter().map(graph_to_json).collect()))
        .collect();
    assert_eq!(Json::Array(rows), expected["rows"], "{name}: rows");
    // Each listed statistics key, through the tagged form's map.
    if let Some(stats) = expected.get("statistics") {
        let tagged = value_to_json(&decoded.clone().into_value());
        let map = tagged["array"][3]["map"]
            .as_array()
            .expect("statistics map");
        for (key, want) in stats.as_object().expect("statistics object") {
            let entry = map
                .iter()
                .find(|entry| entry[0] == json!({ "bulk": key }))
                .unwrap_or_else(|| panic!("{name}: no statistics key {key}"));
            let got = entry[1].as_object().and_then(|v| v.values().next());
            assert_eq!(got, Some(want), "{name}: statistics {key}");
        }
    }
}

/// The reply without its last element, the statistics, which change per call.
fn without_statistics(tagged_or_raw: &Json) -> Json {
    let mut parts = tagged_or_raw["array"].as_array().expect("array").clone();
    parts.pop();
    Json::Array(parts)
}

#[test]
fn fixtures_decode_to_their_expected_values_and_tagged_form() {
    let bless = std::env::var_os("GRAPH_FIXTURES_BLESS").is_some();
    let mut fixtures = load_fixtures();
    for case in fixtures["cases"].as_array_mut().expect("cases") {
        let name = case["name"].as_str().expect("name").to_string();
        let decoded = decode_query_reply(value_from_json(&case["server_reply"]))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        check_expected(&name, &decoded, &case["expected"]);
        let tagged = value_to_json(&decoded.into_value());
        if bless {
            case["tagged"] = tagged;
        } else {
            assert_eq!(
                tagged, case["tagged"],
                "{name}: tagged form; bless it if the change is intended"
            );
        }
    }
    if bless {
        // Through a temporary file and a rename, so a test reading the fixtures
        // meanwhile sees the old file or the new one, never a truncated one.
        let staged = format!("{FIXTURES}.tmp");
        std::fs::write(&staged, fixtures_text(&fixtures)).expect("write the fixtures");
        std::fs::rename(&staged, FIXTURES).expect("replace the fixtures");
    }
}

/// The fixtures file: one line per field of each case, so a diff shows which
/// value changed without a line per JSON token.
fn fixtures_text(fixtures: &Json) -> String {
    let compact = |v: &Json| serde_json::to_string(v).expect("serialize");
    let mut out = String::from("{\n");
    let top = fixtures.as_object().expect("an object");
    for (i, (key, value)) in top.iter().enumerate() {
        out += &format!("  {}: ", compact(&json!(key)));
        match value.as_array() {
            Some(items) => {
                out += "[\n";
                for (j, item) in items.iter().enumerate() {
                    out += "    {\n";
                    let fields = item.as_object().expect("a case object");
                    for (k, (name, field)) in fields.iter().enumerate() {
                        let comma = if k + 1 < fields.len() { "," } else { "" };
                        out += &format!(
                            "      {}: {}{comma}\n",
                            compact(&json!(name)),
                            compact(field)
                        );
                    }
                    out += if j + 1 < items.len() {
                        "    },\n"
                    } else {
                        "    }\n"
                    };
                }
                out += "  ]";
            }
            None => out += &compact(value),
        }
        out += if i + 1 < top.len() { ",\n" } else { "\n" };
    }
    out + "}\n"
}

#[test]
fn fixture_decode_errors_name_the_position_and_the_tag() {
    let fixtures = load_fixtures();
    for case in fixtures["decode_errors"].as_array().expect("decode_errors") {
        let name = case["name"].as_str().expect("name");
        let err = decode_query_reply(value_from_json(&case["server_reply"]))
            .expect_err(name)
            .to_string();
        for part in case["error"].as_array().expect("error parts") {
            let part = part.as_str().expect("text");
            assert!(err.contains(part), "{name}: {err:?} lacks {part:?}");
        }
    }
}

/// The fixtures describe this core's format version, and every case's tagged
/// form carries it. The bindings check `tagged_errors`; core only checks that
/// they are tagged replies.
#[test]
fn fixtures_match_this_format_version() {
    let fixtures = load_fixtures();
    assert_eq!(
        fixtures["format_version"],
        json!(GRAPH_REPLY_FORMAT_VERSION),
        "the fixtures' format_version"
    );
    for case in fixtures["cases"].as_array().expect("cases") {
        assert_eq!(
            case["tagged"]["array"][0],
            json!({ "int": GRAPH_REPLY_FORMAT_VERSION }),
            "{}",
            case["name"]
        );
    }
    for case in fixtures["tagged_errors"].as_array().expect("tagged_errors") {
        let Value::Array(parts) = value_from_json(&case["tagged"]) else {
            panic!("{}: tagged is an array", case["name"]);
        };
        assert_eq!(parts.len(), 4, "{}", case["name"]);
        assert!(case["error"].is_string(), "{}", case["name"]);
    }
}

#[cfg(test)]
mod graph_query {
    use super::utilities::*;
    use super::*;
    use glide_core::client::Client;
    use glide_core::connection_request::{ProtocolVersion, ReadFrom};
    use glide_core::request_type::RequestType;
    use redis::cluster_routing::{
        MultipleNodeRoutingInfo, Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr,
    };
    use redis::{Cmd, ConnectionAddr, ErrorKind, RedisResult};
    use rstest::rstest;
    use std::time::Duration;

    const TEST_TIMEOUT: Duration = Duration::from_secs(60);

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Servers {
        Standalone,
        Cluster,
    }

    fn addresses(servers: Servers) -> Vec<ConnectionAddr> {
        let variable = match servers {
            Servers::Standalone => "GRAPH_STANDALONE_ENDPOINTS",
            Servers::Cluster => "GRAPH_CLUSTER_ENDPOINTS",
        };
        let value = std::env::var(variable).unwrap_or_else(|_| {
            panic!("{variable} is not set: run utils/start-falkordb-docker.sh, then source its endpoints file")
        });
        value
            .split(',')
            .map(|endpoint| {
                let (host, port) = endpoint.rsplit_once(':').expect("host:port");
                ConnectionAddr::Tcp(host.to_string(), port.parse().expect("port"))
            })
            .collect()
    }

    async fn connect(servers: Servers, protocol: ProtocolVersion) -> Client {
        connect_with(servers, protocol, None, false).await
    }

    fn configuration(servers: Servers, protocol: ProtocolVersion) -> TestConfiguration {
        TestConfiguration {
            cluster_mode: if servers == Servers::Cluster {
                ClusterMode::Enabled
            } else {
                ClusterMode::Disabled
            },
            protocol,
            request_timeout: Some(5_000),
            ..Default::default()
        }
    }

    async fn connect_with(
        servers: Servers,
        protocol: ProtocolVersion,
        read_from: Option<ReadFrom>,
        read_only: bool,
    ) -> Client {
        let configuration = TestConfiguration {
            read_from,
            ..configuration(servers, protocol)
        };
        let mut request = create_connection_request(&addresses(servers), &configuration);
        if read_only {
            request.read_only = Some(true);
        }
        Client::new(request.try_into().unwrap(), None)
            .await
            .expect("connect to the FalkorDB test servers")
    }

    /// A typed call, built as the bindings build it: the request type's
    /// command plus the graph and the query.
    fn typed(request: RequestType, graph: &str, query: &str) -> Cmd {
        let mut cmd = request.get_command().expect("a graph request type");
        cmd.arg(graph).arg(query);
        cmd
    }

    fn raw(args: &[&str]) -> Cmd {
        let mut cmd = redis::cmd(args[0]);
        for arg in &args[1..] {
            cmd.arg(*arg);
        }
        cmd
    }

    async fn send(client: &mut Client, mut cmd: Cmd) -> RedisResult<Value> {
        client.send_command(&mut cmd, None).await
    }

    /// Sends a typed call of `request` on `graph`.
    async fn run(
        client: &mut Client,
        request: RequestType,
        graph: &str,
        query: &str,
    ) -> RedisResult<Value> {
        send(client, typed(request, graph, query)).await
    }

    /// `err` is the client's refusal of a typed call, made before sending it,
    /// because a raw `MULTI` is open. The error for a query the server queued
    /// also names the open `MULTI`; the title is what separates the two.
    #[track_caller]
    fn assert_refused_in_open_multi(err: &redis::RedisError) {
        assert_eq!(err.kind(), ErrorKind::ClientError, "{err}");
        let text = err.to_string();
        assert!(
            text.starts_with("Unsupported typed graph command")
                && text.contains("while a raw MULTI is open"),
            "{err}"
        );
    }

    /// The rows of a tagged reply.
    fn rows(reply: Value) -> Value {
        let Value::Array(mut parts) = reply else {
            panic!("a tagged reply, got {reply:?}");
        };
        parts.swap_remove(2)
    }

    /// The rows of a tagged reply holding the one integer `n`.
    fn one_integer(n: i64) -> Value {
        Value::Array(vec![Value::Array(vec![Value::Array(vec![
            Value::Int(3),
            Value::Int(n),
        ])])])
    }

    /// Creates `graph` with one `:A` node, and waits until a replica has it.
    async fn seed(client: &mut Client, graph: &str) {
        run(client, RequestType::GraphQuery, graph, "CREATE (:A)")
            .await
            .unwrap();
        let replicas = send(client, raw(&["WAIT", "1", "1000"])).await.unwrap();
        assert!(
            matches!(replicas, Value::Int(n) if n >= 1),
            "WAIT: {replicas:?}"
        );
    }

    const COUNT_A: &str = "MATCH (a:A) RETURN count(a)";

    fn graph_name(test: &str) -> String {
        format!("r1a-{test}-{}", generate_random_string(8))
    }

    async fn delete(client: &mut Client, graph: &str) {
        let _ = send(client, raw(&["GRAPH.DELETE", graph])).await;
    }

    /// Runs every fixture query, raw with `--compact` and typed, and checks the
    /// server still sends the fixture's reply and core still returns its tagged
    /// form (statistics aside, which change per call).
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_fixtures_match_the_server(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(servers, protocol).await;
            let graph = graph_name("fixtures");
            // GRAPH.RO_QUERY fails on a graph that doesn't exist yet.
            send(&mut client, raw(&["GRAPH.QUERY", &graph, "RETURN 1"]))
                .await
                .unwrap();
            for case in load_fixtures()["cases"].as_array().unwrap() {
                let name = case["name"].as_str().unwrap();
                let command = case["command"].as_str().unwrap();
                let query = case["query"].as_str().unwrap();

                let raw_reply = send(&mut client, raw(&[command, &graph, query, "--compact"]))
                    .await
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                let raw_json = without_nan_sign(value_to_json(&raw_reply));
                assert_eq!(
                    without_statistics(&raw_json),
                    without_statistics(&case["server_reply"]),
                    "{name}: the server's reply changed; recapture the fixture"
                );

                let request = match command {
                    "GRAPH.QUERY" => RequestType::GraphQuery,
                    "GRAPH.RO_QUERY" => RequestType::GraphRoQuery,
                    other => panic!("{name}: unexpected command {other}"),
                };
                let tagged = send(&mut client, typed(request, &graph, query))
                    .await
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(
                    without_statistics(&value_to_json(&tagged)),
                    without_statistics(&case["tagged"]),
                    "{name}: tagged form"
                );
            }
            delete(&mut client, &graph).await;
        });
    }

    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_send_graph_command_returns_the_decoded_reply(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(servers, protocol).await;
            let graph = graph_name("decoded");
            let query = GraphQuery::new(
                GraphQueryKind::Query,
                graph.as_str(),
                "CREATE (:P {v: 1}), (:P {v: 2}) WITH 1 AS one RETURN one, [0.5, 'x'] AS l",
            )
            .unwrap();
            let reply = client.send_graph_command(&query, None).await.unwrap();
            assert_eq!(reply.columns(), ["one", "l"]);
            assert_eq!(
                reply.rows(),
                vec![vec![
                    GraphValue::Integer(1),
                    GraphValue::List(vec![
                        GraphValue::Double(0.5),
                        GraphValue::String(bytes::Bytes::from_static(b"x"))
                    ]),
                ]]
            );
            assert_eq!(reply.statistics().nodes_created(), 2);
            assert_eq!(reply.statistics().properties_set(), 2);
            assert_eq!(reply.statistics().labels_added(), 1);

            // The same outcomes as the bindings' path: the server's own error,
            // and a reply that ran but can't be decoded yet.
            let write =
                GraphQuery::new(GraphQueryKind::RoQuery, graph.as_str(), "CREATE ()").unwrap();
            let err = client.send_graph_command(&write, None).await.unwrap_err();
            assert!(err.is_server_reply(), "{err}");
            assert!(err.to_string().contains("read-only"), "{err}");
            let node = GraphQuery::new(
                GraphQueryKind::Query,
                graph.as_str(),
                "CREATE (n:N) RETURN n",
            )
            .unwrap();
            let err = client.send_graph_command(&node, None).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::TypeError, "{err}");
            assert!(err.to_string().contains("ran on the server"), "{err}");
            delete(&mut client, &graph).await;
        });
    }

    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_raw_graph_query_keeps_its_raw_reply(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(servers, protocol).await;
            let graph = graph_name("raw");
            // Without --compact the server sends the verbose form: the header
            // holds plain column names and the cells plain values.
            let reply = send(
                &mut client,
                raw(&["GRAPH.QUERY", &graph, "RETURN 1 AS one, 'x' AS s"]),
            )
            .await
            .unwrap();
            let Value::Array(parts) = reply else {
                panic!("an array, got {reply:?}");
            };
            assert_eq!(parts.len(), 3, "{parts:?}");
            assert_eq!(
                parts[0],
                Value::Array(vec![
                    Value::BulkString(b"one".to_vec().into()),
                    Value::BulkString(b"s".to_vec().into()),
                ])
            );
            assert_eq!(
                parts[1],
                Value::Array(vec![Value::Array(vec![
                    Value::Int(1),
                    Value::BulkString(b"x".to_vec().into()),
                ])])
            );
            delete(&mut client, &graph).await;
        });
    }

    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_server_errors_fail_only_their_call(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(servers, protocol).await;
            let graph = graph_name("errors");
            // RO_QUERY on a graph that doesn't exist: the server's error.
            let err = run(&mut client, RequestType::GraphRoQuery, &graph, "RETURN 1")
                .await
                .unwrap_err();
            assert!(err.to_string().contains("empty key"), "{err}");

            // A run-time error is the whole reply.
            let err = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1/0")
                .await
                .unwrap_err();
            assert!(err.to_string().contains("by zero"), "{err}");

            // RO_QUERY rejects a write.
            let err = run(&mut client, RequestType::GraphRoQuery, &graph, "CREATE ()")
                .await
                .unwrap_err();
            assert!(err.to_string().contains("read-only"), "{err}");

            // A node can't be decoded before R2a: a decode error naming the
            // position and the tag, and saying the query ran. The write ran, and
            // the connection stays usable.
            let err = run(
                &mut client,
                RequestType::GraphQuery,
                &graph,
                "CREATE (n:N) RETURN n",
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::TypeError);
            assert!(err.to_string().contains("row 1, column 1"), "{err}");
            assert!(err.to_string().contains("node (tag 8)"), "{err}");
            assert!(err.to_string().contains("ran on the server"), "{err}");

            let reply = run(&mut client, RequestType::GraphRoQuery, &graph, "RETURN 1")
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(1));
            delete(&mut client, &graph).await;
        });
    }

    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_batch_with_a_typed_call_is_refused_before_sending(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
        #[values(false, true)] atomic: bool,
    ) {
        block_on_all(async {
            let mut client = connect(servers, protocol).await;
            let graph = graph_name("batch");
            let key = format!("{{{graph}}}-marker");

            let mut batch = if atomic {
                let mut p = redis::pipe();
                p.atomic();
                p
            } else {
                redis::pipe()
            };
            batch.cmd("SET").arg(&key).arg("sent");
            batch.add_command(typed(RequestType::GraphQuery, &graph, "RETURN 1"));
            let err = if atomic {
                client.send_transaction(&batch, None, None, true).await
            } else {
                client
                    .send_pipeline(&batch, None, true, None, Default::default())
                    .await
            }
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError);
            assert!(
                err.to_string().contains("can't be sent in a batch"),
                "{err}"
            );
            // Nothing was sent.
            assert_eq!(
                send(&mut client, raw(&["GET", &key])).await.unwrap(),
                Value::Nil
            );

            // Raw graph commands still batch, with raw replies.
            let mut batch = redis::pipe();
            batch
                .cmd("GRAPH.QUERY")
                .arg(&graph)
                .arg("RETURN 1")
                .arg("--compact");
            let reply = client
                .send_pipeline(&batch, None, true, None, Default::default())
                .await
                .unwrap();
            let Value::Array(replies) = reply else {
                panic!("an array");
            };
            assert_eq!(replies.len(), 1);
            // The raw compact reply, statistics aside: header [[1, "1"]] and
            // one row [[3, 1]].
            assert_eq!(
                without_statistics(&value_to_json(&replies[0])),
                json!([
                    { "array": [{ "array": [{ "int": 1 }, { "bulk": "1" }] }] },
                    { "array": [{ "array": [{ "array": [{ "int": 3 }, { "int": 1 }] }] }] }
                ])
            );
            delete(&mut client, &graph).await;
        });
    }

    fn node(addr: &ConnectionAddr) -> redis::Client {
        let ConnectionAddr::Tcp(host, port) = addr else {
            panic!("a TCP address");
        };
        redis::Client::open(format!("redis://{host}:{port}/")).unwrap()
    }

    /// Sends `args` straight to one node, over a connection of its own.
    fn send_to(addr: &ConnectionAddr, args: &[&str]) -> Value {
        let node = node(addr);
        let mut connection = node.get_connection(None).unwrap();
        raw(args).query(&mut connection).unwrap()
    }

    fn info_text(value: Value) -> String {
        match value {
            Value::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
            Value::VerbatimString { text, .. } => text,
            other => panic!("INFO: unexpected {other:?}"),
        }
    }

    /// `calls` plus `rejected_calls` of `command` on the primaries and on the
    /// replicas of `servers`.
    fn calls_by_role(servers: Servers, command: &str) -> (u64, u64) {
        let prefix = format!("cmdstat_{}:", command.to_ascii_lowercase());
        let (mut primary, mut replica) = (0, 0);
        for addr in addresses(servers) {
            let role = match send_to(&addr, &["ROLE"]) {
                Value::Array(parts) => info_text(parts.into_iter().next().unwrap()),
                other => panic!("ROLE: unexpected {other:?}"),
            };
            let stats = info_text(send_to(&addr, &["INFO", "commandstats"]));
            let count: u64 = stats
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with(&prefix))
                .map(|line| {
                    line[prefix.len()..]
                        .split(',')
                        .filter_map(|pair| {
                            let (name, value) = pair.split_once('=')?;
                            matches!(name, "calls" | "rejected_calls")
                                .then(|| value.parse::<u64>().unwrap())
                        })
                        .sum()
                })
                .unwrap_or(0);
            if role == "master" {
                primary += count;
            } else {
                replica += count;
            }
        }
        (primary, replica)
    }

    fn reset_stats(servers: Servers) {
        for addr in addresses(servers) {
            send_to(&addr, &["CONFIG", "RESETSTAT"]);
        }
    }

    /// A typed RO_QUERY follows the read-from setting, as a raw one does: the
    /// routing table sees the same command name.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_typed_ro_query_follows_read_from(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut writer = connect(servers, protocol).await;
            let graph = graph_name("read-from");
            seed(&mut writer, &graph).await;
            for (read_from, expected) in [(None, (5, 0)), (Some(ReadFrom::PreferReplica), (0, 5))] {
                let mut reader = connect_with(servers, protocol, read_from, false).await;
                reset_stats(servers);
                for _ in 0..5 {
                    run(&mut reader, RequestType::GraphRoQuery, &graph, COUNT_A)
                        .await
                        .unwrap();
                }
                assert_eq!(
                    calls_by_role(servers, "graph.RO_QUERY"),
                    expected,
                    "read_from {read_from:?}: (primary, replica) calls"
                );
                // A typed QUERY can write, so it stays on the primary.
                for _ in 0..5 {
                    run(&mut reader, RequestType::GraphQuery, &graph, COUNT_A)
                        .await
                        .unwrap();
                }
                assert_eq!(
                    calls_by_role(servers, "graph.QUERY"),
                    (5, 0),
                    "read_from {read_from:?}: GRAPH.QUERY (primary, replica) calls"
                );
            }
            delete(&mut writer, &graph).await;
        });
    }

    /// A read-only client accepts a typed RO_QUERY and rejects a typed QUERY
    /// before sending it, as for raw commands.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_typed_calls_on_a_read_only_client(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let servers = Servers::Standalone;
            let mut writer = connect(servers, protocol).await;
            let graph = graph_name("read-only");
            seed(&mut writer, &graph).await;

            let mut reader = connect_with(servers, protocol, None, true).await;
            run(&mut reader, RequestType::GraphRoQuery, &graph, COUNT_A)
                .await
                .unwrap();
            reset_stats(servers);
            let err = run(&mut reader, RequestType::GraphQuery, &graph, "CREATE (:A)")
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ReadOnly, "{err}");
            assert_eq!(calls_by_role(servers, "graph.QUERY"), (0, 0));
            delete(&mut writer, &graph).await;
        });
    }

    /// A typed call goes where its route says, like any command; a route to
    /// several nodes is refused before sending, since the nodes' replies would
    /// be merged into something that isn't a query reply. The client reads
    /// from replicas: otherwise its replica connections aren't `READONLY`, and
    /// a replica redirects the query to its primary, as for a raw command.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_typed_calls_follow_an_explicit_route(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let servers = Servers::Cluster;
            let mut client =
                connect_with(servers, protocol, Some(ReadFrom::PreferReplica), false).await;
            let graph = graph_name("route");
            seed(&mut client, &graph).await;

            let slot = redis::cluster_topology::get_slot(graph.as_bytes());
            let to_replica = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(
                Route::new(slot, SlotAddr::ReplicaRequired),
            ));
            reset_stats(servers);
            for _ in 0..3 {
                let mut cmd = typed(RequestType::GraphRoQuery, &graph, COUNT_A);
                let reply = client
                    .send_command(&mut cmd, Some(to_replica.clone()))
                    .await
                    .unwrap();
                assert_eq!(rows(reply), one_integer(1));
            }
            assert_eq!(calls_by_role(servers, "graph.RO_QUERY"), (0, 3));

            // `send_graph_command` follows its route too: to the primary, which
            // read-from alone wouldn't pick.
            let count = GraphQuery::new(GraphQueryKind::RoQuery, graph.as_str(), COUNT_A).unwrap();
            let primary = SingleNodeRoutingInfo::SpecificNode(Route::new(slot, SlotAddr::Master));
            reset_stats(servers);
            for _ in 0..3 {
                let reply = client
                    .send_graph_command(&count, Some(primary.clone()))
                    .await
                    .unwrap();
                assert_eq!(reply.rows(), [vec![GraphValue::Integer(1)]]);
            }
            assert_eq!(calls_by_role(servers, "graph.RO_QUERY"), (3, 0));

            for multi in [
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
                RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllNodes, None)),
            ] {
                let mut cmd = typed(RequestType::GraphRoQuery, &graph, "RETURN 1");
                let err = client
                    .send_command(&mut cmd, Some(multi.clone()))
                    .await
                    .unwrap_err();
                assert_eq!(err.kind(), ErrorKind::ClientError, "{multi:?}");
            }
            assert_eq!(
                calls_by_role(servers, "graph.RO_QUERY"),
                (3, 0),
                "none sent"
            );
            delete(&mut client, &graph).await;
        });
    }

    /// A typed call with the wrong arguments, or with a NUL byte in its graph
    /// name or query, fails with a `ClientError` and never reaches a server.
    /// FalkorDB cuts both at their first NUL, so `victim\0x` would otherwise
    /// run on, and here replace, graph `victim` (FalkorDB/FalkorDB#4138), and
    /// only the part of a query before its NUL would run.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_invalid_typed_calls_fail_before_sending(
        #[values(Servers::Standalone, Servers::Cluster)] servers: Servers,
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(servers, protocol).await;
            let victim = graph_name("victim");
            // `seed` waits for a replica, so the replicated write is counted
            // before the reset, not after it.
            seed(&mut client, &victim).await;
            reset_stats(servers);

            let with_args = |request: RequestType, args: &[&[u8]]| {
                let mut cmd = request.get_command().unwrap();
                for arg in args {
                    cmd.arg(*arg);
                }
                cmd
            };
            let nul_name = format!("{victim}\0x");
            for request in [RequestType::GraphQuery, RequestType::GraphRoQuery] {
                for cmd in [
                    with_args(request, &[victim.as_bytes()]),
                    with_args(request, &[victim.as_bytes(), b"RETURN 1", b"TIMEOUT"]),
                    with_args(request, &[nul_name.as_bytes(), b"MATCH (n) DELETE n"]),
                    with_args(
                        request,
                        &[victim.as_bytes(), b"RETURN 1\0 MATCH (n) DELETE n"],
                    ),
                ] {
                    let err = send(&mut client, cmd).await.unwrap_err();
                    assert_eq!(err.kind(), ErrorKind::ClientError, "{request:?}: {err}");
                }
            }
            assert_eq!(calls_by_role(servers, "graph.QUERY"), (0, 0));
            assert_eq!(calls_by_role(servers, "graph.RO_QUERY"), (0, 0));

            let reply = run(&mut client, RequestType::GraphRoQuery, &victim, COUNT_A)
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(1), "graph {victim} is untouched");
            delete(&mut client, &victim).await;
        });
    }

    /// A typed call can't be sent on a scoped connection, which skips the
    /// graph hook; nothing reaches the server. A raw `GRAPH.QUERY` still can.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_typed_call_is_refused_on_a_scoped_connection(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let servers = Servers::Standalone;
            let mut client = connect(servers, protocol).await;
            let mut connection = node(&addresses(servers)[0])
                .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
                .await
                .unwrap();
            let mut auth_generation = glide_core::client::AuthGeneration::NEVER;
            let graph = graph_name("scoped");
            reset_stats(servers);

            let err = client
                .send_command_on_connection(
                    &typed(RequestType::GraphQuery, &graph, "RETURN 1"),
                    &mut connection,
                    &mut auth_generation,
                    false,
                )
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError, "{err}");
            assert!(err.to_string().contains("scoped connection"), "{err}");
            assert_eq!(calls_by_role(servers, "graph.QUERY"), (0, 0));

            client
                .send_command_on_connection(
                    &raw(&["GRAPH.QUERY", &graph, "RETURN 1"]),
                    &mut connection,
                    &mut auth_generation,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(calls_by_role(servers, "graph.QUERY"), (1, 0));
            delete(&mut client, &graph).await;
        });
    }

    /// A raw `MULTI` the server rejects opens no transaction, so typed calls
    /// still work after it. A `MULTI` sent inside an open one is rejected too,
    /// but the first transaction stays open, and so does the refusal.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_rejected_multi_does_not_block_typed_calls(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(Servers::Standalone, protocol).await;
            let graph = graph_name("rejected-multi");
            let err = send(&mut client, raw(&["MULTI", "extra"]))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("wrong number of arguments"),
                "{err}"
            );
            let reply = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(1));

            assert_eq!(
                send(&mut client, raw(&["MULTI"])).await.unwrap(),
                Value::Okay
            );
            // Rejected ("not allowed inside a transaction"), with the first
            // transaction still open.
            send(&mut client, raw(&["MULTI"])).await.unwrap_err();
            let err = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap_err();
            assert_refused_in_open_multi(&err);
            assert_eq!(
                send(&mut client, raw(&["DISCARD"])).await.unwrap(),
                Value::Okay
            );
            delete(&mut client, &graph).await;
        });
    }

    /// A `MULTI` the server rejects leaves no transaction tracked, so every
    /// later command sees none, not only typed calls: a non-atomic read-only
    /// batch after it still follows read-from, where a tracked transaction
    /// would pin it to the primary.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_batch_after_a_rejected_multi_follows_read_from(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let servers = Servers::Standalone;
            let mut client =
                connect_with(servers, protocol, Some(ReadFrom::PreferReplica), false).await;
            send(&mut client, raw(&["MULTI", "extra"]))
                .await
                .unwrap_err();
            reset_stats(servers);
            let mut batch = redis::pipe();
            batch.cmd("GET").arg("rejected-multi-batch");
            client
                .send_pipeline(&batch, None, true, None, Default::default())
                .await
                .unwrap();
            assert_eq!(
                calls_by_role(servers, "GET"),
                (0, 1),
                "(primary, replica) GET calls"
            );
        });
    }

    /// The client's transaction tracking can miss an open transaction: here a
    /// `DISCARD` the server rejects clears it although the transaction stays
    /// open. The server then answers the typed call `QUEUED`, and the call
    /// fails with an error that says so, not as a reply that didn't decode.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_typed_call_queued_in_an_untracked_transaction_is_reported(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(Servers::Standalone, protocol).await;
            let graph = graph_name("queued");
            assert_eq!(
                send(&mut client, raw(&["MULTI"])).await.unwrap(),
                Value::Okay
            );
            send(&mut client, raw(&["DISCARD", "extra"]))
                .await
                .unwrap_err();
            let err = run(&mut client, RequestType::GraphQuery, &graph, "CREATE (:A)")
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError, "{err}");
            assert!(err.to_string().contains("queued the query"), "{err}");
            // The transaction was still open, and discarding it drops the query.
            assert_eq!(
                send(&mut client, raw(&["DISCARD"])).await.unwrap(),
                Value::Okay
            );
            let reply = run(&mut client, RequestType::GraphQuery, &graph, COUNT_A)
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(0));
            delete(&mut client, &graph).await;
        });
    }

    /// A standalone client sends a `MULTI` once whatever its routing says, so a
    /// rejected one routed to all nodes opens no transaction and leaves typed
    /// calls working.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_rejected_multi_routed_to_all_nodes_on_standalone_is_not_tracked(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(Servers::Standalone, protocol).await;
            let graph = graph_name("standalone-all-nodes-multi");
            let err = client
                .send_command(
                    &mut raw(&["MULTI", "extra"]),
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllNodes,
                        None,
                    ))),
                )
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("wrong number of arguments"),
                "{err}"
            );
            let reply = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(1));
            delete(&mut client, &graph).await;
        });
    }

    /// A `MULTI` sent to several nodes that comes back as an error keeps the
    /// transaction tracked: one node's error can hide another that accepted it.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_rejected_multi_node_multi_stays_tracked(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(Servers::Cluster, protocol).await;
            let graph = graph_name("multi-node");
            client
                .send_command(
                    &mut raw(&["MULTI", "extra"]),
                    Some(RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllNodes,
                        None,
                    ))),
                )
                .await
                .unwrap_err();
            let err = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap_err();
            assert_refused_in_open_multi(&err);
            // The server had none open; a DISCARD clears the tracking.
            send(&mut client, raw(&["DISCARD"])).await.unwrap_err();
            let reply = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(1));
            delete(&mut client, &graph).await;
        });
    }

    /// A typed call is refused while a raw `MULTI` is open: the server would
    /// only queue it, and `EXEC` would return its reply undecoded. Nothing is
    /// queued.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_typed_call_is_refused_inside_a_raw_multi(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let mut client = connect(Servers::Standalone, protocol).await;
            let graph = graph_name("multi");
            assert_eq!(
                send(&mut client, raw(&["MULTI"])).await.unwrap(),
                Value::Okay
            );
            let err = run(&mut client, RequestType::GraphQuery, &graph, "CREATE (:A)")
                .await
                .unwrap_err();
            assert_refused_in_open_multi(&err);
            assert_eq!(
                send(&mut client, raw(&["EXEC"])).await.unwrap(),
                Value::Array(vec![]),
                "nothing was queued"
            );
            // Once the transaction is closed, typed calls work again.
            let reply = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap();
            assert_eq!(rows(reply), one_integer(1));
            delete(&mut client, &graph).await;
        });
    }

    /// A typed call has the client's request timeout, like any command.
    #[rstest]
    #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_a_typed_call_times_out_like_any_command(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(async {
            let servers = Servers::Standalone;
            let configuration = TestConfiguration {
                request_timeout: Some(300),
                ..configuration(servers, protocol)
            };
            let request = create_connection_request(&addresses(servers), &configuration);
            let mut client = Client::new(request.try_into().unwrap(), None)
                .await
                .unwrap();
            let graph = graph_name("timeout");
            let primary = &addresses(servers)[0];
            send_to(primary, &["CLIENT", "PAUSE", "2000", "ALL"]);
            let err = run(&mut client, RequestType::GraphQuery, &graph, "RETURN 1")
                .await
                .unwrap_err();
            send_to(primary, &["CLIENT", "UNPAUSE"]);
            assert!(err.is_timeout(), "{err}");
            delete(&mut client, &graph).await;
        });
    }
}
