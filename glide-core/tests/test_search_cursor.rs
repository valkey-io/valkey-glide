// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

#[cfg(test)]
mod search_cursor_tests {
    use crate::utilities::*;
    use futures::FutureExt;
    use glide_core::{client::Client, connection_request::ProtocolVersion};
    use redis::{ConnectionAddr, RedisResult, Value};
    use rstest::rstest;
    use std::panic::AssertUnwindSafe;

    const STANDALONE_ENDPOINT: &str = "MODULES_STANDALONE_ENDPOINT";
    const CLUSTER_ENDPOINTS: &str = "MODULES_CLUSTER_ENDPOINTS";

    fn endpoints(variable: &str) -> Vec<ConnectionAddr> {
        let raw = std::env::var(variable)
            .unwrap_or_else(|_| panic!("{variable} must name a server with valkey-search loaded"));
        raw.split(',')
            .map(|endpoint| {
                let (host, port) = endpoint
                    .rsplit_once(':')
                    .unwrap_or_else(|| panic!("{endpoint} is not host:port"));
                ConnectionAddr::Tcp(host.to_string(), port.parse().expect("port is a number"))
            })
            .collect()
    }

    async fn connect(variable: &str, cluster: bool, protocol: ProtocolVersion) -> Client {
        let configuration = TestConfiguration {
            cluster_mode: if cluster {
                ClusterMode::Enabled
            } else {
                ClusterMode::Disabled
            },
            protocol,
            ..Default::default()
        };
        let request = create_connection_request(&endpoints(variable), &configuration);
        Client::new(request.into(), None)
            .await
            .expect("client connects")
    }

    async fn run(client: &mut Client, args: &[&str]) -> RedisResult<Value> {
        let mut cmd = redis::cmd(args[0]);
        for arg in &args[1..] {
            cmd.arg(*arg);
        }
        client.send_command(&mut cmd, None).await
    }

    fn unwrap_page(reply: Value) -> (Vec<Value>, i64) {
        let Value::Array(mut top) = reply else {
            panic!("expected [page, cursor_id], got {reply:?}");
        };
        assert_eq!(top.len(), 2, "unexpected reply {top:?}");
        let Some(Value::Int(cursor_id)) = top.pop() else {
            panic!("the cursor id is missing from {top:?}");
        };
        let Some(Value::Array(page)) = top.pop() else {
            panic!("the page is missing from {top:?}");
        };
        (page, cursor_id)
    }

    async fn search_with_cursor_then_read(
        variable: &str,
        cluster: bool,
        protocol: ProtocolVersion,
    ) {
        let mut client = connect(variable, cluster, protocol).await;
        let tag = generate_random_string(8);
        let index = format!("{{{tag}}}idx");
        let prefix = format!("{{{tag}}}doc:");
        let keys: Vec<String> = (1..=3).map(|n| format!("{prefix}{n}")).collect();

        run(
            &mut client,
            &[
                "FT.CREATE",
                &index,
                "ON",
                "HASH",
                "PREFIX",
                "1",
                &prefix,
                "SCHEMA",
                "f",
                "TAG",
                "n",
                "NUMERIC",
            ],
        )
        .await
        .expect("index is created");

        let outcome = AssertUnwindSafe(read_every_page(&client, &index, &keys))
            .catch_unwind()
            .await;

        let _ = run(&mut client, &["FT.DROPINDEX", &index]).await;
        for key in &keys {
            let _ = run(&mut client, &["DEL", key]).await;
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    async fn read_every_page(client: &Client, index: &str, keys: &[String]) {
        let mut writer = client.clone();
        for (n, key) in keys.iter().enumerate() {
            run(
                &mut writer,
                &["HSET", key, "f", "a", "n", &(n + 1).to_string()],
            )
            .await
            .expect("document is stored");
        }

        retry(|| async {
            let mut searcher = client.clone();
            let reply = run(&mut searcher, &["FT.SEARCH", index, "*", "NOCONTENT"])
                .await
                .ok()?;
            let Value::Array(parts) = reply else {
                return None;
            };
            (parts.first() == Some(&Value::Int(3))).then_some(())
        })
        .await;

        let reply = run(
            &mut writer,
            &[
                "FT.SEARCH",
                index,
                "*",
                "SORTBY",
                "n",
                "WITHCURSOR",
                "COUNT",
                "2",
            ],
        )
        .await
        .expect("the cursor reply is converted");
        let (page, cursor_id) = unwrap_page(reply);
        assert_eq!(page.first(), Some(&Value::Int(3)));
        assert_ne!(
            cursor_id, 0,
            "a cursor must stay open for the remaining row"
        );
        let Some(Value::Map(rows)) = page.get(1) else {
            panic!("expected a map of rows, got {page:?}");
        };
        assert_eq!(rows.len(), 2);
        let Value::Map(fields) = &rows[0].1 else {
            panic!("expected a map of fields, got {:?}", rows[0].1);
        };
        assert_eq!(fields.len(), 2);

        let next = run(
            &mut writer,
            &["FT.CURSOR", "READ", index, &cursor_id.to_string()],
        )
        .await
        .expect("the cursor is readable");
        let (page, cursor_id) = unwrap_page(next);
        assert_eq!(cursor_id, 0, "the last page closes the cursor");
        assert_eq!(page.len(), 1);
        let Some(Value::Map(row)) = page.first() else {
            panic!("expected one row map, got {page:?}");
        };
        assert_eq!(
            row[0].0,
            Value::BulkString(keys[2].clone().into_bytes().into())
        );
    }

    #[rstest]
    #[ignore = "needs a standalone server with valkey-search loaded in MODULES_STANDALONE_ENDPOINT"]
    #[serial_test::serial]
    fn ft_search_withcursor_then_cursor_read_standalone(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(search_with_cursor_then_read(
            STANDALONE_ENDPOINT,
            false,
            protocol,
        ));
    }

    #[rstest]
    #[ignore = "needs a cluster with valkey-search loaded in MODULES_CLUSTER_ENDPOINTS"]
    #[serial_test::serial]
    fn ft_search_withcursor_then_cursor_read_cluster(
        #[values(ProtocolVersion::RESP2, ProtocolVersion::RESP3)] protocol: ProtocolVersion,
    ) {
        block_on_all(search_with_cursor_then_read(
            CLUSTER_ENDPOINTS,
            true,
            protocol,
        ));
    }
}
