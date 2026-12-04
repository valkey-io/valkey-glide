// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! End-to-end test for per-command routes in `batch()`: a real three-primary cluster, a client
//! created through the FFI, and batches whose commands carry `CmdInfo::route_info`.
//! Each routed command is `CLUSTER MYID`, so the reply names the node that served it.
//! One test function, so the file starts a single cluster.

use glide_core::connection_request::{ConnectionRequest, NodeAddress, TlsMode};
use glide_core::request_type::RequestType;
use glide_ffi::*;
use protobuf::Message;
use std::ffi::{CString, c_void};
use std::path::PathBuf;
use std::process::Command;

// Local plaintext cluster: `common` starts its clusters with `--tls` and allows no unused helpers.
struct Cluster {
    folder: String,
    nodes: Vec<String>,
}

impl Cluster {
    fn start() -> Self {
        let stdout = cluster_manager(&["start", "--cluster-mode", "-n", "3", "-r", "0"]);
        let value = |key: &str| {
            stdout
                .lines()
                .find_map(|line| line.trim().strip_prefix(key))
                .unwrap_or_else(|| panic!("no {key} in cluster_manager.py output:\n{stdout}"))
                .to_string()
        };
        Self {
            folder: value("CLUSTER_FOLDER="),
            nodes: value("CLUSTER_NODES=")
                .split(',')
                .map(str::to_string)
                .collect(),
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        cluster_manager(&["stop", "--cluster-folder", &self.folder]);
    }
}

fn cluster_manager(args: &[&str]) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../utils/cluster_manager.py");
    let output = Command::new("python3")
        .arg(script)
        .args(args)
        .output()
        .expect("failed to run cluster_manager.py");
    assert!(
        output.status.success(),
        "cluster_manager.py {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn split_node(node: &str) -> (&str, u16) {
    let (host, port) = node.rsplit_once(':').expect("host:port");
    (host, port.parse().expect("port"))
}

/// The node's own id, asked over a direct connection that bypasses GLIDE.
fn node_id(node: &str) -> String {
    let mut connection = redis::Client::open(format!("redis://{node}"))
        .and_then(|client| client.get_connection(None))
        .expect("connect to a node");
    redis::cmd("CLUSTER")
        .arg("MYID")
        .query(&mut connection)
        .expect("CLUSTER MYID")
}

/// The node that owns `key`: only the owner answers a `GET` without a `MOVED` error.
fn key_owner<'a>(nodes: &'a [String], key: &str) -> &'a str {
    let owners: Vec<&String> = nodes
        .iter()
        .filter(|node| {
            let mut connection = redis::Client::open(format!("redis://{node}"))
                .and_then(|client| client.get_connection(None))
                .expect("connect to a node");
            redis::cmd("GET")
                .arg(key)
                .query::<Option<String>>(&mut connection)
                .is_ok()
        })
        .collect();
    assert_eq!(owners.len(), 1, "exactly one node owns {key}");
    owners[0]
}

fn create_cluster_client(seed_node: &str) -> *const c_void {
    let (host, port) = split_node(seed_node);
    let mut request = ConnectionRequest::new();
    request.cluster_mode_enabled = true;
    request.tls_mode = TlsMode::NoTls.into();
    let mut address = NodeAddress::new();
    address.host = host.into();
    address.port = port as u32;
    request.addresses.push(address);
    let bytes = request.write_to_bytes().expect("serialize the request");
    unsafe {
        let response = create_client(
            bytes.as_ptr(),
            bytes.len(),
            &ClientType::SyncClient,
            None,
            None,
            0,
        );
        assert!(!response.is_null(), "create_client returned null");
        let conn_ptr = (*response).conn_ptr;
        assert!(
            !conn_ptr.is_null() && (*response).connection_error_message.is_null(),
            "the cluster client did not connect"
        );
        free_connection_response(response as *mut ConnectionResponse);
        conn_ptr
    }
}

/// A command of a batch, with the memory its `CmdInfo` borrows.
struct BatchCmd {
    request_type: RequestType,
    args: Vec<Vec<u8>>,
    route: Option<RouteInfo>,
}

impl BatchCmd {
    fn new(args: &[&str], route: Option<RouteInfo>) -> Self {
        Self {
            request_type: RequestType::CustomCommand,
            args: args.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
            route,
        }
    }
}

fn by_address(host: &CString, port: u16) -> RouteInfo {
    RouteInfo {
        route_type: RouteType::ByAddress,
        slot_id: 0,
        slot_key: std::ptr::null(),
        slot_type: SlotType::Primary,
        hostname: host.as_ptr(),
        port: port as i32,
    }
}

fn simple_route(route_type: RouteType, slot_id: i32) -> RouteInfo {
    RouteInfo {
        route_type,
        slot_id,
        slot_key: std::ptr::null(),
        slot_type: SlotType::Primary,
        hostname: std::ptr::null(),
        port: 0,
    }
}

fn by_slot_key(key: &CString) -> RouteInfo {
    RouteInfo {
        route_type: RouteType::SlotKey,
        slot_id: 0,
        slot_key: key.as_ptr(),
        slot_type: SlotType::Primary,
        hostname: std::ptr::null(),
        port: 0,
    }
}

/// A reply of the batch, reduced to what the tests compare.
#[derive(Debug, PartialEq)]
enum Reply {
    Ok,
    Null,
    Text(String),
}

/// Runs a batch through `batch()` on a sync client: the replies, or the command error text.
/// `batch_route` is the batch-level route, if any.
fn run_batch(
    client: *const c_void,
    cmds: &[BatchCmd],
    is_atomic: bool,
    batch_route: Option<RouteInfo>,
) -> Result<Vec<Reply>, String> {
    let arg_ptrs: Vec<Vec<*const u8>> = cmds
        .iter()
        .map(|cmd| cmd.args.iter().map(|arg| arg.as_ptr()).collect())
        .collect();
    let arg_lens: Vec<Vec<usize>> = cmds
        .iter()
        .map(|cmd| cmd.args.iter().map(Vec::len).collect())
        .collect();
    let infos: Vec<CmdInfo> = cmds
        .iter()
        .enumerate()
        .map(|(i, cmd)| CmdInfo {
            request_type: cmd.request_type,
            args: arg_ptrs[i].as_ptr(),
            arg_count: cmd.args.len(),
            args_len: arg_lens[i].as_ptr(),
            route_info: cmd
                .route
                .as_ref()
                .map_or(std::ptr::null(), |route| route as *const RouteInfo),
        })
        .collect();
    let info_ptrs: Vec<*const CmdInfo> = infos.iter().map(|info| info as *const CmdInfo).collect();
    let batch_info = BatchInfo {
        cmd_count: info_ptrs.len(),
        cmds: info_ptrs.as_ptr(),
        is_atomic,
    };
    let options = batch_route.as_ref().map(|route| BatchOptionsInfo {
        retry_server_error: false,
        retry_connection_error: false,
        has_timeout: false,
        timeout: 0,
        route_info: route as *const RouteInfo,
    });
    let options_ptr = options
        .as_ref()
        .map_or(std::ptr::null(), |o| o as *const BatchOptionsInfo);

    unsafe {
        let result = batch(client, 0, &batch_info, true, options_ptr, 0);
        assert!(!result.is_null(), "a sync client answers synchronously");
        let outcome = if !(*result).command_error.is_null() {
            let error = &*(*result).command_error;
            Err(std::ffi::CStr::from_ptr(error.command_error_message)
                .to_string_lossy()
                .into_owned())
        } else {
            assert!(!(*result).response.is_null());
            let response = &*(*result).response;
            assert!(matches!(response.response_type, ResponseType::Array));
            let replies = std::slice::from_raw_parts(
                response.array_value as *const CommandResponse,
                response.array_value_len as usize,
            );
            Ok(replies.iter().map(|r| reply(r)).collect())
        };
        free_command_result(result);
        outcome
    }
}

unsafe fn reply(response: &CommandResponse) -> Reply {
    match &response.response_type {
        ResponseType::Ok => Reply::Ok,
        ResponseType::Null => Reply::Null,
        ResponseType::String => Reply::Text(
            String::from_utf8_lossy(unsafe {
                std::slice::from_raw_parts(
                    response.string_value as *const u8,
                    response.string_value_len as usize,
                )
            })
            .into_owned(),
        ),
        _ => panic!("unexpected reply type"),
    }
}

/// The hash slot of `key`, asked of a node.
fn slot_of(node: &str, key: &str) -> i32 {
    let mut connection = redis::Client::open(format!("redis://{node}"))
        .and_then(|client| client.get_connection(None))
        .expect("connect to a node");
    redis::cmd("CLUSTER")
        .arg("KEYSLOT")
        .arg(key)
        .query(&mut connection)
        .expect("CLUSTER KEYSLOT")
}

fn myid() -> Vec<&'static str> {
    vec!["CLUSTER", "MYID"]
}

#[test]
fn batch_routes_each_command_to_its_node_and_rejects_invalid_route_combinations() {
    let cluster = Cluster::start();
    let client = create_cluster_client(&cluster.nodes[0]);
    let ids: Vec<String> = cluster.nodes.iter().map(|node| node_id(node)).collect();
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        3,
        "the three nodes have distinct ids"
    );

    // One route per node by address, one by slot key, and an unrouted SET/GET pair between them.
    let hosts: Vec<CString> = cluster
        .nodes
        .iter()
        .map(|node| CString::new(split_node(node).0).unwrap())
        .collect();
    let key = CString::new("per-command-route-key").unwrap();
    let key_node = key_owner(&cluster.nodes, key.to_str().unwrap());
    let key_node_index = cluster.nodes.iter().position(|n| n == key_node).unwrap();

    let mut cmds: Vec<BatchCmd> = (0..3)
        .rev()
        .map(|i| {
            BatchCmd::new(
                &myid(),
                Some(by_address(&hosts[i], split_node(&cluster.nodes[i]).1)),
            )
        })
        .collect();
    cmds.push(BatchCmd::new(&["SET", "{unrouted}k", "v"], None));
    cmds.push(BatchCmd::new(&myid(), Some(by_slot_key(&key))));
    cmds.push(BatchCmd::new(&["GET", "{unrouted}k"], None));

    let replies = run_batch(client, &cmds, false, None).expect("the batch succeeds");
    assert_eq!(
        replies,
        vec![
            Reply::Text(ids[2].clone()),
            Reply::Text(ids[1].clone()),
            Reply::Text(ids[0].clone()),
            Reply::Ok,
            Reply::Text(ids[key_node_index].clone()),
            Reply::Text("v".to_string()),
        ],
        "replies come back in command order, each routed one from its own node"
    );

    // A SlotId route to the slot of the same key reaches the same owner as the SlotKey route.
    let slot = slot_of(&cluster.nodes[0], key.to_str().unwrap());
    let replies = run_batch(
        client,
        &[BatchCmd::new(
            &myid(),
            Some(simple_route(RouteType::SlotId, slot)),
        )],
        false,
        None,
    )
    .expect("a SlotId route succeeds");
    assert_eq!(replies, vec![Reply::Text(ids[key_node_index].clone())]);

    // A Random route is served by one of the nodes.
    let replies = run_batch(
        client,
        &[BatchCmd::new(
            &myid(),
            Some(simple_route(RouteType::Random, 0)),
        )],
        false,
        None,
    )
    .expect("a Random route succeeds");
    match replies.as_slice() {
        [Reply::Text(id)] => assert!(ids.contains(id), "{id} is not one of the node ids"),
        other => panic!("unexpected replies: {other:?}"),
    }

    // Each rejection comes back from `batch()` as the command error.
    let error = run_batch(
        client,
        &[
            BatchCmd::new(&myid(), None),
            BatchCmd::new(&myid(), Some(simple_route(RouteType::AllNodes, 0))),
        ],
        false,
        None,
    )
    .expect_err("a multi-node route fails the batch");
    assert!(
        error.contains("per-command routes must be single-node routes"),
        "unexpected error: {error}"
    );

    let error = run_batch(
        client,
        &[BatchCmd::new(&myid(), Some(by_slot_key(&key)))],
        true,
        None,
    )
    .expect_err("an atomic batch with a per-command route fails");
    assert!(
        error.contains("per-command routes are not supported in atomic batches"),
        "unexpected error: {error}"
    );

    let error = run_batch(
        client,
        &[BatchCmd::new(&myid(), Some(by_slot_key(&key)))],
        false,
        Some(simple_route(RouteType::Random, 0)),
    )
    .expect_err("a batch-level route plus a per-command route fails");
    assert!(
        error.contains("a batch can't have both a batch-level route and per-command routes"),
        "unexpected error: {error}"
    );

    let non_utf8 = CString::new(vec![0xff, 0xfe]).unwrap();
    let error = run_batch(
        client,
        &[BatchCmd::new(&myid(), None)],
        false,
        Some(by_slot_key(&non_utf8)),
    )
    .expect_err("a non-UTF-8 batch-level slot key fails the batch");
    assert!(
        error.contains("Invalid batch route: the route's slot_key is not valid UTF-8"),
        "unexpected error: {error}"
    );

    unsafe { close_client(client) };
}
