/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{Level, try_init};
use std::fs;

mod common;

use common::TempDir;

#[test]
#[allow(deprecated)]
fn deprecated_init_returns_the_active_level_when_the_log_file_cannot_be_created() {
    let test_dir = TempDir::new("glide_logger_deprecated_init");
    try_init(Some(Level::Debug), None).unwrap();

    let blocker = test_dir.path().join("regular_file");
    fs::write(&blocker, b"not a directory").unwrap();
    let invalid_log = blocker.join("cannot-create");

    let level = glide_logger::init(Some(Level::Error), invalid_log.to_str());
    assert!(matches!(level, Level::Debug), "got {level:?}");
}
