/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{CURRENT_MAX_VERBOSITY, Level, init, level_may_be_enabled, log_warn};
use std::{fs, sync::atomic::Ordering};

mod common;

use common::TempDir;

#[test]
fn failed_first_file_init_restores_warn_console_logging() {
    let test_dir = TempDir::new("glide_logger_first_failure");
    let blocker = test_dir.path().join("regular_file");
    fs::write(&blocker, b"not a directory").unwrap();
    let invalid_log = blocker.join("cannot-create");

    assert!(init(Some(Level::Trace), invalid_log.to_str()).is_err());
    assert_eq!(CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed), 2);
    assert!(level_may_be_enabled(tracing::Level::WARN));
    assert!(!level_may_be_enabled(tracing::Level::INFO));
    log_warn("test", "fallback console remains available");
}
