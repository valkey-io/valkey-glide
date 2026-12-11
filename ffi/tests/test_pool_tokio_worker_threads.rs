// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// `GLIDE_TOKIO_WORKER_THREADS` is read from the process environment, and the pool runtime is
// built once per process, so this test has a binary of its own.
// It counts threads by name through /proc, so it runs on Linux only.
#![cfg(target_os = "linux")]

use glide_core::connection_request::{ConnectionRequest, NodeAddress};
use glide_ffi::*;
use protobuf::Message;
use std::time::{Duration, Instant};

const POOL_THREAD_NAME: &str = "glide-pool";

fn pool_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
        .filter(|name| name.trim_end() == POOL_THREAD_NAME)
        .count()
}

#[test]
fn pool_runtime_honors_the_worker_thread_count() {
    // SAFETY: this binary runs no other test, so nothing reads the environment concurrently.
    unsafe { std::env::set_var("GLIDE_TOKIO_WORKER_THREADS", "3") };
    let mut request = ConnectionRequest::new();
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    request.addresses.push(address);
    let bytes = request.write_to_bytes().unwrap();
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
    // Each worker names itself once it starts, which can be just after the runtime is built.
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool_threads() < 3 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(pool_threads(), 3);
    assert_eq!(glide_pool_destroy(pool_id as u64), 0);
}
