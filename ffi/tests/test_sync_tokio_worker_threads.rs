// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// `GLIDE_TOKIO_WORKER_THREADS` is read from the process environment, and
// test_tokio_worker_threads.rs sets a different value, so this test has a binary of its own.
// It counts threads by name through /proc, so it runs on Linux only.
#![cfg(target_os = "linux")]

use glide_core::connection_request::{ConnectionRequest, NodeAddress};
use glide_ffi::*;
use protobuf::Message;
use std::ffi::CStr;
use std::time::{Duration, Instant};

/// "Valkey-GLIDE background" as Linux stores it: thread names are cut to 15 bytes.
const BACKGROUND_THREAD_NAME: &str = "Valkey-GLIDE ba";

fn background_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
        .filter(|name| name.trim_end() == BACKGROUND_THREAD_NAME)
        .count()
}

#[test]
fn sync_client_background_runtime_honors_the_worker_thread_count() {
    // SAFETY: this binary runs no other test, so nothing reads the environment concurrently.
    unsafe { std::env::set_var("GLIDE_TOKIO_WORKER_THREADS", "3") };
    // Lazy, so the client resolves no address and starts no blocking-pool thread, which would
    // carry the same name.
    let mut request = ConnectionRequest::new();
    request.lazy_connect = true;
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    request.addresses.push(address);
    let bytes = request.write_to_bytes().unwrap();
    unsafe {
        let response = create_client(
            bytes.as_ptr(),
            bytes.len(),
            &ClientType::SyncClient,
            None,
            None,
            0,
        );
        let (client, error) = ((*response).conn_ptr, (*response).connection_error_message);
        assert!(
            error.is_null(),
            "{}",
            CStr::from_ptr(error).to_string_lossy()
        );
        // Each worker names itself once it starts, which can be just after the runtime is built.
        let deadline = Instant::now() + Duration::from_secs(5);
        while background_threads() < 3 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(background_threads(), 3);
        close_client(client);
        free_connection_response(response as *mut ConnectionResponse);
    }
}
