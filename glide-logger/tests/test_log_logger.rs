/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
// Its own test binary: the application's `log` logger has to be set before GLIDE's `init`, and a
// process can set that only once.
use glide_logger::{Level, init, level_may_be_enabled};
use tracing_log::log::{Log, Metadata, Record, set_logger};

struct NoLogs;

impl Log for NoLogs {
    fn enabled(&self, _: &Metadata) -> bool {
        false
    }
    fn log(&self, _: &Record) {}
    fn flush(&self) {}
}

#[test]
fn glide_keeps_its_level_when_the_application_set_only_a_log_logger() {
    set_logger(&NoLogs).unwrap();
    init(Some(Level::Warn), None);

    assert!(level_may_be_enabled(tracing::Level::WARN));
    assert!(!level_may_be_enabled(tracing::Level::DEBUG));
}
