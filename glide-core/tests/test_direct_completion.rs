// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

mod constants;
mod utilities;

/// Direct completion (`ConnectionRequest::direct_completion`): commands sent from the calling
/// thread straight to their node's connection and completed on that connection's task.
#[cfg(test)]
mod direct_completion_tests {
    use std::time::{Duration, Instant};

    use crate::utilities::{cluster::RedisCluster, *};
    use glide_core::client::Client;
    use redis::cluster_routing::{
        MultipleNodeRoutingInfo, ResponsePolicy, RoutingInfo, SingleNodeRoutingInfo,
    };
    use redis::{Cmd, ConnectionAddr, RedisResult, Value};
    use rstest::rstest;

    const TEST_TIMEOUT: Duration = Duration::from_secs(120);

    async fn new_client(cluster: &RedisCluster, direct: bool, request_timeout_ms: u32) -> Client {
        let configuration = TestConfiguration {
            cluster_mode: ClusterMode::Enabled,
            request_timeout: Some(request_timeout_ms),
            ..Default::default()
        };
        let mut request =
            create_connection_request(&cluster.get_server_addresses(), &configuration);
        request.direct_completion = direct;
        Client::new(request.into(), None).await.unwrap()
    }

    fn cmd(args: &[&str]) -> Cmd {
        let mut c = redis::cmd(args[0]);
        for a in &args[1..] {
            c.arg(*a);
        }
        c
    }

    /// Sends `c` with `try_send_direct` and waits for its answer; `None` if it was declined.
    async fn direct(client: &Client, c: Cmd) -> Option<RedisResult<Value>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sent = client.try_send_direct(
            c,
            None,
            &tokio::runtime::Handle::current(),
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        );
        match sent {
            Ok(()) => Some(rx.await.expect("direct request answered")),
            Err(_) => None,
        }
    }

    async fn usual(client: &mut Client, args: &[&str]) -> RedisResult<Value> {
        client.send_command(&mut cmd(args), None).await
    }

    async fn on_node(client: &mut Client, addr: &(String, u16), args: &[&str]) -> Value {
        let route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
            host: addr.0.clone(),
            port: addr.1,
        });
        client
            .send_command(&mut cmd(args), Some(route))
            .await
            .unwrap()
    }

    fn text(v: &Value) -> Option<String> {
        redis::from_redis_value::<Option<String>>(v).unwrap()
    }

    /// Warms every node connection (the direct path takes only connections already in use).
    async fn warm(client: &mut Client) {
        for i in 0..200 {
            usual(client, &["SET", &format!("dc:warm:{i}"), "x"])
                .await
                .unwrap();
        }
    }

    /// The cluster's primaries (CLUSTER SETSLOT runs on primaries only).
    async fn primaries(client: &mut Client, cluster: &RedisCluster) -> Vec<(String, u16)> {
        let all: Vec<(String, u16)> = cluster
            .get_server_addresses()
            .into_iter()
            .map(|a| match a {
                ConnectionAddr::Tcp(h, p) => (h, p),
                ConnectionAddr::TcpTls { host, port, .. } => (host, port),
                other => panic!("unexpected address {other:?}"),
            })
            .collect();
        let mut out = Vec::new();
        for n in all {
            let role = on_node(client, &n, &["ROLE"]).await;
            let role = match role {
                Value::Array(items) => text(&items[0]),
                other => text(&other),
            };
            if role.as_deref() == Some("master") {
                out.push(n);
            }
        }
        out
    }

    /// The primary that owns `slot`, and its node id, from CLUSTER NODES on `addr`.
    async fn owner(client: &mut Client, addr: &(String, u16), slot: u16) -> (String, String) {
        let nodes = text(&on_node(client, addr, &["CLUSTER", "NODES"]).await).unwrap();
        for line in nodes.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            if !f[2].contains("master") {
                continue;
            }
            for range in &f[8..] {
                let (lo, hi) = match range.split_once('-') {
                    Some((a, b)) => (a.parse::<u16>(), b.parse::<u16>()),
                    None => (range.parse::<u16>(), range.parse::<u16>()),
                };
                if let (Ok(lo), Ok(hi)) = (lo, hi)
                    && (lo..=hi).contains(&slot)
                {
                    let hostport = f[1].split('@').next().unwrap().to_string();
                    return (f[0].to_string(), hostport);
                }
            }
        }
        panic!("no owner for slot {slot}");
    }

    async fn keyslot(client: &mut Client, key: &str) -> u16 {
        let v = usual(client, &["CLUSTER", "KEYSLOT", key]).await.unwrap();
        redis::from_redis_value::<u16>(&v).unwrap()
    }

    /// Moves the empty `slot` to another primary with the resharding steps (IMPORTING,
    /// MIGRATING, NODE), without telling the client, so its next command for the slot gets MOVED.
    async fn move_empty_slot(client: &mut Client, nodes: &[(String, u16)], slot: u16) {
        let (from_id, from_addr) = owner(client, &nodes[0], slot).await;
        let mut ids = Vec::new();
        for n in nodes {
            let id = text(&on_node(client, n, &["CLUSTER", "MYID"]).await).unwrap();
            ids.push((n.clone(), id));
        }
        let from = nodes
            .iter()
            .find(|n| format!("{}:{}", n.0, n.1) == from_addr)
            .unwrap()
            .clone();
        let (to, to_id) = ids.iter().find(|(_, id)| *id != from_id).unwrap().clone();
        let s = slot.to_string();
        on_node(
            client,
            &to,
            &["CLUSTER", "SETSLOT", &s, "IMPORTING", &from_id],
        )
        .await;
        on_node(
            client,
            &from,
            &["CLUSTER", "SETSLOT", &s, "MIGRATING", &to_id],
        )
        .await;
        on_node(client, &to, &["CLUSTER", "SETSLOT", &s, "NODE", &to_id]).await;
        on_node(client, &from, &["CLUSTER", "SETSLOT", &s, "NODE", &to_id]).await;
        for (n, _) in &ids {
            if *n != to && *n != from {
                on_node(client, n, &["CLUSTER", "SETSLOT", &s, "NODE", &to_id]).await;
            }
        }
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_replies_and_declines() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut off = new_client(&cluster, false, 1000).await;
            warm(&mut off).await;
            assert!(
                direct(&off, cmd(&["GET", "dc:k"])).await.is_none(),
                "off by default"
            );

            let mut client = new_client(&cluster, true, 1000).await;
            warm(&mut client).await;
            let r = direct(&client, cmd(&["SET", "dc:k", "v1"])).await.unwrap();
            assert_eq!(r.unwrap(), Value::Okay);
            let r = direct(&client, cmd(&["GET", "dc:k"]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(text(&r).as_deref(), Some("v1"));
            let r = direct(&client, cmd(&["GET", "dc:missing"]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(r, Value::Nil);
            let r = direct(&client, cmd(&["INCR", "dc:n"]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(r, Value::Int(1));
            // A server error reply is the command's error; the connection stays usable.
            direct(&client, cmd(&["LPUSH", "dc:l", "a"]))
                .await
                .unwrap()
                .unwrap();
            let e = direct(&client, cmd(&["GET", "dc:l"]))
                .await
                .unwrap()
                .unwrap_err();
            assert!(e.to_string().contains("WRONGTYPE"), "{e}");
            let r = direct(&client, cmd(&["GET", "dc:k"]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(text(&r).as_deref(), Some("v1"));
            // Commands that keep the usual path.
            for args in [
                &["BLPOP", "dc:l2", "0.01"][..],
                &["SELECT", "0"][..],
                &["MULTI"][..],
                &["SUBSCRIBE", "dc:ch"][..],
                &["PING"][..],
            ] {
                assert!(
                    direct(&client, cmd(args)).await.is_none(),
                    "{args:?} went direct"
                );
            }
        });
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_times_out_at_the_request_timeout() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 100).await;
            warm(&mut client).await;
            let all = RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                Some(ResponsePolicy::AllSucceeded),
            ));
            client
                .send_command(&mut cmd(&["CLIENT", "PAUSE", "500", "ALL"]), Some(all))
                .await
                .unwrap();
            let start = Instant::now();
            let e = direct(&client, cmd(&["GET", "dc:k"]))
                .await
                .unwrap()
                .unwrap_err();
            let elapsed = start.elapsed();
            assert!(e.is_timeout(), "{e}");
            assert!(
                elapsed >= Duration::from_millis(95) && elapsed < Duration::from_millis(400),
                "{elapsed:?}"
            );
            tokio::time::sleep(Duration::from_millis(600)).await;
            let r = direct(&client, cmd(&["SET", "dc:k", "v"])).await.unwrap();
            assert_eq!(r.unwrap(), Value::Okay);
        });
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_follows_moved() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 2000).await;
            warm(&mut client).await;
            let nodes = primaries(&mut client, &cluster).await;
            // Single command: the moved slot's command reaches the new owner.
            let key = "dc:moved:{a}";
            let slot = keyslot(&mut client, key).await;
            move_empty_slot(&mut client, &nodes, slot).await;
            let r = direct(&client, cmd(&["SET", key, "v"])).await.unwrap();
            assert_eq!(r.unwrap(), Value::Okay);
            let r = usual(&mut client, &["GET", key]).await.unwrap();
            assert_eq!(text(&r).as_deref(), Some("v"));

            // Multi-slot DEL with one part in a moved slot: only that part is sent again, so
            // the count is exact.
            let keys: Vec<String> = (0..6).map(|i| format!("dc:del:{{t{i}}}")).collect();
            for k in &keys {
                usual(&mut client, &["SET", k, "x"]).await.unwrap();
            }
            let moved_key = "dc:del:{moved}";
            let slot = keyslot(&mut client, moved_key).await;
            move_empty_slot(&mut client, &nodes, slot).await;
            let mut args = vec!["DEL"];
            args.extend(keys.iter().map(String::as_str));
            args.push(moved_key);
            let r = direct(&client, cmd(&args))
                .await
                .expect("multi-slot DEL goes direct");
            assert_eq!(r.unwrap(), Value::Int(keys.len() as i64));
            // MGET across slots, in key order, with a missing key.
            let mut args = vec!["MGET", "dc:moved:{a}", "dc:none:{z}"];
            args.extend(keys.iter().map(String::as_str));
            let r = direct(&client, cmd(&args)).await.unwrap().unwrap();
            let v = redis::from_redis_value::<Vec<Option<String>>>(&r).unwrap();
            assert_eq!(v[0].as_deref(), Some("v"));
            assert!(v[1..].iter().all(Option::is_none), "{v:?}");
        });
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_multi_slot_with_many_parts() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 5000).await;
            warm(&mut client).await;
            // 1000 keys over about 1000 slots: one part per slot, more parts than tokio's
            // cooperative budget allows a task to poll at once.
            let keys: Vec<String> = (0..1000).map(|i| format!("dc:many:{i}")).collect();
            let mut mset = vec!["MSET"];
            for k in &keys {
                mset.push(k);
                mset.push("v");
            }
            let r = direct(&client, cmd(&mset)).await.expect("MSET goes direct");
            assert_eq!(r.unwrap(), Value::Okay);
            let mut mget = vec!["MGET"];
            mget.extend(keys.iter().map(String::as_str));
            let r = direct(&client, cmd(&mget)).await.unwrap().unwrap();
            let v = redis::from_redis_value::<Vec<Option<String>>>(&r).unwrap();
            assert_eq!(v.len(), 1000);
            assert!(v.iter().all(|x| x.as_deref() == Some("v")));
            let mut del = vec!["DEL"];
            del.extend(keys.iter().map(String::as_str));
            let r = direct(&client, cmd(&del)).await.unwrap().unwrap();
            assert_eq!(r, Value::Int(1000));
        });
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_recovers_after_connections_are_killed() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 1000).await;
            let mut killer = new_client(&cluster, false, 1000).await;
            warm(&mut client).await;
            let all = RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                Some(ResponsePolicy::AllSucceeded),
            ));
            killer
                .send_command(
                    &mut cmd(&["CLIENT", "KILL", "TYPE", "normal", "SKIPME", "yes"]),
                    Some(all),
                )
                .await
                .unwrap();
            let start = Instant::now();
            let mut ok_after_kill = 0;
            while start.elapsed() < Duration::from_secs(10) && ok_after_kill < 100 {
                let r = match direct(&client, cmd(&["SET", "dc:after-kill", "x"])).await {
                    Some(r) => r,
                    None => usual(&mut client, &["SET", "dc:after-kill", "x"]).await,
                };
                // Commands in flight at the kill may fail (they may have reached the server, so
                // they are not re-sent); later ones must succeed.
                if r.is_ok() {
                    ok_after_kill += 1;
                } else {
                    ok_after_kill = 0;
                }
            }
            assert_eq!(ok_after_kill, 100, "the client did not recover");
        });
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_applies_unawaited_commands_in_order() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 5000).await;
            warm(&mut client).await;
            // 896 unawaited RPUSH over 8 keys from one thread (below the default in-flight limit of
            // 1000): far more than a connection's 50-slot channel holds, so the overflow queue is
            // exercised too.
            let keys: Vec<String> = (0..8).map(|i| format!("dc:order:{{k{i}}}")).collect();
            let mut answers = Vec::new();
            for i in 0..896usize {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let sent = client.try_send_direct(
                    cmd(&["RPUSH", &keys[i % 8], &i.to_string()]),
                    None,
                    &tokio::runtime::Handle::current(),
                    Box::new(move |r| {
                        let _ = tx.send(r);
                    }),
                );
                assert!(sent.is_ok(), "RPUSH {i} was declined");
                answers.push(rx);
            }
            for rx in answers {
                rx.await.unwrap().unwrap();
            }
            for (j, k) in keys.iter().enumerate() {
                let v = usual(&mut client, &["LRANGE", k, "0", "-1"]).await.unwrap();
                let v = redis::from_redis_value::<Vec<usize>>(&v).unwrap();
                let expected: Vec<usize> = (0..112).map(|n| j + 8 * n).collect();
                assert_eq!(v, expected, "order of {k}");
            }
        });
    }

    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_standalone() {
        block_on_all(async {
            let server = RedisServer::new(standalone_server_type(false));
            let addr = server.get_client_addr();
            wait_for_server_to_become_ready(&addr).await;
            let configuration = TestConfiguration {
                cluster_mode: ClusterMode::Disabled,
                request_timeout: Some(5000),
                ..Default::default()
            };
            let mut request = create_connection_request(&[addr], &configuration);
            request.direct_completion = true;
            let mut client = Client::new(request.into(), None).await.unwrap();
            usual(&mut client, &["SET", "dc:warm", "x"]).await.unwrap();
            let r = direct(&client, cmd(&["SET", "dc:k", "v1"]))
                .await
                .expect("goes direct");
            assert_eq!(r.unwrap(), Value::Okay);
            let r = direct(&client, cmd(&["GET", "dc:k"]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(text(&r).as_deref(), Some("v1"));
            direct(&client, cmd(&["LPUSH", "dc:l", "a"]))
                .await
                .unwrap()
                .unwrap();
            let e = direct(&client, cmd(&["GET", "dc:l"]))
                .await
                .unwrap()
                .unwrap_err();
            assert!(e.to_string().contains("WRONGTYPE"), "{e}");
            for args in [&["SELECT", "0"][..], &["BLPOP", "dc:x", "0.01"][..]] {
                assert!(
                    direct(&client, cmd(args)).await.is_none(),
                    "{args:?} went direct"
                );
            }
            // 896 unawaited RPUSH from one thread, applied in submission order.
            let mut answers = Vec::new();
            for i in 0..896usize {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let sent = client.try_send_direct(
                    cmd(&["RPUSH", "dc:order", &i.to_string()]),
                    None,
                    &tokio::runtime::Handle::current(),
                    Box::new(move |r| {
                        let _ = tx.send(r);
                    }),
                );
                assert!(sent.is_ok(), "RPUSH {i} was declined");
                answers.push(rx);
            }
            for rx in answers {
                rx.await.unwrap().unwrap();
            }
            let v = usual(&mut client, &["LRANGE", "dc:order", "0", "-1"])
                .await
                .unwrap();
            let v = redis::from_redis_value::<Vec<usize>>(&v).unwrap();
            assert_eq!(v, (0..896).collect::<Vec<_>>());
        });
    }
}
