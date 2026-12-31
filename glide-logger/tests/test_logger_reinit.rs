/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{CURRENT_MAX_VERBOSITY, Level, log_error, try_init};
use std::{fs, sync::atomic::Ordering};

mod common;

use common::TempDir;

#[test]
fn failed_file_reconfiguration_keeps_the_active_logger() {
    let test_dir = TempDir::new("glide_logger_reinit");
    let active_log = test_dir.path().join("active");
    let before_marker = "log before failed reconfiguration";
    let marker = "log after failed reconfiguration";

    try_init(Some(Level::Debug), active_log.to_str()).unwrap();
    let verbosity = CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed);
    log_error("test", before_marker);

    let blocker = test_dir.path().join("regular_file");
    fs::write(&blocker, b"not a directory").unwrap();
    let invalid_log = blocker.join("cannot-create");
    assert!(try_init(Some(Level::Error), invalid_log.to_str()).is_err());

    assert_eq!(CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed), verbosity);
    log_error("test", marker);
    let contents = fs::read_dir(test_dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("active"))
        })
        .map(|path| fs::read_to_string(path).unwrap())
        .collect::<String>();
    assert!(
        contents.contains(before_marker) && contents.contains(marker),
        "active log contents: {contents}"
    );
}
