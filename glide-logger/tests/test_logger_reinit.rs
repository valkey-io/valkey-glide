/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{CURRENT_MAX_VERBOSITY, Level, init, log_error};
use std::{
    fs,
    sync::atomic::Ordering,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn failed_file_reconfiguration_keeps_the_active_logger() {
    let test_dir = std::env::temp_dir().join(format!(
        "glide_logger_reinit_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&test_dir).unwrap();
    let active_log = test_dir.join("active");
    let before_marker = "log before failed reconfiguration";
    let marker = "log after failed reconfiguration";

    init(Some(Level::Debug), active_log.to_str()).unwrap();
    let verbosity = CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed);
    log_error("test", before_marker);

    let blocker = test_dir.join("regular_file");
    fs::write(&blocker, b"not a directory").unwrap();
    let invalid_log = blocker.join("cannot-create");
    assert!(init(Some(Level::Error), invalid_log.to_str()).is_err());

    assert_eq!(CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed), verbosity);
    log_error("test", marker);
    let contents = fs::read_dir(&test_dir)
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
