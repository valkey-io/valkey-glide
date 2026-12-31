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
    // A run that was killed with the same process id must not leave a log line behind for us.
    let _ = fs::remove_dir_all(&dir);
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
    assert!(
        logged
            .lines()
            .any(|l| l.contains("ERROR") && l.contains("boom from the panic hook test")),
        "{logged}"
    );
    assert!(logged.contains(&format!("{}:{line}:", file!())), "{logged}");

    // With a log file that can't be created (its parent is a regular file), a panic raised by
    // the logger itself, here for an event sent straight through `tracing` as redis-rs does,
    // must not block the hook, also while another thread runs `init`, and an unrelated panic
    // must still unwind instead of aborting.
    static STOP_INIT: AtomicBool = AtomicBool::new(false);
    let not_a_dir = dir.join("not-a-dir");
    fs::write(&not_a_dir, "").unwrap();
    let file = not_a_dir.join("x.log");
    init(Some(Level::Error), file.to_str());
    let reinit = thread::spawn(move || {
        while !STOP_INIT.load(Ordering::SeqCst) {
            init(Some(Level::Error), file.to_str());
        }
    });
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let logger_panics = (0..1000)
            .filter(|_| {
                panic::catch_unwind(|| tracing::error!(target: "redis", "first line")).is_err()
            })
            .count();
        let unrelated_unwound = panic::catch_unwind(|| panic!("unrelated panic")).is_err();
        done.send((logger_panics, unrelated_unwound)).unwrap();
    });
    let result = finished.recv_timeout(Duration::from_secs(10));
    STOP_INIT.store(true, Ordering::SeqCst);
    if result.is_ok() {
        reinit.join().unwrap();
    }
    let _ = fs::remove_dir_all(&dir);
    if result.is_err() {
        // A failing assert would panic into the same stuck hook, so exit instead.
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            b"a panic raised by the logger blocked the panic hook\n",
        );
        std::process::exit(1);
    }
    let (logger_panics, unrelated_unwound) = result.unwrap();
    assert_eq!(logger_panics, 1000);
    assert!(unrelated_unwound);
}
