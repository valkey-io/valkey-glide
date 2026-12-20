// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// Each runtime that `GLIDE_TOKIO_WORKER_THREADS` sizes has exactly that many workers. The
// runtimes read the variable from the process environment, so each test runs its check in a
// child copy of this binary started with the variable set, and no test writes the environment of
// a running process. The tests count threads by name through /proc, so they run on Linux only.
#![cfg(target_os = "linux")]

use glide_core::connection_request::{ConnectionRequest, NodeAddress};
use glide_ffi::*;
use protobuf::Message;
use std::ffi::{CStr, c_void};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::{Duration, Instant};

const WORKER_THREADS: usize = 3;
/// Set only in the child process that runs a test's check.
const IN_CHILD: &str = "GLIDE_TEST_IN_CHILD";

/// Returns `true` in the child copy of this binary that runs `test` with
/// `GLIDE_TOKIO_WORKER_THREADS` set. Otherwise starts that child, asserts that `test` passed in
/// it, and returns `false`.
fn in_child(test: &str) -> bool {
    if std::env::var_os(IN_CHILD).is_some() {
        return true;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact"])
        .env(IN_CHILD, "1")
        .env("GLIDE_TOKIO_WORKER_THREADS", WORKER_THREADS.to_string())
        .output()
        .unwrap();
    // A renamed test would make the child run nothing and still exit 0.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test}: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Waits until `WORKER_THREADS` threads carry `name` (each worker names itself once it starts,
/// which can be just after its runtime is built), checking every 5 ms for up to 5 s, then returns
/// how many do. Linux cuts thread names to 15 bytes, so `name` is the cut form.
fn threads_named(name: &str) -> usize {
    let count = || {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
            .filter(|comm| comm.trim_end() == name)
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while count() < WORKER_THREADS && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    count()
}

fn request_to(port: u16) -> Vec<u8> {
    let mut request = ConnectionRequest::new();
    request.lazy_connect = true;
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = port.into();
    request.addresses.push(address);
    request.write_to_bytes().unwrap()
}

unsafe fn assert_connected(response: *const ConnectionResponse) -> *const c_void {
    unsafe {
        let error = (*response).connection_error_message;
        assert!(
            error.is_null(),
            "{}",
            CStr::from_ptr(error).to_string_lossy()
        );
        (*response).conn_ptr
    }
}

#[test]
fn sync_client_background_runtime_honors_the_worker_thread_count() {
    if !in_child("sync_client_background_runtime_honors_the_worker_thread_count") {
        return;
    }
    // Lazy, so the client resolves no address and starts no blocking-pool thread, which would
    // carry the same name.
    let bytes = request_to(1);
    unsafe {
        let response = create_client(
            bytes.as_ptr(),
            bytes.len(),
            &ClientType::SyncClient,
            None,
            None,
            0,
        );
        let client = assert_connected(response);
        assert_eq!(threads_named("Valkey-GLIDE ba"), WORKER_THREADS);
        close_client(client);
        free_connection_response(response as *mut ConnectionResponse);
    }
}

#[cfg(feature = "pool-support")]
#[test]
fn pool_runtime_honors_the_worker_thread_count() {
    if !in_child("pool_runtime_honors_the_worker_thread_count") {
        return;
    }
    let bytes = request_to(1);
    // No idle clients and no abandon monitor, so creating the pool builds its runtime and
    // connects to nothing.
    let pool_id = unsafe {
        glide_pool_create(
            1,
            0,
            300_000,
            1_000,
            0,
            bytes.as_ptr(),
            bytes.len(),
            &ClientType::SyncClient,
        )
    };
    assert!(pool_id > 0, "pool create failed: {pool_id}");
    assert_eq!(threads_named("glide-pool"), WORKER_THREADS);
    assert_eq!(glide_pool_destroy(pool_id as u64), 0);
}

unsafe extern "C-unwind" fn ignore_monitor_line(
    _: usize,
    _: f64,
    _: i64,
    _: *const u8,
    _: i64,
    _: *const u8,
    _: i64,
    _: *const u8,
    _: i64,
) {
}

#[test]
fn monitor_runtime_honors_the_worker_thread_count() {
    if !in_child("monitor_runtime_honors_the_worker_thread_count") {
        return;
    }
    // A monitor client connects at once, so a stand-in server answers every RESP2 command it
    // sends during the handshake and MONITOR with +OK, then stays open until the client closes.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut writer = socket.try_clone().unwrap();
        let mut lines = BufReader::new(socket).lines();
        // A command is an array header (`*N`) followed by N length and value line pairs.
        while let Some(Ok(header)) = lines.next() {
            let args: usize = header.trim_start_matches('*').parse().unwrap_or(0);
            for _ in 0..2 * args {
                lines.next();
            }
            if writer.write_all(b"+OK\r\n").is_err() {
                break;
            }
        }
    });
    let bytes = request_to(port);
    unsafe {
        let response = create_monitor_client(bytes.as_ptr(), bytes.len(), ignore_monitor_line);
        let client = assert_connected(response);
        assert_eq!(threads_named("Valkey-GLIDE mo"), WORKER_THREADS);
        close_monitor_client(client);
        free_connection_response(response as *mut ConnectionResponse);
    }
    server.join().unwrap();
}
