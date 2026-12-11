// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Kept in its own test binary: the test sets process environment variables that
//! `socket_listener_pool_size()` reads.

use glide_core::worker_pool::socket_listener_pool_size;

#[test]
fn pool_size_falls_back_to_glide_tokio_worker_threads() {
    // 9 is above the default cap of 8, so the CPU-count default cannot give it.
    // SAFETY: this binary runs no other test, so nothing reads the environment concurrently.
    unsafe {
        std::env::remove_var("GLIDE_SOCKET_LISTENER_WORKERS");
        std::env::set_var("GLIDE_TOKIO_WORKER_THREADS", "9");
    }
    assert_eq!(socket_listener_pool_size(), 9);
}
