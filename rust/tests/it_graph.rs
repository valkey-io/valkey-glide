// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! FalkorDB graph queries (RESP2 + RESP3, standalone + cluster).
//!
//! Ignored by default: they need the FalkorDB servers that
//! `utils/start-falkordb-docker.sh` starts, not the ephemeral Valkey servers
//! the other suites boot:
//!
//! ```sh
//! IMAGE=falkordb/falkordb:6.4.0 utils/start-falkordb-docker.sh
//! source utils/.falkordb-endpoints.env
//! cd rust && cargo test --test it_graph -- --ignored
//! ```

use glide::{
    CustomCommand, GlideClient, GlideClientConfiguration, GlideClusterClient,
    GlideClusterClientConfiguration, GlideError, ProtocolVersion, ValkeyValue,
};
use glide::{GraphCommands, GraphQueryOptions, GraphValue};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

fn endpoints(variable: &str) -> Vec<(String, u16)> {
    let value = std::env::var(variable).unwrap_or_else(|_| {
        panic!("{variable} is not set: run utils/start-falkordb-docker.sh, then source its endpoints file")
    });
    value
        .split(',')
        .map(|e| {
            let (host, port) = e.rsplit_once(':').expect("host:port");
            (host.to_string(), port.parse().expect("port"))
        })
        .collect()
}

async fn standalone(protocol: ProtocolVersion) -> GlideClient {
    let (host, port) = endpoints("GRAPH_STANDALONE_ENDPOINTS").remove(0);
    let config = GlideClientConfiguration::with_address(&host, port)
        .protocol(protocol)
        .request_timeout(Duration::from_secs(5));
    GlideClient::connect(config).await.expect("connect")
}

async fn cluster(protocol: ProtocolVersion) -> GlideClusterClient {
    let (host, port) = endpoints("GRAPH_CLUSTER_ENDPOINTS").remove(0);
    let config = GlideClusterClientConfiguration::with_address(&host, port)
        .protocol(protocol)
        .request_timeout(Duration::from_secs(5));
    GlideClusterClient::connect(config).await.expect("connect")
}

/// A graph name no other test uses: the tests of one behaviour run in
/// parallel on the same servers.
fn graph_name(test: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("rust-graph-{test}-{nanos}-{n}")
}

/// Deletes a graph a test created. The FalkorDB servers outlive the tests,
/// so each test removes its graphs.
async fn delete<C: CustomCommand>(client: &C, graph: impl AsRef<[u8]>) {
    client
        .custom_command(&[b"GRAPH.DELETE".as_slice(), graph.as_ref()])
        .await
        .unwrap();
}

/// Creates a graph with two `:P` nodes, `v: 1` and `v: 2`.
async fn two_nodes<C: GraphCommands>(client: &C, graph: &str) {
    client
        .graph_query(
            graph,
            "CREATE (:P {v: 1}), (:P {v: 2})",
            GraphQueryOptions::default(),
        )
        .await
        .unwrap();
}

/// One test per behaviour, run on standalone and cluster with RESP2 and
/// RESP3, as `common::matrix_test!` does. That macro can't be reused: it
/// starts ephemeral Valkey servers, and these tests need FalkorDB's.
macro_rules! graph_test {
    ($name:ident, $client:ident, $body:block) => {
        mod $name {
            use super::*;

            #[tokio::test]
            #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
            async fn standalone_resp2() {
                let $client = standalone(ProtocolVersion::RESP2).await;
                $body
            }

            #[tokio::test]
            #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
            async fn standalone_resp3() {
                let $client = standalone(ProtocolVersion::RESP3).await;
                $body
            }

            #[tokio::test]
            #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
            async fn cluster_resp2() {
                let $client = cluster(ProtocolVersion::RESP2).await;
                $body
            }

            #[tokio::test]
            #[ignore = "needs FalkorDB servers: run utils/start-falkordb-docker.sh, then source its endpoints file"]
            async fn cluster_resp3() {
                let $client = cluster(ProtocolVersion::RESP3).await;
                $body
            }
        }
    };
}

graph_test!(query_returns_values_and_statistics, client, {
    let graph = graph_name("values");
    let res = client
        .graph_query(
            graph.as_str(),
            "CREATE (:P {v: 1}), (:P {v: 2}) WITH 1 AS one \
             RETURN one, 'x' AS s, 0.5 AS d, true AS b, null AS z, [1, 'a'] AS l, {k: 2.5} AS m",
            GraphQueryOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(res.columns(), ["one", "s", "d", "b", "z", "l", "m"]);
    assert_eq!(res.len(), 1);
    assert_eq!(res.statistics().nodes_created(), 2);
    assert_eq!(res.statistics().properties_set(), 2);
    let row = res.rows().next().unwrap();
    assert_eq!(row.get::<i64>("one").unwrap(), 1);
    assert_eq!(row.get::<String>("s").unwrap(), "x");
    assert_eq!(row.get::<f64>("d").unwrap(), 0.5);
    assert!(row.get::<bool>("b").unwrap());
    assert_eq!(row.get::<Option<i64>>("z").unwrap(), None);
    assert_eq!(
        row.get::<Vec<GraphValue>>("l").unwrap(),
        [GraphValue::Integer(1), GraphValue::String("a".into())]
    );
    assert_eq!(
        row.get::<HashMap<String, f64>>("m").unwrap(),
        HashMap::from([("k".to_string(), 2.5)])
    );
    delete(&client, &graph).await;
});

graph_test!(ro_query_reads_the_graph, client, {
    let graph = graph_name("ro");
    two_nodes(&client, &graph).await;
    let res = client
        .graph_ro_query(
            graph.as_str(),
            "MATCH (p:P) RETURN p.v AS v ORDER BY v",
            GraphQueryOptions::default(),
        )
        .await
        .unwrap();
    let values: Vec<i64> = res.rows().map(|r| r.get("v").unwrap()).collect();
    assert_eq!(values, [1, 2]);
    delete(&client, &graph).await;
});

graph_test!(ro_query_passes_the_server_error_for_a_write, client, {
    // The graph exists, so the error is the read-only one, not "empty key".
    let graph = graph_name("ro-write");
    two_nodes(&client, &graph).await;
    let err = client
        .graph_ro_query(graph.as_str(), "CREATE ()", GraphQueryOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GlideError::Request(m) if m.contains("read-only")),
        "{err:?}"
    );
    delete(&client, &graph).await;
});

graph_test!(a_node_fails_with_its_cell_position, client, {
    // A node can't be decoded yet: core's error gives the cell's position
    // and says that the query ran.
    let graph = graph_name("node");
    two_nodes(&client, &graph).await;
    let err = client
        .graph_ro_query(
            graph.as_str(),
            "MATCH (p:P) RETURN p LIMIT 1",
            GraphQueryOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GlideError::Request(m)
            if m.contains("ran on the server") && m.contains("row 1, column 1") && m.contains("node")),
        "{err:?}"
    );
    delete(&client, &graph).await;
});

graph_test!(a_raw_custom_command_keeps_the_raw_reply, client, {
    // A raw custom command isn't a typed call: no --compact, a raw reply.
    let graph = graph_name("raw");
    two_nodes(&client, &graph).await;
    let raw = client
        .custom_command(&["GRAPH.RO_QUERY", graph.as_str(), "RETURN 1 AS one"])
        .await
        .unwrap();
    let ValkeyValue::Array(parts) = raw else {
        panic!("a raw array reply, got {raw:?}");
    };
    assert_eq!(
        parts[0],
        ValkeyValue::Array(vec![ValkeyValue::BulkString(b"one".to_vec().into())])
    );
    delete(&client, &graph).await;
});

graph_test!(binary_and_hash_tagged_graph_names_are_keys, client, {
    // Graph names are keys: a binary name and a hash-tagged name work, and an
    // empty result keeps its columns. No NUL byte: FalkorDB cuts a graph name
    // at its first NUL, so the graph would be stored under a shorter key.
    let graph = graph_name("names");
    let tagged = format!("{{{graph}}}-tagged");
    let mut binary = format!("{graph}-bin-").into_bytes();
    binary.extend_from_slice(&[0xff, 0xfe, 0x80]);
    for name in [tagged.into_bytes(), binary] {
        let res = client
            .graph_query(name.as_slice(), "CREATE (:T)", GraphQueryOptions::default())
            .await
            .unwrap();
        assert_eq!(res.statistics().nodes_created(), 1);
        let res = client
            .graph_ro_query(
                name.clone(),
                "MATCH (t:T) WHERE false RETURN t.x AS x",
                GraphQueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(res.columns(), ["x"]);
        assert!(res.is_empty());
        delete(&client, &name).await;
    }
});
