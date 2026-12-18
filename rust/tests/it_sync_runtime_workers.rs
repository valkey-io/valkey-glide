// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// `GLIDE_TOKIO_WORKER_THREADS` is read from the process environment when the shared sync runtime
// is first built, so the test runs its check in a child copy of this binary started with the
// variable set, and never writes the environment of a running process.
#![cfg(feature = "sync")]

use std::process::Command;

/// Set only in the child process that runs the check.
const IN_CHILD: &str = "GLIDE_TEST_IN_CHILD";

#[test]
fn sync_runtime_honors_the_worker_thread_count() {
    if std::env::var_os(IN_CHILD).is_some() {
        // 7 differs from the CPU count of the usual 2-, 4- and 8-CPU hosts, so Tokio's own
        // default cannot pass this test.
        let workers = glide::sync::block_on(async {
            tokio::runtime::Handle::current().metrics().num_workers()
        });
        assert_eq!(workers, 7);
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["sync_runtime_honors_the_worker_thread_count", "--exact"])
        .env(IN_CHILD, "1")
        .env("GLIDE_TOKIO_WORKER_THREADS", "7")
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
