// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! `socket_listener_pool_size()` reads the process environment, so the test runs its check in a
//! child copy of this binary started with the variables it needs, and never writes the
//! environment of a running process.

use glide_core::worker_pool::socket_listener_pool_size;
use std::process::Command;

/// Set only in the child process that runs the check.
const IN_CHILD: &str = "GLIDE_TEST_IN_CHILD";

#[test]
fn pool_size_falls_back_to_glide_tokio_worker_threads() {
    if std::env::var_os(IN_CHILD).is_some() {
        // 9 is above the default cap of 8, so the CPU-count default cannot give it.
        assert_eq!(socket_listener_pool_size(), 9);
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "pool_size_falls_back_to_glide_tokio_worker_threads",
            "--exact",
        ])
        .env(IN_CHILD, "1")
        .env("GLIDE_TOKIO_WORKER_THREADS", "9")
        .env_remove("GLIDE_SOCKET_LISTENER_WORKERS")
        .output()
        .unwrap();
    // A renamed test would make the child run nothing and still exit 0.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
