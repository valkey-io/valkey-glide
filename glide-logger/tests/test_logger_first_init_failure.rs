/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{CURRENT_MAX_VERBOSITY, Level, init, level_may_be_enabled, log_warn};
use std::{
    fs,
    sync::atomic::Ordering,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn failed_first_file_init_restores_warn_console_logging() {
    let test_dir = std::env::temp_dir().join(format!(
        "glide_logger_first_failure_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&test_dir).unwrap();
    let blocker = test_dir.join("regular_file");
    fs::write(&blocker, b"not a directory").unwrap();
    let invalid_log = blocker.join("cannot-create");

    assert!(init(Some(Level::Trace), invalid_log.to_str()).is_err());
    assert_eq!(CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed), 2);
    assert!(level_may_be_enabled(tracing::Level::WARN));
    assert!(!level_may_be_enabled(tracing::Level::INFO));
    log_warn("test", "fallback console remains available");
}
