/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use glide_logger::{CURRENT_MAX_VERBOSITY, Level, try_init};
use std::{fs, sync::atomic::Ordering};
use tracing_subscriber::util::SubscriberInitExt;

mod common;

use common::TempDir;

#[test]
fn host_owned_subscriber_does_not_turn_a_valid_file_path_into_an_init_error() {
    tracing_subscriber::registry().try_init().unwrap();
    let test_dir = TempDir::new("glide_logger_host_subscriber");
    let valid_log = test_dir.path().join("application");

    try_init(Some(Level::Debug), valid_log.to_str()).unwrap();
    assert_eq!(CURRENT_MAX_VERBOSITY.load(Ordering::Relaxed), 4);

    let blocker = test_dir.path().join("regular_file");
    fs::write(&blocker, b"not a directory").unwrap();
    let invalid_log = blocker.join("cannot-create");
    assert!(try_init(Some(Level::Error), invalid_log.to_str()).is_err());
}
