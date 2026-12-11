// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// `GLIDE_TOKIO_WORKER_THREADS` is read from the process environment when the shared sync runtime
// is first built, so this test has a binary of its own.
#![cfg(feature = "sync")]

#[test]
fn sync_runtime_honors_the_worker_thread_count() {
    // 7 differs from the CPU count of the usual 2-, 4- and 8-CPU hosts, so Tokio's own default
    // cannot pass this test.
    // SAFETY: this binary runs no other test, so nothing reads the environment concurrently.
    unsafe { std::env::set_var("GLIDE_TOKIO_WORKER_THREADS", "7") };
    let workers =
        glide::sync::block_on(async { tokio::runtime::Handle::current().metrics().num_workers() });
    assert_eq!(workers, 7);
}
