/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{Level, init};
use std::{
    fs, panic,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

// Its own test binary: the logger and the panic hook are process-wide.
#[test]
fn panic_hook_logs_the_panic_and_its_location() {
    static PREVIOUS_HOOK_RAN: AtomicBool = AtomicBool::new(false);
    let dir = std::env::temp_dir().join(format!("glide-panic-hook-{}", std::process::id()));
    unsafe { std::env::set_var("GLIDE_LOG_DIR", &dir) };
    panic::set_hook(Box::new(|_| {
        PREVIOUS_HOOK_RAN.store(true, Ordering::SeqCst)
    }));
    init(Some(Level::Error), Some("panic.log"));

    let line = line!() + 1;
    let panicked = thread::spawn(|| panic!("boom from the panic hook test")).join();

    assert!(panicked.is_err());
    assert!(PREVIOUS_HOOK_RAN.load(Ordering::SeqCst));
    let logged: String = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(logged.contains("ERROR"), "{logged}");
    assert!(logged.contains("boom from the panic hook test"), "{logged}");
    assert!(logged.contains(&format!("{}:{line}:", file!())), "{logged}");

    // A panic raised by the logger itself, here a log file whose parent is a regular file,
    // must not block the hook, also for an event sent straight through `tracing`, as redis-rs
    // does, rather than through `log_*`.
    let not_a_dir = dir.join("not-a-dir");
    fs::write(&not_a_dir, "").unwrap();
    init(Some(Level::Error), not_a_dir.join("x.log").to_str());
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let _ = panic::catch_unwind(|| tracing::error!(target: "redis", "first line"));
        done.send(()).unwrap();
    });
    let result = finished.recv_timeout(Duration::from_secs(10));
    let _ = fs::remove_dir_all(&dir);
    if result.is_err() {
        // A failing assert would panic into the same stuck hook, so exit instead.
        eprintln!("a panic inside a log call blocked the panic hook");
        std::process::exit(1);
    }
}
