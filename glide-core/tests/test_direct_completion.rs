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
        new_client_with(cluster, direct, configuration).await
    }

    async fn new_client_with(
        cluster: &RedisCluster,
        direct: bool,
        configuration: TestConfiguration,
    ) -> Client {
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

    /// Waits until every node answers PING again, so a `CLIENT PAUSE` sent to all nodes is over.
    async fn wait_for_pause_to_end(client: &mut Client) {
        let all = RoutingInfo::MultiNode((
            MultipleNodeRoutingInfo::AllNodes,
            Some(ResponsePolicy::AllSucceeded),
        ));
        let deadline = Instant::now() + Duration::from_secs(20);
        while client
            .send_command(&mut cmd(&["PING"]), Some(all.clone()))
            .await
            .is_err()
        {
            assert!(Instant::now() < deadline, "the pause did not end");
        }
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
    /// Returns the new owner.
    async fn move_empty_slot(
        client: &mut Client,
        nodes: &[(String, u16)],
        slot: u16,
    ) -> (String, u16) {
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
        to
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
            wait_for_pause_to_end(&mut client).await;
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
            // the count is exact. The moved key exists only on the new owner (written there
            // directly, so the client's slot map still names the old one): the count includes it
            // only if the redirected part reached the new owner.
            let keys: Vec<String> = (0..6).map(|i| format!("dc:del:{{t{i}}}")).collect();
            for k in &keys {
                usual(&mut client, &["SET", k, "x"]).await.unwrap();
            }
            let moved_key = "dc:del:{moved}";
            let slot = keyslot(&mut client, moved_key).await;
            let new_owner = move_empty_slot(&mut client, &nodes, slot).await;
            on_node(&mut client, &new_owner, &["SET", moved_key, "x"]).await;
            let mut args = vec!["DEL"];
            args.extend(keys.iter().map(String::as_str));
            args.push(moved_key);
            let r = direct(&client, cmd(&args))
                .await
                .expect("multi-slot DEL goes direct");
            assert_eq!(r.unwrap(), Value::Int(keys.len() as i64 + 1));
            let left = on_node(&mut client, &new_owner, &["EXISTS", moved_key]).await;
            assert_eq!(
                left,
                Value::Int(0),
                "the moved key is gone on its new owner"
            );
            // MGET across slots, in key order, with a missing key: the whole result.
            let mut args = vec!["MGET", "dc:moved:{a}", "dc:none:{z}"];
            args.extend(keys.iter().map(String::as_str));
            let r = direct(&client, cmd(&args)).await.unwrap().unwrap();
            let v = redis::from_redis_value::<Vec<Option<String>>>(&r).unwrap();
            let mut expected = vec![Some("v".to_string()), None];
            expected.extend(keys.iter().map(|_| None));
            assert_eq!(v, expected);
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
            let values: Vec<String> = (0..1000).map(|i| format!("v{i}")).collect();
            let mut mset = vec!["MSET"];
            for (k, v) in keys.iter().zip(&values) {
                mset.push(k);
                mset.push(v);
            }
            let r = direct(&client, cmd(&mset)).await.expect("MSET goes direct");
            assert_eq!(r.unwrap(), Value::Okay);
            // In key order, a missing key included.
            let mut mget = vec!["MGET"];
            mget.extend(keys.iter().map(String::as_str));
            mget.push("dc:many:missing");
            let r = direct(&client, cmd(&mget)).await.unwrap().unwrap();
            let v = redis::from_redis_value::<Vec<Option<String>>>(&r).unwrap();
            let mut expected: Vec<Option<String>> = values.iter().cloned().map(Some).collect();
            expected.push(None);
            assert_eq!(v, expected);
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

    // Serial with the watchdog tests: while they stop the global watchdog, a direct send takes
    // the usual path, and an ordering check would pass without the direct queue.
    #[rstest]
    #[serial_test::serial]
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

    /// Sends `c` with `try_send_direct` from a plain thread outside the runtime, as the Go and
    /// Java bindings do, and waits for its answer; `None` if it was declined.
    async fn direct_from_thread(client: &Client, c: Cmd) -> Option<RedisResult<Value>> {
        let client = client.clone();
        let handle = tokio::runtime::Handle::current();
        let (tx, rx) = tokio::sync::oneshot::channel();
        // `try_send_direct` never blocks, so joining the thread here is quick; the answer is
        // awaited, so the runtime keeps running the connection and hand-off tasks.
        let sent = std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            client
                .try_send_direct(
                    c,
                    None,
                    &handle,
                    Box::new(move |r| {
                        let _ = tx.send(r);
                    }),
                )
                .is_ok()
        })
        .join()
        .unwrap();
        if !sent {
            return None;
        }
        Some(
            tokio::time::timeout(Duration::from_secs(10), rx)
                .await
                .expect("answered in time")
                .expect("answered"),
        )
    }

    /// A connection that refuses every direct send (client-side cache) is not sent to directly,
    /// and a command from a thread outside the runtime still gets its reply: no part is failed
    /// as a transport error.
    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_from_a_plain_thread_with_a_client_side_cache() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let configuration = TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                request_timeout: Some(2000),
                client_side_cache: Some(glide_core::connection_request::ClientSideCache {
                    cache_id: "dc_plain_thread".to_string().into(),
                    max_cache_kb: 1024,
                    entry_ttl_ms: 60_000,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut client = new_client_with(&cluster, true, configuration).await;
            warm(&mut client).await;
            let keys: Vec<String> = (0..6).map(|i| format!("dc:thread:{{t{i}}}")).collect();
            for (i, k) in keys.iter().enumerate() {
                usual(&mut client, &["SET", k, &format!("v{i}")])
                    .await
                    .unwrap();
            }
            let mut args = vec!["MGET"];
            args.extend(keys.iter().map(String::as_str));
            let expected: Vec<Option<String>> = (0..6).map(|i| Some(format!("v{i}"))).collect();
            // The cached connections take no direct send: the command is either declined or
            // admitted and sent the usual way (cache-aware). Either way its reply is checked.
            let r = match direct_from_thread(&client, cmd(&args)).await {
                Some(r) => r.unwrap(),
                None => usual(&mut client, &args).await.unwrap(),
            };
            let v = redis::from_redis_value::<Vec<Option<String>>>(&r).unwrap();
            assert_eq!(v, expected);
            let mut args = vec!["DEL"];
            args.extend(keys.iter().map(String::as_str));
            let r = match direct_from_thread(&client, cmd(&args)).await {
                Some(r) => r.unwrap(),
                None => usual(&mut client, &args).await.unwrap(),
            };
            assert_eq!(r, Value::Int(6));
        });
    }

    /// A direct command that times out on a node that stalls but keeps its connection open
    /// releases its in-flight slot at the timeout, as the usual path does: with an in-flight
    /// limit of 1, a command to another node succeeds right after, before the stalled node
    /// answers.
    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_timeout_releases_the_inflight_slot() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let configuration = TestConfiguration {
                cluster_mode: ClusterMode::Enabled,
                request_timeout: Some(200),
                ..Default::default()
            };
            let mut request =
                create_connection_request(&cluster.get_server_addresses(), &configuration);
            request.direct_completion = true;
            request.inflight_requests_limit = 1;
            let mut client = Client::new(request.into(), None).await.unwrap();
            let mut admin = new_client(&cluster, false, 2000).await;
            warm(&mut client).await;
            let nodes = primaries(&mut admin, &cluster).await;
            // Two keys on different primaries.
            let mut picked: Vec<(String, (String, u16))> = Vec::new();
            for i in 0..200 {
                let k = format!("dc:slot:{{t{i}}}");
                let slot = keyslot(&mut admin, &k).await;
                let (_, addr) = owner(&mut admin, &nodes[0], slot).await;
                let node = nodes
                    .iter()
                    .find(|n| format!("{}:{}", n.0, n.1) == addr)
                    .unwrap()
                    .clone();
                if !picked.iter().any(|(_, n)| *n == node) {
                    picked.push((k, node));
                }
                if picked.len() == 2 {
                    break;
                }
            }
            let (stalled_key, stalled_node) = picked[0].clone();
            let healthy_key = picked[1].0.clone();
            usual(&mut client, &["SET", &healthy_key, "v"])
                .await
                .unwrap();
            on_node(
                &mut admin,
                &stalled_node,
                &["CLIENT", "PAUSE", "2000", "ALL"],
            )
            .await;
            let e = direct(&client, cmd(&["GET", &stalled_key]))
                .await
                .expect("goes direct")
                .unwrap_err();
            assert!(e.is_timeout(), "{e}");
            let start = Instant::now();
            let r = direct(&client, cmd(&["GET", &healthy_key]))
                .await
                .expect("the slot is free again: the command goes direct")
                .unwrap();
            assert_eq!(text(&r).as_deref(), Some("v"));
            assert!(
                start.elapsed() < Duration::from_millis(1000),
                "waited for the stalled node: {:?}",
                start.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(2100)).await;
        });
    }

    /// A multi-slot route whose policy answers at the first success is declined before any
    /// part is sent (the usual aggregation returns that success at once).
    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_declines_first_success_multi_slot_policies() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 2000).await;
            warm(&mut client).await;
            let c = cmd(&["MGET", "dc:policy:{a}", "dc:policy:{b}", "dc:policy:{c}"]);
            let Some(RoutingInfo::MultiNode((multi, policy))) = RoutingInfo::for_routable(&c)
            else {
                panic!("MGET across slots is multi-node");
            };
            assert!(matches!(multi, MultipleNodeRoutingInfo::MultiSlot(_)));
            // The built-in policy goes direct.
            let builtin = RoutingInfo::MultiNode((multi.clone(), policy));
            let (tx, rx) = tokio::sync::oneshot::channel();
            let sent = client.try_send_direct(
                c.clone(),
                Some(builtin),
                &tokio::runtime::Handle::current(),
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
            );
            assert!(sent.is_ok(), "the built-in MGET policy goes direct");
            rx.await.unwrap().unwrap();
            for early in [
                ResponsePolicy::OneSucceeded,
                ResponsePolicy::FirstSucceededNonEmptyOrAllEmpty,
            ] {
                let routing = RoutingInfo::MultiNode((multi.clone(), Some(early)));
                let sent = client.try_send_direct(
                    c.clone(),
                    Some(routing),
                    &tokio::runtime::Handle::current(),
                    Box::new(|_| {}),
                );
                assert!(sent.is_err(), "{early:?} went direct");
            }
        });
    }

    /// A payload that records when its memory is freed.
    struct TrackedPayload {
        data: Vec<u8>,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl AsRef<[u8]> for TrackedPayload {
        fn as_ref(&self) -> &[u8] {
            &self.data
        }
    }

    impl Drop for TrackedPayload {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A 32 KiB argument stored by reference (above `SHARED_ARG_INLINE_MAX`), and the flag its
    /// drop sets.
    fn tracked_payload() -> (bytes::Bytes, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let payload = bytes::Bytes::from_owner(TrackedPayload {
            data: vec![b'x'; 32 * 1024],
            dropped: dropped.clone(),
        });
        (payload, dropped)
    }

    /// Waits up to `limit` for `flag`; whether it was set.
    async fn set_within(flag: &std::sync::atomic::AtomicBool, limit: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < limit {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A written direct command that times out on a server that reads it but does not reply
    /// frees its payload at the timeout, not when the server replies: what the connection
    /// keeps for the late reply does not hold the command. Serial with the watchdog tests: while
    /// they stop the global watchdog, the command takes the usual path, and the payload check
    /// would pass without a direct completion.
    #[rstest]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_timed_out_write_frees_its_payload_standalone() {
        block_on_all(async {
            let server = RedisServer::new(standalone_server_type(false));
            let addr = server.get_client_addr();
            wait_for_server_to_become_ready(&addr).await;
            let configuration = TestConfiguration {
                cluster_mode: ClusterMode::Disabled,
                request_timeout: Some(200),
                ..Default::default()
            };
            let mut request =
                create_connection_request(std::slice::from_ref(&addr), &configuration);
            request.direct_completion = true;
            let mut client = Client::new(request.into(), None).await.unwrap();
            let admin_request = create_connection_request(
                &[addr],
                &TestConfiguration {
                    cluster_mode: ClusterMode::Disabled,
                    request_timeout: Some(2000),
                    ..Default::default()
                },
            );
            let mut admin = Client::new(admin_request.into(), None).await.unwrap();
            usual(&mut client, &["SET", "dc:warm", "x"]).await.unwrap();
            usual(&mut admin, &["CLIENT", "PAUSE", "3000", "ALL"])
                .await
                .unwrap();
            let paused_at = Instant::now();
            let (payload, dropped) = tracked_payload();
            let mut set = redis::cmd("SET");
            set.arg("dc:big").arg_shared(payload);
            let e = direct(&client, set)
                .await
                .expect("goes direct")
                .unwrap_err();
            assert!(e.is_timeout(), "{e}");
            assert!(
                set_within(&dropped, Duration::from_millis(1000)).await,
                "the payload is still held after the timeout"
            );
            assert!(
                paused_at.elapsed() < Duration::from_millis(2500),
                "freed only when the server replied: {:?}",
                paused_at.elapsed()
            );
            while usual(&mut admin, &["PING"]).await.is_err() {}
            tokio::time::sleep(Duration::from_millis(3100).saturating_sub(paused_at.elapsed()))
                .await;
        });
    }

    /// The same for a multi-slot command: once it times out on a paused node, neither the
    /// command nor the parts' state keeps its payload until that node replies. Serial with the
    /// watchdog tests, as the test above.
    #[rstest]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_timed_out_multi_slot_frees_its_payload() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 200).await;
            let mut admin = new_client(&cluster, false, 2000).await;
            warm(&mut client).await;
            let nodes = primaries(&mut admin, &cluster).await;
            let mut picked: Vec<(String, (String, u16))> = Vec::new();
            for i in 0..200 {
                let k = format!("dc:payload:{{t{i}}}");
                let slot = keyslot(&mut admin, &k).await;
                let (_, addr) = owner(&mut admin, &nodes[0], slot).await;
                let node = nodes
                    .iter()
                    .find(|n| format!("{}:{}", n.0, n.1) == addr)
                    .unwrap()
                    .clone();
                if !picked.iter().any(|(_, n)| *n == node) {
                    picked.push((k, node));
                }
                if picked.len() == 2 {
                    break;
                }
            }
            let (stalled_key, stalled_node) = picked[0].clone();
            let healthy_key = picked[1].0.clone();
            on_node(
                &mut admin,
                &stalled_node,
                &["CLIENT", "PAUSE", "3000", "ALL"],
            )
            .await;
            let paused_at = Instant::now();
            let (payload, dropped) = tracked_payload();
            let mut mset = redis::cmd("MSET");
            mset.arg(&stalled_key)
                .arg_shared(payload)
                .arg(&healthy_key)
                .arg("v");
            let e = direct(&client, mset)
                .await
                .expect("goes direct")
                .unwrap_err();
            assert!(e.is_timeout(), "{e}");
            assert!(
                set_within(&dropped, Duration::from_millis(1000)).await,
                "the payload is still held after the timeout"
            );
            assert!(
                paused_at.elapsed() < Duration::from_millis(2500),
                "freed only when the node replied: {:?}",
                paused_at.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(3100).saturating_sub(paused_at.elapsed()))
                .await;
            wait_for_pause_to_end(&mut admin).await;
        });
    }

    /// Installs a live global watchdog again however the test ends.
    struct ReviveWatchdog;

    impl Drop for ReviveWatchdog {
        fn drop(&mut self) {
            glide_core::timeout_watchdog::TimeoutWatchdog::restart_global_for_test();
        }
    }

    /// With the watchdog gone before or after a direct command registers, the command still
    /// times out at its deadline (a direct send has no receive timer on its connection).
    #[rstest]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_times_out_without_the_watchdog(
        #[values(false, true)] stop_after_register: bool,
    ) {
        block_on_all(async move {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 100).await;
            warm(&mut client).await;
            let all = RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                Some(ResponsePolicy::AllSucceeded),
            ));
            client
                .send_command(&mut cmd(&["CLIENT", "PAUSE", "2000", "ALL"]), Some(all))
                .await
                .unwrap();
            let revive = ReviveWatchdog;
            if !stop_after_register {
                glide_core::timeout_watchdog::TimeoutWatchdog::stop_global_for_test();
            }
            let start = Instant::now();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let sent = client.try_send_direct(
                cmd(&["GET", "dc:k"]),
                None,
                &tokio::runtime::Handle::current(),
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
            );
            assert!(sent.is_ok(), "declined");
            if stop_after_register {
                tokio::time::sleep(Duration::from_millis(20)).await;
                glide_core::timeout_watchdog::TimeoutWatchdog::stop_global_for_test();
            }
            let result = rx.await.expect("answered");
            let elapsed = start.elapsed();
            drop(revive);
            let e = result.expect_err("must time out while the servers are paused");
            assert!(e.is_timeout(), "{e}");
            assert!(elapsed >= Duration::from_millis(95), "{elapsed:?}");
            assert!(
                elapsed < Duration::from_millis(700),
                "not bounded: {elapsed:?}"
            );
            tokio::time::sleep(Duration::from_millis(2100)).await;
        });
    }

    /// A shard's final error answers a multi-slot command at once, as the usual aggregation
    /// does, without waiting for a shard that does not answer.
    #[rstest]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_multi_slot_returns_a_shard_error_at_once() {
        block_on_all(async {
            let cluster = RedisCluster::new(false, &None, None, None);
            let mut client = new_client(&cluster, true, 1500).await;
            warm(&mut client).await;
            let nodes = primaries(&mut client, &cluster).await;
            // One key per primary.
            let mut keys: Vec<(String, (String, u16))> = Vec::new();
            for i in 0..200 {
                let k = format!("dc:oom:{{t{i}}}");
                let slot = keyslot(&mut client, &k).await;
                let (_, addr) = owner(&mut client, &nodes[0], slot).await;
                let node = nodes
                    .iter()
                    .find(|n| format!("{}:{}", n.0, n.1) == addr)
                    .unwrap()
                    .clone();
                if !keys.iter().any(|(_, n)| *n == node) {
                    keys.push((k, node));
                }
                if keys.len() == nodes.len() {
                    break;
                }
            }
            assert!(keys.len() >= 2);
            let full = keys[0].1.clone();
            on_node(&mut client, &full, &["CONFIG", "SET", "maxmemory", "1"]).await;
            for (_, n) in &keys[1..] {
                on_node(&mut client, n, &["CLIENT", "PAUSE", "3000", "ALL"]).await;
            }
            let mut args = vec!["MSET"];
            for (k, _) in &keys {
                args.push(k);
                args.push("v");
            }
            let start = Instant::now();
            let r = direct(&client, cmd(&args)).await.expect("MSET goes direct");
            let elapsed = start.elapsed();
            on_node(&mut client, &full, &["CONFIG", "SET", "maxmemory", "0"]).await;
            let e = r.expect_err("the full node refuses the write");
            assert!(e.to_string().contains("OOM"), "{e}");
            assert!(elapsed < Duration::from_millis(1000), "waited: {elapsed:?}");
            tokio::time::sleep(Duration::from_millis(3100)).await;
        });
    }

    // Serial with the watchdog tests, as the cluster ordering test above.
    #[rstest]
    #[serial_test::serial]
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

    /// A listener that accepts connections and never answers.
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

    /// While a client connects in the background (`connect_in_background`) it is a
    /// placeholder: `try_send_direct` declines the command, and the usual path fails it at once
    /// with the same error as with direct completion off.
    #[rstest]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_declines_while_connecting_in_background(
        #[values(false, true)] cluster: bool,
    ) {
        block_on_all(async {
            // The server never answers, so the first attempt lasts the whole 5 s connection
            // timeout and the client stays a placeholder while the commands run.
            let (port, _listener) = silent_listener().await;
            let configuration = TestConfiguration {
                cluster_mode: if cluster {
                    ClusterMode::Enabled
                } else {
                    ClusterMode::Disabled
                },
                request_timeout: Some(5000),
                ..Default::default()
            };
            let mut errors = Vec::new();
            for direct_on in [false, true] {
                let mut request = create_connection_request(
                    &[ConnectionAddr::Tcp("127.0.0.1".to_string(), port)],
                    &configuration,
                );
                request.connect_in_background = true;
                request.connection_timeout = 5_000;
                request.direct_completion = direct_on;
                let mut client = Client::new(request.into(), None)
                    .await
                    .expect("creation does not wait for the server");
                assert!(
                    direct(&client, cmd(&["GET", "dc:bg"])).await.is_none(),
                    "direct_completion={direct_on}: a placeholder went direct"
                );
                let started = Instant::now();
                let err = usual(&mut client, &["GET", "dc:bg"]).await.unwrap_err();
                assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "direct_completion={direct_on}: the command waited {:?}",
                    started.elapsed()
                );
                errors.push((
                    glide_core::errors::error_type(&err),
                    err.kind(),
                    err.to_string(),
                ));
            }
            assert_eq!(
                errors[0], errors[1],
                "the error depends on direct_completion"
            );
            assert!(errors[1].2.contains("Not connected yet"), "{:?}", errors[1]);
        });
    }

    /// Once the background connect succeeds, commands go direct again.
    #[rstest]
    #[serial_test::serial]
    #[timeout(TEST_TIMEOUT)]
    fn test_direct_completion_goes_direct_after_a_background_connect(
        #[values(false, true)] cluster: bool,
    ) {
        block_on_all(async {
            let (_cluster, _server, addresses) = if cluster {
                let c = RedisCluster::new(false, &None, None, None);
                let addresses = c.get_server_addresses();
                (Some(c), None, addresses)
            } else {
                let server = RedisServer::new(standalone_server_type(false));
                let addr = server.get_client_addr();
                wait_for_server_to_become_ready(&addr).await;
                (None, Some(server), vec![addr])
            };
            let configuration = TestConfiguration {
                cluster_mode: if cluster {
                    ClusterMode::Enabled
                } else {
                    ClusterMode::Disabled
                },
                request_timeout: Some(5000),
                ..Default::default()
            };
            let mut request = create_connection_request(&addresses, &configuration);
            request.connect_in_background = true;
            request.direct_completion = true;
            let mut client = Client::new(request.into(), None).await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while let Err(e) = usual(&mut client, &["SET", "dc:bg", "v"]).await {
                assert!(Instant::now() < deadline, "never connected: {e}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if cluster {
                warm(&mut client).await;
            }
            let r = direct(&client, cmd(&["GET", "dc:bg"]))
                .await
                .expect("goes direct once connected");
            assert_eq!(text(&r.unwrap()).as_deref(), Some("v"));
        });
    }
}
