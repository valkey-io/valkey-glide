// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! `glide.timeout_errors` counts a scope command that times out through `glide_scope_execute`.
//!
//! The FFI races the timeout watchdog against the command, whose connection applies the same request
//! timeout. The watchdog registers first, so it often wins (usually on Linux, about one time in five on
//! macOS), and its arm must count the timeout too. Enough timeouts run that the test fails without that
//! with near certainty on either platform.
//!
//! A file of its own because OpenTelemetry is initialised once per process.

use glide_core::connection_request::{ConnectionRequest, NodeAddress};
use glide_core::errors::RequestErrorType;
use glide_core::{
    GlideOpenTelemetry, GlideOpenTelemetryConfigBuilder, GlideOpenTelemetrySignalsExporter,
};
use glide_ffi::*;
use protobuf::Message;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUTS: u64 = 20;
const REQUEST_TIMEOUT_MS: u64 = 200;
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// A standalone server on a free port, stopped on drop.
struct Server {
    process: Child,
    port: u16,
}

impl Server {
    fn start() -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let process = Command::new("valkey-server")
            .args([
                "--port",
                &port.to_string(),
                "--save",
                "",
                "--appendonly",
                "no",
            ])
            .stdout(Stdio::null())
            .spawn()
            .expect("valkey-server on PATH");
        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "valkey-server did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self { process, port }
    }

    /// Sends a command on a fresh connection, which has no timeout, and returns its one-line reply.
    fn command(&self, args: &[&str]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let mut request = format!("*{}\r\n", args.len());
        for arg in args {
            request += &format!("${}\r\n{arg}\r\n", arg.len());
        }
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        reply
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn metrics_file() -> PathBuf {
    let file = std::env::temp_dir().join(format!(
        "glide-scope-timeout-metric-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&file);
    GlideOpenTelemetry::initialise(
        GlideOpenTelemetryConfigBuilder::default()
            .with_flush_interval(FLUSH_INTERVAL)
            .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(file.clone()))
            .build(),
    )
    .unwrap();
    file
}

/// The last value exported for `glide.timeout_errors`, a cumulative counter, or 0 if none was exported.
fn exported_timeout_errors(file: &PathBuf) -> u64 {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .flat_map(|json| {
            json["scope_metrics"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|scope| scope["metrics"].as_array().into_iter().flatten().cloned())
                .collect::<Vec<_>>()
        })
        .filter(|metric| metric["name"] == "glide.timeout_errors")
        .filter_map(|metric| metric["data_points"][0]["value"].as_u64())
        .next_back()
        .unwrap_or(0)
}

/// A GET in the wire format `glide_scope_execute` reads.
fn serialized_get() -> Vec<u8> {
    let (name, key) = (b"GET", b"timeout-metric");
    [
        &(name.len() as u32).to_le_bytes()[..],
        name,
        &1u32.to_le_bytes(),
        &(key.len() as u32).to_le_bytes(),
        key,
    ]
    .concat()
}

#[test]
fn a_scope_command_timed_out_by_the_watchdog_is_counted() {
    let file = metrics_file();
    let server = Server::start();

    let mut request = ConnectionRequest::new();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = server.port.into();
    request.addresses.push(address);
    request.request_timeout = REQUEST_TIMEOUT_MS as u32;
    let request = request.write_to_bytes().unwrap();

    let pool_id = unsafe {
        glide_pool_create(
            1,
            0,
            300_000,
            REQUEST_TIMEOUT_MS,
            0,
            request.as_ptr(),
            request.len(),
            &ClientType::SyncClient,
        )
    };
    assert!(pool_id > 0, "pool create failed: {pool_id}");
    let pool_id = pool_id as u64;
    let lease = glide_pool_acquire_blocking(pool_id, 5_000);
    assert!(lease > 0, "pool acquire failed: {lease}");
    let client = unsafe { glide_pool_lease_client(pool_id, lease as u64, std::ptr::null_mut()) };
    assert!(!client.is_null());
    let client_id = client as u64;

    let acquired = unsafe {
        glide_scope_acquire_blocking(client_id, request.as_ptr(), request.len(), false, 0, 5_000)
    };
    let scope_id = unsafe {
        assert!((*acquired).command_error.is_null(), "scope acquire failed");
        (*(*acquired).response).int_value as u64
    };
    unsafe { free_command_result(acquired) };

    let get = serialized_get();
    let before = exported_timeout_errors(&file);
    for _ in 0..TIMEOUTS {
        let pause = (REQUEST_TIMEOUT_MS * 2).to_string();
        assert_eq!(
            server.command(&["CLIENT", "PAUSE", &pause, "ALL"]),
            "+OK\r\n"
        );
        let result = unsafe { glide_scope_execute(scope_id, get.as_ptr(), get.len()) };
        unsafe {
            let error = (*result).command_error;
            assert!(!error.is_null(), "the GET succeeded during the pause");
            assert!(
                matches!((*error).command_error_type, RequestErrorType::Timeout),
                "the GET failed by other than a timeout"
            );
            free_command_result(result);
        }
        // Blocks until the pause ends.
        assert_eq!(server.command(&["PING"]), "+PONG\r\n");
    }

    // Every count is recorded before its command returns, so a doubled count still fails the assert.
    let deadline = Instant::now() + Duration::from_secs(5);
    while exported_timeout_errors(&file) < before + TIMEOUTS && Instant::now() < deadline {
        std::thread::sleep(FLUSH_INTERVAL);
    }
    assert_eq!(exported_timeout_errors(&file) - before, TIMEOUTS);

    assert_eq!(glide_scope_release(scope_id, client_id), 0);
    unsafe { glide_pool_release_client_ref(client) };
    glide_pool_release(pool_id, lease as u64);
    glide_pool_destroy(pool_id);
}
