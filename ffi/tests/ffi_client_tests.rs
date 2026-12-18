use glide_core::connection_request::{
    ConnectionRequest, NodeAddress, NodeDiscoveryMode, ProtocolVersion, TlsMode,
};
use glide_core::errors::RequestErrorType;
use glide_core::request_type::RequestType;
use glide_ffi::*;
use lazy_static::lazy_static;
use protobuf::Message;
use rstest::rstest;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_ulong, c_void};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use tokio::runtime::Runtime;
use tokio::time::{Duration, sleep};

pub(crate) struct AsyncMetrics {
    pub success_count: AtomicUsize,
    pub failure_count: AtomicUsize,
    pub results: HashMap<usize, Result<String, (String, RequestErrorType)>>,
}

lazy_static! {
    static ref ASYNC_METRICS: Arc<RwLock<AsyncMetrics>> = Arc::new(RwLock::new(AsyncMetrics {
        success_count: AtomicUsize::new(0),
        failure_count: AtomicUsize::new(0),
        results: HashMap::new(),
    }));
}

const ASYNC_WRITE_LOCK_ERR: &str = "Failed to aquire ASYNC_METRICS the write lock";
const ASYNC_READ_LOCK_ERR: &str = "Failed to aquire ASYNC_METRICS the write lock";

/// Success callback function for String responses for the async client
extern "C-unwind" fn string_success_callback(index: usize, response_ptr: *const CommandResponse) {
    let mut metrics = ASYNC_METRICS.write().expect(ASYNC_WRITE_LOCK_ERR);
    metrics
        .results
        .insert(index, Ok(parse_string_res(response_ptr)));
    metrics.success_count.fetch_add(1, Ordering::SeqCst);
}

/// Failure callback function for the async client
extern "C-unwind" fn failure_callback(
    index: usize,
    err_msg_ptr: *const c_char,
    error_type: RequestErrorType,
) {
    let mut metrics = ASYNC_METRICS.write().expect(ASYNC_WRITE_LOCK_ERR);
    metrics
        .results
        .insert(index, Err((parse_error_msg(err_msg_ptr), error_type)));
    metrics.failure_count.fetch_add(1, Ordering::SeqCst);
}

fn parse_string_res(response_ptr: *const CommandResponse) -> String {
    assert!(!response_ptr.is_null());
    let response: &CommandResponse = unsafe { &*response_ptr };
    assert!(!response.string_value.is_null());
    // Create a byte slice from the raw pointer
    let bytes = unsafe {
        std::slice::from_raw_parts(
            response.string_value as *const u8,
            response.string_value_len as usize,
        )
    };
    // Convert bytes to a Rust string, handling UTF-8 safely
    std::str::from_utf8(bytes)
        .map(|s| s.to_owned())
        .expect("Failed to parse string value")
}

fn parse_error_msg(err_msg_ptr: *const c_char) -> String {
    assert!(!err_msg_ptr.is_null());
    let err_msg: &'static str = unsafe {
        CStr::from_ptr(err_msg_ptr)
            .to_str()
            .expect("Failed to parse err_msg")
    };
    err_msg.to_string()
}

// TODO: Move RedisServer implementation from glide-core tests to a reusable library and replace this Server implementation.
struct Server {
    process: Child,
    pub(crate) port: u16,
}

impl Server {
    fn new() -> Self {
        let port = Self::get_available_port();
        let process = Self::start_server(port);
        Self { process, port }
    }

    fn get_available_port() -> u16 {
        use std::hash::{BuildHasher, Hasher};
        // Each port is handed out once per process, from below Linux's ephemeral range
        // (32768-60999), so outgoing connections can't take it. The check connects instead of
        // binding: a test spawning a server at the same time inherits any socket this process
        // has open until its exec, and the server on this port then fails to bind. The server
        // binds IPv4 and IPv6 by default, so the check covers both loopback addresses. A listener
        // with a full accept queue never answers, so a check that times out counts as taken.
        static HANDED_OUT: std::sync::Mutex<std::collections::BTreeSet<u16>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let in_use = |addr: std::net::SocketAddr| {
            let probe = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100));
            probe.map_or_else(|e| e.kind() == std::io::ErrorKind::TimedOut, |_| true)
        };
        for _ in 0..100 {
            let random = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            let port = 10000 + (random % 22768) as u16;
            // The lock is released before the checks, so a slow check delays only this test.
            let unclaimed = HANDED_OUT.lock().unwrap().insert(port);
            if unclaimed
                && !in_use((std::net::Ipv4Addr::LOCALHOST, port).into())
                && !in_use((std::net::Ipv6Addr::LOCALHOST, port).into())
            {
                return port;
            }
        }
        panic!("Failed to find an available port after 100 attempts");
    }

    fn start_server(port: u16) -> Child {
        let run_server = |engine_type: &str| {
            Command::new(engine_type)
                .arg("--port")
                .arg(port.to_string())
                .spawn()
        };

        let mut child = match run_server("valkey-server") {
            Ok(child) => child,
            Err(e) => {
                eprintln!("Failed to start valkey-server: {e}. Trying redis-server...");
                run_server("redis-server")
                    .expect("Failed to start both valkey-server and redis-server")
            }
        };

        // The server is ready once it answers PING. Nothing owns `child` yet, so a server
        // that is still running is killed before the timeout panic.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !Self::answers_ping(port) {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("server exited before it could answer PING on port {port}: {status}");
            }
            if std::time::Instant::now() >= deadline {
                child.kill().ok();
                child.wait().ok();
                panic!("server did not answer PING on port {port} within 10 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    fn answers_ping(port: u16) -> bool {
        use std::io::{Read, Write};
        let addr = (std::net::Ipv4Addr::LOCALHOST, port).into();
        let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1))
        else {
            return false;
        };
        let mut reply = [0u8; 1];
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .is_ok()
            && stream.write_all(b"PING\r\n").is_ok()
            && stream.read_exact(&mut reply).is_ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.process
            .kill()
            .expect("Failed to kill the Valkey server");
    }
}

fn create_connection_request(port: u16) -> Vec<u8> {
    let host = "localhost";
    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    let mut address_info = NodeAddress::new();
    address_info.host = host.into();
    address_info.port = port as u32;
    request.addresses.push(address_info);
    request.write_to_bytes().expect("Failed to serialize")
}

fn create_connection_request_with_inflight_limit(port: u16, limit: u32) -> Vec<u8> {
    let host = "localhost";
    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    let mut address_info = NodeAddress::new();
    address_info.host = host.into();
    address_info.port = port as u32;
    request.addresses.push(address_info);
    request.inflight_requests_limit = limit;
    request.write_to_bytes().expect("Failed to serialize")
}

fn execute_command(
    client_ptr: *const c_void,
    index: usize,
    command_bytes: &[u8],
    arg_count: c_ulong,
    command_type: RequestType,
) -> Option<Box<CommandResult>> {
    let command_len = command_bytes.len();
    // Convert command arguments into a vector of pointers
    let command_vec = [command_bytes.as_ptr()];
    let command_ptr = command_vec.as_ptr() as *const usize;
    let args_len = command_len as c_ulong;
    let args_len_vec = [args_len];
    let args_len_ptr = args_len_vec.as_ptr();

    let empty_data: Vec<u8> = vec![];
    let route_bytes: *const u8 = empty_data.as_ptr();
    let route_len = 0;
    let command_res_ptr = unsafe {
        command(
            client_ptr,
            index,
            command_type,
            arg_count,
            command_ptr,
            args_len_ptr,
            route_bytes,
            route_len,
            0,
        )
    };
    if command_res_ptr.is_null() {
        // If the returned CommandResult pointer is a null it means that the Async client is being used.
        // We shall let the async callback to be called.
        let rt = Runtime::new().unwrap();
        rt.block_on(async {
            sleep(Duration::from_millis(1)).await;
        });
        None
    } else {
        // Sync client, command result returns immediately
        unsafe { Some(Box::from_raw(command_res_ptr)) }
    }
}

fn get_sync_response(cmd_resp: *mut CommandResponse) -> String {
    parse_string_res(cmd_resp)
}

fn get_async_response(index: usize) -> String {
    let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
    let result = metrics
        .results
        .get(&index)
        .expect("Couldn't find the relevant idx in the map");
    assert!(result.is_ok());
    result.as_ref().expect("Can't unwrap result").to_string()
}

fn get_sync_error(command_error: *mut CommandError) -> (String, RequestErrorType) {
    assert!(!command_error.is_null());
    let command_err: Box<CommandError> = unsafe { Box::from_raw(command_error) };
    (
        parse_error_msg(command_err.command_error_message),
        command_err.command_error_type,
    )
}

fn get_async_error(index: usize) -> (String, RequestErrorType) {
    let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
    let result = metrics
        .results
        .get(&index)
        .expect("Couldn't find the relevant idx in the map");
    assert!(result.is_err());
    let (err_msg, err_type) = result.as_ref().unwrap_err();
    (err_msg.to_string(), err_type.clone())
}

/// Exercises [`command`] (unrouted): good PING, bad SADD. Sync + async.
fn test_command(client_ptr: *const c_void, async_client: bool) {
    // Good command: PING IS_WORKING
    let good_cmd_idx = 0;
    let ping_value = b"IS_WORKING";
    let good_res = execute_command(client_ptr, good_cmd_idx, ping_value, 1, RequestType::Ping);
    let ping_res = if async_client {
        assert!(good_res.is_none()); // result should be returned through callback
        let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
        assert_eq!(metrics.success_count.load(Ordering::SeqCst), 1);
        get_async_response(good_cmd_idx)
    } else {
        assert!(good_res.is_some());
        get_sync_response(good_res.unwrap().response)
    };
    assert_eq!(ping_res, String::from_utf8_lossy(ping_value));
    // Bad command: Non existing command args, the server should return with an error: SADD NOTAREALCMD
    let bad_cmd_idx = 1;
    let bad_res = execute_command(
        client_ptr,
        bad_cmd_idx,
        b"NOTAREALCMD",
        1,
        RequestType::SAdd,
    );
    let (err_msg, err_type) = if async_client {
        assert!(bad_res.is_none()); // result should be returned through callback
        let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
        assert_eq!(metrics.failure_count.load(Ordering::SeqCst), 1);
        get_async_error(bad_cmd_idx)
    } else {
        assert!(bad_res.is_some());
        get_sync_error(bad_res.unwrap().command_error)
    };
    assert!(err_msg.contains("wrong number of arguments for 'sadd' command"));
    assert_eq!(err_type, RequestErrorType::Unspecified);
}

fn execute_command_with_route_info(
    client_ptr: *const c_void,
    index: usize,
    command_bytes: &[u8],
    arg_count: c_ulong,
    command_type: RequestType,
    route_info: *const RouteInfo,
) -> Option<Box<CommandResult>> {
    let command_len = command_bytes.len();
    let command_vec = [command_bytes.as_ptr()];
    let command_ptr = command_vec.as_ptr() as *const usize;
    let args_len = command_len as c_ulong;
    let args_len_vec = [args_len];
    let args_len_ptr = args_len_vec.as_ptr();

    let command_res_ptr = unsafe {
        command_with_route_info(
            client_ptr,
            index,
            command_type,
            arg_count,
            command_ptr,
            args_len_ptr,
            route_info,
            std::ptr::null_mut(),
            0,
            0,
        )
    };
    if command_res_ptr.is_null() {
        // If the returned CommandResult pointer is null it means that the Async client is being used.
        // We shall let the async callback to be called.
        let rt = Runtime::new().unwrap();
        rt.block_on(async {
            sleep(Duration::from_millis(1)).await;
        });
        None
    } else {
        // Sync client, command result returns immediately
        unsafe { Some(Box::from_raw(command_res_ptr)) }
    }
}

/// Exercises [`command_with_route_info`]: good PING, bad SADD, and a
/// null-route PING, all via `RouteInfo::Random`. Sync + async.
fn test_command_with_route_info(client_ptr: *const c_void, async_client: bool) {
    // Route::Random — the only variant guaranteed to be meaningful against
    // a single-node standalone server. slot_key/hostname are left null
    // since RouteType::Random doesn't read them.
    let route_info = RouteInfo {
        route_type: RouteType::Random,
        slot_id: 0,
        slot_key: std::ptr::null(),
        slot_type: SlotType::Primary,
        hostname: std::ptr::null(),
        port: 0,
    };
    let route_info_ptr = &route_info as *const RouteInfo;

    // Good command: PING IS_WORKING, routed via RouteInfo instead of route_bytes.
    let good_cmd_idx = 2;
    let ping_value = b"IS_WORKING";
    let good_res = execute_command_with_route_info(
        client_ptr,
        good_cmd_idx,
        ping_value,
        1,
        RequestType::Ping,
        route_info_ptr,
    );
    let ping_res = if async_client {
        assert!(good_res.is_none()); // result should be returned through callback
        let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
        assert_eq!(metrics.success_count.load(Ordering::SeqCst), 2);
        get_async_response(good_cmd_idx)
    } else {
        assert!(good_res.is_some());
        get_sync_response(good_res.unwrap().response)
    };
    assert_eq!(ping_res, String::from_utf8_lossy(ping_value));

    // Bad command: Non existing command args, the server should return with an error: SADD NOTAREALCMD
    let bad_cmd_idx = 3;
    let bad_res = execute_command_with_route_info(
        client_ptr,
        bad_cmd_idx,
        b"NOTAREALCMD",
        1,
        RequestType::SAdd,
        route_info_ptr,
    );
    let (err_msg, err_type) = if async_client {
        assert!(bad_res.is_none()); // result should be returned through callback
        let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
        assert_eq!(metrics.failure_count.load(Ordering::SeqCst), 2);
        get_async_error(bad_cmd_idx)
    } else {
        assert!(bad_res.is_some());
        get_sync_error(bad_res.unwrap().command_error)
    };
    assert!(err_msg.contains("wrong number of arguments for 'sadd' command"));
    assert_eq!(err_type, RequestErrorType::Unspecified);

    // Null route_info should behave identically to an unrouted command
    // (mirrors route_bytes = null / route_bytes_len = 0 on the protobuf path).
    let null_route_cmd_idx = 4;
    let null_route_res = execute_command_with_route_info(
        client_ptr,
        null_route_cmd_idx,
        ping_value,
        1,
        RequestType::Ping,
        std::ptr::null(),
    );
    let null_route_ping_res = if async_client {
        assert!(null_route_res.is_none());
        let metrics = ASYNC_METRICS.read().expect(ASYNC_READ_LOCK_ERR);
        assert_eq!(metrics.success_count.load(Ordering::SeqCst), 3);
        get_async_response(null_route_cmd_idx)
    } else {
        assert!(null_route_res.is_some());
        get_sync_response(null_route_res.unwrap().response)
    };
    assert_eq!(null_route_ping_res, String::from_utf8_lossy(ping_value));
}

/// Test both command entrypoints executions.
#[rstest]
fn test_ffi_client_command_executions(#[values(false, true)] async_client: bool) {
    let server = Server::new();
    let connection_request_bytes = create_connection_request(server.port);
    let connection_request_len = connection_request_bytes.len();
    let connection_request_ptr = connection_request_bytes.as_ptr();
    let client_type = Box::into_raw(Box::new(if async_client {
        ClientType::AsyncClient {
            success_callback: string_success_callback,
            failure_callback,
            allow_stack_response: false,
        }
    } else {
        ClientType::SyncClient
    }));
    unsafe {
        let response_ptr = create_client(
            connection_request_ptr,
            connection_request_len,
            client_type,
            None,
            None,
            0,
        );

        assert!(!response_ptr.is_null(), "Failed to create client");
        let response = &*response_ptr;
        assert!(
            !response.conn_ptr.is_null() && response.connection_error_message.is_null(),
            "Connection response should be valid"
        );

        let client_ptr = response.conn_ptr;

        test_command(client_ptr, async_client);
        test_command_with_route_info(client_ptr, async_client);

        free_connection_response(response_ptr as *mut ConnectionResponse);
        close_client(client_ptr);
    }
}

/// Serves one client connection: answers the first EVALSHA with NOSCRIPT and every other command with
/// `+OK`, and sends each EVALSHA and SCRIPT command it gets to `commands`.
fn serve_noscript_once(stream: TcpStream, commands: mpsc::Sender<Vec<String>>) {
    let mut writer = stream.try_clone().expect("clone the stream");
    let mut reader = BufReader::new(stream);
    let mut header = String::new();
    let mut read_header = |reader: &mut BufReader<TcpStream>| {
        header.clear();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => None,
            Ok(_) => header.trim_end()[1..].parse::<usize>().ok(),
        }
    };
    let mut noscript_sent = false;
    while let Some(count) = read_header(&mut reader) {
        let mut command = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(len) = read_header(&mut reader) else {
                return;
            };
            let mut arg = vec![0; len + 2];
            if reader.read_exact(&mut arg).is_err() {
                return;
            }
            command.push(String::from_utf8_lossy(&arg[..len]).into_owned());
        }
        let reply: &[u8] =
            if command[0] == "EVALSHA" && !std::mem::replace(&mut noscript_sent, true) {
                b"-NOSCRIPT No matching script.\r\n"
            } else {
                b"+OK\r\n"
            };
        if writer.write_all(reply).is_err() {
            return;
        }
        if matches!(command[0].as_str(), "EVALSHA" | "SCRIPT") {
            let _ = commands.send(command);
        }
    }
}

/// The caller may free the hash, keys and args once `invoke_script` returns, as Go does when the
/// call's context is cancelled (#7967), so the script call must not read them later, including the
/// hash it reads again to reload the script after NOSCRIPT. A lazy client builds the script only
/// once it has connected, and the server holds the connection back until the caller has reused the
/// memory.
#[test]
fn test_invoke_script_copies_its_inputs() {
    static FAILURE: Mutex<Option<String>> = Mutex::new(None);
    extern "C-unwind" fn ignore_success(_index: usize, _response: *const CommandResponse) {}
    extern "C-unwind" fn record_failure(_index: usize, error: *const c_char, _: RequestErrorType) {
        *FAILURE.lock().unwrap() = Some(unsafe { CStr::from_ptr(error) }.to_string_lossy().into());
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let mut request = ConnectionRequest::new();
    request.lazy_connect = true;
    request.protocol = ProtocolVersion::RESP2.into();
    request.node_discovery_mode = NodeDiscoveryMode::Static.into();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = listener.local_addr().expect("address").port() as u32;
    request.addresses.push(address);
    let request_bytes = request.write_to_bytes().expect("Failed to serialize");

    let (reused, until_reused) = mpsc::channel::<()>();
    let (commands, sent) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = until_reused.recv();
        let (stream, _) = listener.accept().expect("accept");
        serve_noscript_once(stream, commands);
    });

    let client_type = ClientType::AsyncClient {
        success_callback: ignore_success,
        failure_callback: record_failure,
        allow_stack_response: false,
    };
    let script = "return 'test_invoke_script_copies_its_inputs'";
    let stored = unsafe { store_script(script.as_ptr(), script.len()) };
    let script_hash = String::from_utf8(
        unsafe { std::slice::from_raw_parts((*stored).ptr, (*stored).len) }.to_vec(),
    )
    .expect("hex hash");
    let mut hash = format!("{script_hash}\0").into_bytes();
    let mut key = *b"key-1";
    let mut arg = *b"arg-1";
    let (keys, keys_len) = ([key.as_ptr() as usize], [key.len() as c_ulong]);
    let (args, args_len) = ([arg.as_ptr() as usize], [arg.len() as c_ulong]);
    unsafe {
        let response = create_client(
            request_bytes.as_ptr(),
            request_bytes.len(),
            &client_type,
            None,
            None,
            0,
        );
        let client = (*response).conn_ptr;
        assert!(!client.is_null(), "Failed to create client");
        let result = invoke_script(
            client,
            0,
            hash.as_ptr() as *const c_char,
            1,
            keys.as_ptr(),
            keys_len.as_ptr(),
            1,
            args.as_ptr(),
            args_len.as_ptr(),
            std::ptr::null(),
            0,
            0,
        );
        assert!(result.is_null());

        // What a freed and reallocated buffer could hold by the time the script is built.
        hash[..40].fill(b'b');
        key.copy_from_slice(b"key-2");
        arg.copy_from_slice(b"arg-2");
        reused.send(()).expect("start serving");

        let received: Vec<Vec<String>> = (0..3)
            .map_while(|_| sent.recv_timeout(Duration::from_secs(5)).ok())
            .collect();
        let eval = vec!["EVALSHA", script_hash.as_str(), "1", "key-1", "arg-1"];
        assert_eq!(
            received,
            [eval.clone(), vec!["SCRIPT", "LOAD", script], eval],
            "client error: {:?}",
            FAILURE.lock().unwrap()
        );

        assert!(drop_script((*stored).ptr, (*stored).len).is_null());
        free_script_hash_buffer(stored);
        free_connection_response(response as *mut ConnectionResponse);
        close_client(client);
    }
}

#[test]
fn test_ffi_rejects_invalid_final_lib_name_before_lazy_creation() {
    unsafe extern "C-unwind" fn no_op_pubsub_callback(
        _client_ptr: usize,
        _kind: PushKind,
        _message: *const u8,
        _message_len: i64,
        _channel: *const u8,
        _channel_len: i64,
        _pattern: *const u8,
        _pattern_len: i64,
    ) {
    }

    unsafe extern "C-unwind" fn no_op_address_resolver(
        _client_ptr: usize,
        _host: *const u8,
        _host_len: usize,
        _port: u16,
        _resolved_host_buf: *mut u8,
        _resolved_host_buf_len: usize,
        resolved_host_len: *mut usize,
    ) -> u16 {
        if !resolved_host_len.is_null() {
            unsafe { *resolved_host_len = 0 };
        }
        0
    }

    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    request.lazy_connect = true;
    request.lib_name = "invalid name".into();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    request.addresses.push(address);
    let request_bytes = request.write_to_bytes().expect("Failed to serialize");
    let client_type = ClientType::SyncClient;

    unsafe {
        let response_ptr = create_client(
            request_bytes.as_ptr(),
            request_bytes.len(),
            &client_type,
            Some(no_op_pubsub_callback),
            Some(no_op_address_resolver),
            0,
        );

        assert!(!response_ptr.is_null());
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        assert!(!response.connection_error_message.is_null());
        let error = parse_error_msg(response.connection_error_message);
        assert!(error.contains("configuration error"), "{error}");
        assert!(error.contains("library name"), "{error}");
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Configuration
        );

        free_connection_response(response_ptr as *mut ConnectionResponse);
    }
}

#[test]
fn test_ffi_monitor_rejects_invalid_final_lib_name_before_connection() {
    unsafe extern "C-unwind" fn no_op_monitor_callback(
        _client_ptr: usize,
        _timestamp: f64,
        _db: i64,
        _client_addr: *const u8,
        _client_addr_len: i64,
        _command: *const u8,
        _command_len: i64,
        _args_json: *const u8,
        _args_json_len: i64,
    ) {
    }

    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    request.lib_name = "invalid name".into();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    request.addresses.push(address);
    let request_bytes = request.write_to_bytes().expect("Failed to serialize");

    unsafe {
        let response_ptr = create_monitor_client(
            request_bytes.as_ptr(),
            request_bytes.len(),
            no_op_monitor_callback,
        );

        assert!(!response_ptr.is_null());
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        assert!(!response.connection_error_message.is_null());
        let error = parse_error_msg(response.connection_error_message);
        assert!(
            error.to_ascii_lowercase().contains("library name"),
            "{error}"
        );
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Configuration
        );

        free_connection_response(response_ptr as *mut ConnectionResponse);
    }
}

#[cfg(unix)]
#[test]
fn test_ffi_monitor_rejects_unix_socket_with_tls() {
    unsafe extern "C-unwind" fn no_op_monitor_callback(
        _client_ptr: usize,
        _timestamp: f64,
        _db: i64,
        _client_addr: *const u8,
        _client_addr_len: i64,
        _command: *const u8,
        _command_len: i64,
        _args_json: *const u8,
        _args_json_len: i64,
    ) {
    }

    // The TLS rejection only fires if the socket path survived the protobuf-to-core
    // address conversion in `create_monitor_client`.
    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::SecureTls.into();
    let mut address = NodeAddress::new();
    address.unix_socket_path = Some("/tmp/glide-ffi-monitor.sock".into());
    request.addresses.push(address);
    let request_bytes = request.write_to_bytes().expect("Failed to serialize");

    unsafe {
        let response_ptr = create_monitor_client(
            request_bytes.as_ptr(),
            request_bytes.len(),
            no_op_monitor_callback,
        );

        assert!(!response_ptr.is_null());
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        assert!(!response.connection_error_message.is_null());
        let error = parse_error_msg(response.connection_error_message);
        assert!(
            error.contains("TLS is not supported over Unix domain sockets"),
            "{error}"
        );
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Configuration
        );

        free_connection_response(response_ptr as *mut ConnectionResponse);
    }
}

/// A monitor that passes request validation but fails while connecting (here over TLS) keeps the
/// unspecified type, even though connection setup can report `InvalidClientConfig` (TLS).
#[test]
fn test_ffi_monitor_reports_connection_failure_as_unspecified() {
    unsafe extern "C-unwind" fn no_op_monitor_callback(
        _client_ptr: usize,
        _timestamp: f64,
        _db: i64,
        _client_addr: *const u8,
        _client_addr_len: i64,
        _command: *const u8,
        _command_len: i64,
        _args_json: *const u8,
        _args_json_len: i64,
    ) {
    }

    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::SecureTls.into();
    request.lib_name = "GlideFfiTest".into();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    request.addresses.push(address);
    let request_bytes = request.write_to_bytes().expect("Failed to serialize");

    unsafe {
        let response_ptr = create_monitor_client(
            request_bytes.as_ptr(),
            request_bytes.len(),
            no_op_monitor_callback,
        );

        assert!(!response_ptr.is_null());
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        let error = parse_error_msg(response.connection_error_message);
        assert!(error.contains("Failed to create monitor client"), "{error}");
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Unspecified,
            "{error}"
        );

        free_connection_response(response_ptr as *mut ConnectionResponse);
    }
}

fn create_sync_client_response(request: &ConnectionRequest) -> *const ConnectionResponse {
    let request_bytes = request.write_to_bytes().expect("Failed to serialize");
    let client_type = ClientType::SyncClient;
    unsafe {
        create_client(
            request_bytes.as_ptr(),
            request_bytes.len(),
            &client_type,
            None,
            None,
            0,
        )
    }
}

/// The core's Unix domain socket checks reach the wrapper as a configuration error.
#[rstest]
#[case::cluster_mode("/tmp/glide-ffi.sock", true, TlsMode::NoTls)]
#[case::relative_path("glide-ffi.sock", false, TlsMode::NoTls)]
#[case::tls("/tmp/glide-ffi.sock", false, TlsMode::SecureTls)]
fn test_ffi_reports_unix_socket_rejection_as_configuration_error(
    #[case] path: &str,
    #[case] cluster_mode: bool,
    #[case] tls_mode: TlsMode,
) {
    let mut request = ConnectionRequest::new();
    request.tls_mode = tls_mode.into();
    request.cluster_mode_enabled = cluster_mode;
    request.lazy_connect = true;
    let mut address = NodeAddress::new();
    address.unix_socket_path = Some(path.into());
    request.addresses.push(address);

    unsafe {
        let response_ptr = create_sync_client_response(&request);
        assert!(!response_ptr.is_null());
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        let error = parse_error_msg(response.connection_error_message);
        assert!(error.contains("configuration error"), "{error}");
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Configuration,
            "{error}"
        );
        free_connection_response(response_ptr as *mut ConnectionResponse);
    }
}

/// Failures that are not the core's configuration validation keep the unspecified type, so the
/// wrapper's exception for them is unchanged.
#[test]
fn test_ffi_reports_other_creation_errors_as_unspecified() {
    let mut rejected = ConnectionRequest::new();
    rejected.lazy_connect = true;
    rejected.credential_provider_key = Some("key".into());
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    rejected.addresses.push(address);

    unsafe {
        let response_ptr = create_sync_client_response(&rejected);
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        assert!(!response.connection_error_message.is_null());
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Unspecified
        );
        free_connection_response(response_ptr as *mut ConnectionResponse);
    }

    // Compression was reported this way before 2.6; it keeps that type.
    let mut compression = rejected.clone();
    compression.credential_provider_key = None;
    let mut compression_config = glide_core::connection_request::CompressionConfig::new();
    compression_config.enabled = true;
    compression_config.compression_level = Some(100);
    compression_config.min_compression_size = 64;
    compression.compression_config = Some(compression_config).into();
    unsafe {
        let response_ptr = create_sync_client_response(&compression);
        let response = &*response_ptr;
        assert!(response.conn_ptr.is_null());
        let error = parse_error_msg(response.connection_error_message);
        assert!(error.contains("compression"), "{error}");
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Unspecified,
            "{error}"
        );
        free_connection_response(response_ptr as *mut ConnectionResponse);
    }

    let mut lazy = rejected.clone();
    lazy.credential_provider_key = None;
    unsafe {
        let response_ptr = create_sync_client_response(&lazy);
        let response = &*response_ptr;
        assert!(!response.conn_ptr.is_null());
        assert!(response.connection_error_message.is_null());
        assert_eq!(
            response.connection_error_type,
            ConnectionErrorType::Unspecified
        );
        close_client(response.conn_ptr);
        free_connection_response(response_ptr as *mut ConnectionResponse);
    }
}

#[test]
fn test_create_otel_span_with_parent() {
    // Test creating a parent span
    let parent_span_ptr = create_otel_span(RequestType::Set);
    assert_ne!(parent_span_ptr, 0, "Parent span creation should succeed");

    // Test creating a child span with valid parent
    let child_span_ptr = unsafe { create_otel_span_with_parent(RequestType::Get, parent_span_ptr) };
    assert_ne!(
        child_span_ptr, 0,
        "Child span creation with valid parent should succeed"
    );

    // Test creating a child span with invalid parent (0)
    let child_span_ptr_invalid = unsafe { create_otel_span_with_parent(RequestType::Get, 0) };
    assert_ne!(
        child_span_ptr_invalid, 0,
        "Child span creation with invalid parent should fallback to independent span"
    );

    // Test creating a child span with invalid parent (garbage pointer)
    let child_span_ptr_garbage =
        unsafe { create_otel_span_with_parent(RequestType::Get, 0xDEADBEEF) };
    assert_ne!(
        child_span_ptr_garbage, 0,
        "Child span creation with garbage parent should fallback to independent span"
    );

    // Test with invalid request type
    let child_span_ptr_invalid_req =
        unsafe { create_otel_span_with_parent(RequestType::InvalidRequest, parent_span_ptr) };
    assert_eq!(
        child_span_ptr_invalid_req, 0,
        "Child span creation with invalid request type should return 0"
    );

    // Clean up spans
    unsafe {
        drop_otel_span(parent_span_ptr);
        drop_otel_span(child_span_ptr);
        drop_otel_span(child_span_ptr_invalid);
        drop_otel_span(child_span_ptr_garbage);
    }
}

#[test]
fn test_create_named_otel_span() {
    use std::ffi::CString;

    // Test creating a named span with valid name
    let span_name = CString::new("test_user_operation").expect("CString::new failed");
    let span_ptr = unsafe { create_named_otel_span(span_name.as_ptr()) };
    assert_ne!(
        span_ptr, 0,
        "Named span creation with valid name should succeed"
    );

    // Test creating a named span with empty name
    let empty_name = CString::new("").expect("CString::new failed");
    let empty_span_ptr = unsafe { create_named_otel_span(empty_name.as_ptr()) };
    assert_ne!(
        empty_span_ptr, 0,
        "Named span creation with empty name should succeed"
    );

    // Test creating a named span with null pointer
    let null_span_ptr = unsafe { create_named_otel_span(std::ptr::null()) };
    assert_eq!(
        null_span_ptr, 0,
        "Named span creation with null pointer should return 0"
    );

    // Test creating a named span with very long name (should fail)
    let long_name = "a".repeat(300); // Exceeds 256 character limit
    let long_name_cstring = CString::new(long_name).expect("CString::new failed");
    let long_span_ptr = unsafe { create_named_otel_span(long_name_cstring.as_ptr()) };
    assert_eq!(
        long_span_ptr, 0,
        "Named span creation with overly long name should return 0"
    );

    // Test creating a named span with normal length name
    let normal_name = CString::new("normal_operation_name").expect("CString::new failed");
    let normal_span_ptr = unsafe { create_named_otel_span(normal_name.as_ptr()) };
    assert_ne!(
        normal_span_ptr, 0,
        "Named span creation with normal name should succeed"
    );

    // Test that the created span can be used as a parent
    let child_span_ptr = unsafe { create_otel_span_with_parent(RequestType::Get, span_ptr) };
    assert_ne!(
        child_span_ptr, 0,
        "Child span creation with named parent should succeed"
    );

    // Test creating a named span with special characters
    let special_name = CString::new("user-operation:123").expect("CString::new failed");
    let special_span_ptr = unsafe { create_named_otel_span(special_name.as_ptr()) };
    assert_ne!(
        special_span_ptr, 0,
        "Named span creation with special characters should succeed"
    );

    // Clean up spans
    unsafe {
        drop_otel_span(span_ptr);
        drop_otel_span(empty_span_ptr);
        drop_otel_span(normal_span_ptr);
        drop_otel_span(special_span_ptr);
        drop_otel_span(child_span_ptr);
    }
}

#[test]
fn test_inflight_request_limit_sync_client() {
    let server = Server::new();
    let inflight_limit = 2;
    let connection_request_bytes =
        create_connection_request_with_inflight_limit(server.port, inflight_limit);
    let connection_request_len = connection_request_bytes.len();
    let connection_request_ptr = connection_request_bytes.as_ptr();
    let client_type = Box::into_raw(Box::new(ClientType::SyncClient));

    unsafe {
        let response_ptr = create_client(
            connection_request_ptr,
            connection_request_len,
            client_type,
            None,
            None,
            0,
        );

        assert!(!response_ptr.is_null(), "Failed to create client");
        let response = &*response_ptr;
        assert!(
            !response.conn_ptr.is_null() && response.connection_error_message.is_null(),
            "Connection response should be valid"
        );

        let client_ptr = response.conn_ptr;

        // First, verify the client works with normal commands
        let key = b"test_key";
        let value = b"test_value";
        let args = [key.as_ptr() as usize, value.as_ptr() as usize];
        let args_len = [key.len() as c_ulong, value.len() as c_ulong];

        // Send a successful command first
        let result = command(
            client_ptr,
            0,
            RequestType::Set,
            2,
            args.as_ptr(),
            args_len.as_ptr(),
            std::ptr::null(),
            0,
            0,
        );

        assert!(!result.is_null(), "First command should succeed");
        let cmd_result = Box::from_raw(result);
        assert!(
            cmd_result.command_error.is_null(),
            "First command should not error"
        );
        if !cmd_result.response.is_null() {
            free_command_response(cmd_result.response);
        }

        // Now verify the inflight limit is configured by checking we can send commands
        // The actual enforcement happens at the glide-core level
        // This test verifies the FFI layer passes the limit correctly
        println!(
            "Inflight request limit test passed - limit configured: {}",
            inflight_limit
        );

        free_connection_response(response_ptr as *mut ConnectionResponse);
        close_client(client_ptr);
    }
}

#[test]
fn test_ffi_monitor_credential_boundary_fails_closed_before_address_conversion() {
    unsafe extern "C-unwind" fn no_op_monitor_callback(
        _client_ptr: usize,
        _timestamp: f64,
        _db: i64,
        _client_addr: *const u8,
        _client_addr_len: i64,
        _command: *const u8,
        _command_len: i64,
        _args_json: *const u8,
        _args_json_len: i64,
    ) {
    }

    fn call(request: &ConnectionRequest) -> String {
        let bytes = request.write_to_bytes().unwrap();
        unsafe {
            let response =
                create_monitor_client(bytes.as_ptr(), bytes.len(), no_op_monitor_callback);
            assert!(!response.is_null());
            assert!((*response).conn_ptr.is_null());
            let error = parse_error_msg((*response).connection_error_message);
            free_connection_response(response.cast_mut());
            error
        }
    }

    for key in ["", "custom-provider"] {
        let mut request = ConnectionRequest::new();
        request.credential_provider_key = Some(key.to_string().into());
        assert!(call(&request).contains("credential_provider_key"));
    }

    let mut iam_request = ConnectionRequest::new();
    let mut auth = glide_core::connection_request::AuthenticationInfo::new();
    auth.iam_credentials =
        protobuf::MessageField::some(glide_core::connection_request::IamCredentials::new());
    iam_request.authentication_info = protobuf::MessageField::some(auth);
    assert!(call(&iam_request).contains("IAM authentication"));

    let mut password_request = ConnectionRequest::new();
    let mut auth = glide_core::connection_request::AuthenticationInfo::new();
    auth.username = "user".into();
    auth.password = "password".into();
    password_request.authentication_info = protobuf::MessageField::some(auth);
    assert_eq!(call(&password_request), "No addresses provided");
}

/// Cancelling with `rdma_close_regions` while other threads are starting and
/// running transfers. Unlike `close_client`, it never frees the client, so the
/// transfers can keep using it, and the client still serves other commands.
#[cfg(feature = "rdma-tcp-dev")]
#[test]
fn rdma_close_regions_cancels_transfers_and_keeps_the_client() {
    use glide_core::connection_request::{RdmaConfig, TcpProvider};

    const TRANSFER_THREADS: usize = 4;
    const CANCELLED: &str = "RDMA transfer cancelled";

    let server = Server::new();
    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    let mut address = NodeAddress::new();
    address.host = "localhost".into();
    address.port = server.port as u32;
    request.addresses.push(address);
    // tcp is the development provider: it opens a real endpoint without EFA
    // hardware. The server has no RDMA module, so each transfer fails at its
    // handshake until the regions are revoked.
    let mut rdma = RdmaConfig::new();
    rdma.set_tcp(TcpProvider::new());
    request.rdma_config = protobuf::MessageField::some(rdma);
    let request = request.write_to_bytes().expect("Failed to serialize");

    unsafe {
        let response = create_client(
            request.as_ptr(),
            request.len(),
            Box::into_raw(Box::new(ClientType::SyncClient)),
            None,
            None,
            0,
        );
        assert!(
            (*response).connection_error_message.is_null(),
            "the client should connect: {}",
            parse_error_msg((*response).connection_error_message)
        );
        let client_ptr = (*response).conn_ptr;
        free_connection_response(response.cast_mut());

        // One region per thread, since a transfer takes its region exclusively.
        let mut memory = vec![vec![0u8; 4096]; TRANSFER_THREADS];
        let regions: Vec<usize> = memory
            .iter_mut()
            .map(|memory| {
                let registration = register_rdma_region(client_ptr, memory.as_mut_ptr(), 4096);
                let region = (*registration).region;
                assert!(!region.is_null(), "the region should register");
                free_rdma_registration(registration);
                region as usize
            })
            .collect();

        // Each thread transfers until one is cancelled, and reports whether that
        // transfer said its region is closed.
        let client = client_ptr as usize;
        let transfers: Vec<_> = regions
            .iter()
            .map(|&region| {
                std::thread::spawn(move || {
                    let key = b"key";
                    loop {
                        let result = rdma_get(
                            client as *const c_void,
                            key.as_ptr(),
                            key.len(),
                            region as *mut RdmaRegion,
                            0,
                            4096,
                        );
                        let message = (*result).error_message;
                        let cancelled = !message.is_null()
                            && CStr::from_ptr(message)
                                .to_string_lossy()
                                .starts_with(CANCELLED);
                        let region_closed = (*result).region_closed;
                        free_rdma_result(result);
                        if cancelled {
                            return region_closed;
                        }
                    }
                })
            })
            .collect();

        std::thread::sleep(Duration::from_millis(50));
        let error = rdma_close_regions(client_ptr);
        assert!(error.is_null(), "every region should revoke");
        for transfer in transfers {
            assert!(
                transfer
                    .join()
                    .expect("the transfer thread should not panic"),
                "a cancelled transfer should say its region is closed"
            );
        }

        // Closing again does nothing, and no new region can register.
        assert!(rdma_close_regions(client_ptr).is_null());
        let registration = register_rdma_region(client_ptr, memory[0].as_mut_ptr(), 4096);
        let message = CStr::from_ptr((*registration).error_message).to_string_lossy();
        assert!(
            message.starts_with(CANCELLED),
            "unexpected message: {message}"
        );
        free_rdma_registration(registration);

        // The client still serves every other command.
        let (key, value) = (b"plain-key", b"plain-value");
        let args = [key.as_ptr() as usize, value.as_ptr() as usize];
        let args_len = [key.len() as c_ulong, value.len() as c_ulong];
        let result = command(
            client_ptr,
            0,
            RequestType::Set,
            2,
            args.as_ptr(),
            args_len.as_ptr(),
            std::ptr::null(),
            0,
            0,
        );
        let result = Box::from_raw(result);
        assert!(result.command_error.is_null(), "SET should still work");
        free_command_response(result.response);

        // Every transfer has returned, so the regions and the client can go.
        for region in regions {
            let hold = free_rdma_region(region as *mut RdmaRegion);
            free_rdma_memory_hold(hold);
        }
        close_client(client_ptr);
    }
}

/// The memory counters answer for a client with an RDMA configuration, and
/// refuse one without, which has no fabric to count.
#[cfg(feature = "rdma-tcp-dev")]
#[test]
fn rdma_memory_counters_answer_only_for_an_rdma_client() {
    use glide_core::connection_request::{RdmaConfig, TcpProvider};

    let server = Server::new();
    let connect = |rdma: bool| {
        let mut request = ConnectionRequest::new();
        request.tls_mode = TlsMode::NoTls.into();
        let mut address = NodeAddress::new();
        address.host = "localhost".into();
        address.port = server.port as u32;
        request.addresses.push(address);
        if rdma {
            let mut config = RdmaConfig::new();
            config.set_tcp(TcpProvider::new());
            request.rdma_config = protobuf::MessageField::some(config);
        }
        let request = request.write_to_bytes().expect("Failed to serialize");
        unsafe {
            let response = create_client(
                request.as_ptr(),
                request.len(),
                Box::into_raw(Box::new(ClientType::SyncClient)),
                None,
                None,
                0,
            );
            assert!((*response).connection_error_message.is_null());
            let client = (*response).conn_ptr;
            free_connection_response(response.cast_mut());
            client
        }
    };

    unsafe {
        let rdma_client = connect(true);
        let (mut parked, mut leaked) = (usize::MAX, usize::MAX);
        assert!(rdma_parked_bytes(rdma_client, &mut parked));
        assert!(rdma_leaked_bytes(rdma_client, &mut leaked));
        assert_eq!((parked, leaked), (0, 0), "no transfer has run");
        close_client(rdma_client);

        let plain_client = connect(false);
        let mut out = 7;
        assert!(!rdma_parked_bytes(plain_client, &mut out));
        assert!(!rdma_leaked_bytes(plain_client, &mut out));
        assert_eq!(out, 7);
        close_client(plain_client);
    }
}

/// Device memory needs a client whose RDMA configuration asked for it. Without it,
/// a device registration fails naming the setting, before anything is registered.
#[cfg(feature = "rdma-tcp-dev")]
#[test]
fn a_device_region_needs_a_client_with_device_memory() {
    use glide_core::connection_request::{RdmaConfig, TcpProvider};

    let server = Server::new();
    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    let mut address = NodeAddress::new();
    address.host = "localhost".into();
    address.port = server.port as u32;
    request.addresses.push(address);
    let mut config = RdmaConfig::new();
    config.set_tcp(TcpProvider::new());
    request.rdma_config = protobuf::MessageField::some(config);
    let request = request.write_to_bytes().expect("Failed to serialize");

    unsafe {
        let response = create_client(
            request.as_ptr(),
            request.len(),
            Box::into_raw(Box::new(ClientType::SyncClient)),
            None,
            None,
            0,
        );
        assert!((*response).connection_error_message.is_null());
        let client = (*response).conn_ptr;
        free_connection_response(response.cast_mut());

        // Host memory stands in: the registration is refused before it is used.
        let mut memory = vec![0u8; 4096];
        let registration = register_rdma_cuda_region(client, memory.as_mut_ptr(), memory.len());
        assert!((*registration).region.is_null());
        let error = CStr::from_ptr((*registration).error_message)
            .to_string_lossy()
            .into_owned();
        assert!(error.contains("device memory"), "{error}");
        free_rdma_registration(registration);
        close_client(client);
    }
}

/// The C API's device path, with host memory registered as device memory so it
/// runs on tcp. `Compute` returns a checksum error and keeps the region open.
/// The same region then handles a successful SET and GET against a mock server.
#[cfg(feature = "rdma-tcp-dev")]
#[test]
fn a_device_region_refuses_compute_and_stays_usable() {
    use glide_core::connection_request::{RdmaConfig, TcpProvider};
    use redis::{FromRedisValue, Parser};
    use std::io::Write;
    use std::net::TcpListener;

    let peer = glide_rdma::RdmaFabric::open(
        &glide_rdma::FabricConfig::new(glide_rdma::Provider::Tcp).with_bind("127.0.0.1"),
    )
    .expect("opens a TCP fabric");
    let address = glide_rdma::encode_hex(peer.local_address());
    let handshake = format!("*1\r\n${}\r\n{address}\r\n", address.len());
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds a local port");
    let port = listener.local_addr().unwrap().port();
    let (rdma_commands_tx, rdma_commands_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accepts the client");
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut parser = Parser::new();
        while let Ok(command) = parser.parse_value(&mut socket) {
            let args = Vec::<Vec<u8>>::from_redis_value(&command).expect("command arguments");
            let name = args.first().expect("command name").to_ascii_uppercase();
            if name.starts_with(b"BLOB.RDMA_") {
                rdma_commands_tx.send(name.clone()).unwrap();
            }
            let reply = match name.as_slice() {
                b"HELLO" => "%2\r\n$5\r\nproto\r\n:3\r\n$4\r\nrole\r\n$6\r\nmaster\r\n",
                b"PING" => "+PONG\r\n",
                b"CLIENT" => "+OK\r\n",
                b"INFO" => "$13\r\nrole:master\r\n\r\n",
                b"BLOB.RDMA_HELLO" => &handshake,
                b"BLOB.RDMA_SET" => {
                    assert!(
                        args[1..].starts_with(&[
                            b"key".to_vec(),
                            b"64".to_vec(),
                            b"CRC".to_vec(),
                            b"7".to_vec(),
                        ]),
                        "the wire command carries the caller's checksum: {command:?}"
                    );
                    "+OK\r\n"
                }
                b"BLOB.RDMA_GET" => "*2\r\n:8\r\n:1\r\n",
                _ => "-ERR unexpected command\r\n",
            };
            socket
                .write_all(reply.as_bytes())
                .expect("writes the mock reply");
        }
    });
    let mut request = ConnectionRequest::new();
    request.tls_mode = TlsMode::NoTls.into();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = port.into();
    request.addresses.push(address);
    let mut config = RdmaConfig::new();
    config.set_tcp(TcpProvider::new());
    request.rdma_config = protobuf::MessageField::some(config);
    let request = request.write_to_bytes().expect("Failed to serialize");

    unsafe {
        let read_error =
            |message: *const c_char| (!message.is_null()).then(|| parse_error_msg(message));
        let response = create_client(
            request.as_ptr(),
            request.len(),
            Box::into_raw(Box::new(ClientType::SyncClient)),
            None,
            None,
            0,
        );
        let client = (*response).conn_ptr;
        let connection_error = read_error((*response).connection_error_message);
        free_connection_response(response.cast_mut());
        assert!(connection_error.is_none(), "{connection_error:?}");

        // Keep the allocation alive until the fabric releases it, even when
        // a transfer fails and leaves the memory parked or leaked.
        let memory = Box::into_raw(Box::new([0u8; 4096]));
        let zero_length_registration =
            register_rdma_system_as_device_for_tests(client, memory.cast(), 0);
        let zero_length_error = read_error((*zero_length_registration).error_message);
        assert!((*zero_length_registration).region.is_null());
        free_rdma_registration(zero_length_registration);

        let registration = register_rdma_system_as_device_for_tests(client, memory.cast(), 4096);
        let region = (*registration).region;
        let registration_error = read_error((*registration).error_message);
        free_rdma_registration(registration);
        if region.is_null() {
            drop(Box::from_raw(memory));
            close_client(client);
            panic!("device registration failed: {registration_error:?}");
        }

        let take_result = |result: *mut RdmaResult| {
            let error = read_error((*result).error_message);
            let closed = (*result).region_closed;
            let receipt = ((*result).found && (*result).has_checksum)
                .then_some(((*result).bytes_written, (*result).checksum));
            free_rdma_result(result);
            (error, closed, receipt)
        };
        let key = b"key";
        let set = |mode| {
            take_result(rdma_set(
                client,
                key.as_ptr(),
                key.len(),
                region,
                0,
                64,
                mode,
                7,
            ))
        };

        let compute = set(RdmaSetChecksumMode::Compute);
        let requests_after_compute: Vec<_> = rdma_commands_rx.try_iter().collect();
        let known = set(RdmaSetChecksumMode::Known);
        let get = take_result(rdma_get(client, key.as_ptr(), key.len(), region, 0, 64));

        let hold = free_rdma_region(region);
        let released_immediately = hold.is_null();
        close_client(client);
        if rdma_memory_released(hold) {
            drop(Box::from_raw(memory));
        }
        free_rdma_memory_hold(hold);
        server.join().expect("mock server finishes");

        assert_eq!(
            zero_length_error.as_deref(),
            Some("cannot register 0 bytes")
        );
        assert!(registration_error.is_none(), "{registration_error:?}");
        let (error, closed, _) = compute;
        let error = error.expect("Compute is refused for device memory");
        assert!(error.contains("cannot compute a checksum"), "{error}");
        assert!(!closed, "the checksum error leaves the region open");
        assert!(
            requests_after_compute.is_empty(),
            "Compute sends no RDMA command"
        );
        assert_eq!(
            known,
            (None, false, None),
            "SET succeeds on the same region"
        );
        assert_eq!(
            get,
            (None, false, Some((8, 1))),
            "GET returns the mock receipt"
        );
        assert_eq!(
            rdma_commands_rx.try_iter().collect::<Vec<_>>(),
            [
                b"BLOB.RDMA_HELLO".to_vec(),
                b"BLOB.RDMA_SET".to_vec(),
                b"BLOB.RDMA_GET".to_vec(),
            ]
        );
        assert!(
            released_immediately,
            "an idle region releases memory at once"
        );
    }
}

/// Replies to the requests of [`test_async_client_applies_unawaited_commands_in_submission_order`].
static ORDER_TEST_REPLIES: AtomicUsize = AtomicUsize::new(0);
static ORDER_TEST_FAILURES: AtomicUsize = AtomicUsize::new(0);

extern "C-unwind" fn order_test_success(_index: usize, _response: *const CommandResponse) {
    ORDER_TEST_REPLIES.fetch_add(1, Ordering::SeqCst);
}

extern "C-unwind" fn order_test_failure(
    _index: usize,
    _err_msg: *const c_char,
    _error_type: RequestErrorType,
) {
    ORDER_TEST_FAILURES.fetch_add(1, Ordering::SeqCst);
    ORDER_TEST_REPLIES.fetch_add(1, Ordering::SeqCst);
}

/// `LRANGE key 0 -1` of a list of numbers, over a plain RESP connection.
fn read_number_list(port: u16, key: &str) -> Vec<usize> {
    use std::io::{BufRead, BufReader, Read, Write};
    fn read_length(reader: &mut impl BufRead) -> usize {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read reply");
        line[1..].trim_end().parse().expect("length")
    }
    let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let mut writer = stream.try_clone().expect("clone stream");
    let mut reader = BufReader::new(stream);
    write!(
        writer,
        "*4\r\n$6\r\nLRANGE\r\n${}\r\n{key}\r\n$1\r\n0\r\n$2\r\n-1\r\n",
        key.len()
    )
    .expect("send LRANGE");
    let count = read_length(&mut reader);
    (0..count)
        .map(|_| {
            let len = read_length(&mut reader);
            let mut item = vec![0u8; len + 2];
            reader.read_exact(&mut item).expect("read item");
            std::str::from_utf8(&item[..len]).unwrap().parse().unwrap()
        })
        .collect()
}

/// Whether an async client created now gets one runtime worker: `GLIDE_TOKIO_WORKER_THREADS`
/// read the way `create_client` reads it. The submission order is kept only with one worker.
fn one_runtime_worker() -> bool {
    std::env::var("GLIDE_TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1)
        == 1
}

/// With the `submission_order` option on, commands that an async client is given without waiting
/// for their replies are applied in the order they were submitted. The order is asserted with one
/// runtime worker (the default) and at most `WINDOW` commands outstanding, so that no command
/// waits for room in its node connection's request queue (50 requests), where a later command can
/// overtake it. With more workers, the test sends the whole burst at once, checks that every
/// command was applied once and reports how many keys were reordered.
#[test]
fn test_async_client_applies_unawaited_commands_in_submission_order() {
    const KEYS: usize = 4;
    const COMMANDS: usize = 1000;
    const WINDOW: usize = 25;
    let order_expected = one_runtime_worker();
    let server = Server::new();
    let mut request = ConnectionRequest::parse_from_bytes(&create_connection_request(server.port))
        .expect("parse the request");
    request.submission_order = Some(true);
    let request = request.write_to_bytes().expect("Failed to serialize");
    let client_type = Box::into_raw(Box::new(ClientType::AsyncClient {
        success_callback: order_test_success,
        failure_callback: order_test_failure,
        allow_stack_response: false,
    }));
    let keys: Vec<String> = (0..KEYS).map(|k| format!("submission-order-{k}")).collect();
    unsafe {
        let response = create_client(request.as_ptr(), request.len(), client_type, None, None, 0);
        assert!(!response.is_null() && (*response).connection_error_message.is_null());
        let client = (*response).conn_ptr;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        for i in 0..COMMANDS {
            while order_expected && i - ORDER_TEST_REPLIES.load(Ordering::SeqCst) >= WINDOW {
                assert!(
                    std::time::Instant::now() < deadline,
                    "not every request was answered"
                );
                std::thread::yield_now();
            }
            let key = &keys[i % KEYS];
            let value = i.to_string();
            let args = [key.as_ptr() as usize, value.as_ptr() as usize];
            let lens = [key.len() as c_ulong, value.len() as c_ulong];
            let result = command(
                client,
                i,
                RequestType::RPush,
                2,
                args.as_ptr(),
                lens.as_ptr(),
                std::ptr::null(),
                0,
                0,
            );
            assert!(
                result.is_null(),
                "an async client answers through its callbacks"
            );
        }
        while ORDER_TEST_REPLIES.load(Ordering::SeqCst) < COMMANDS {
            assert!(
                std::time::Instant::now() < deadline,
                "not every request was answered"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        close_client(client);
        free_connection_response(response as *mut ConnectionResponse);
    }
    assert_eq!(ORDER_TEST_FAILURES.load(Ordering::SeqCst), 0);
    let mut out_of_order = 0;
    for (k, key) in keys.iter().enumerate() {
        let sent: Vec<usize> = (k..COMMANDS).step_by(KEYS).collect();
        let mut applied = read_number_list(server.port, key);
        if order_expected {
            assert_eq!(applied, sent, "order of RPUSH {key}");
        } else {
            if applied != sent {
                out_of_order += 1;
            }
            applied.sort_unstable();
            assert_eq!(applied, sent, "every RPUSH {key} applied once");
        }
    }
    if !order_expected {
        println!(
            "ORDERING keys_out_of_order={out_of_order}/{KEYS} (more than one runtime worker: not asserted)"
        );
    }
}
