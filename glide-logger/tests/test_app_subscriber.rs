/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
// Its own test binary: the application's subscriber has to be the process's global subscriber,
// installed before GLIDE's `init`, and a process can set that only once.
use glide_logger::{Level, init, log_trace_lazy, log_with_fields};
use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing_subscriber::{filter, layer::Context, prelude::*};

/// Records the fields of every event the application's filter lets through.
struct Recorder(Arc<Mutex<Vec<Map<String, Value>>>>);

struct FieldsVisitor(Map<String, Value>);

impl Visit for FieldsVisitor {
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().into(), value.into());
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().into(), format!("{value:?}").into());
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut visitor = FieldsVisitor(Map::new());
        event.record(&mut visitor);
        self.0.lock().unwrap().push(visitor.0);
    }
}

#[test]
fn application_subscriber_gets_what_its_filter_enables_whatever_glide_level() {
    let events = Arc::new(Mutex::new(Vec::new()));
    // Accepts WARN and ERROR events only when they carry an `address` field, and every INFO, DEBUG
    // and TRACE event.
    tracing_subscriber::registry()
        .with(
            Recorder(events.clone()).with_filter(filter::filter_fn(|meta| {
                meta.fields().field("address").is_some() || *meta.level() > tracing::Level::WARN
            })),
        )
        .init();
    init(Some(Level::Off), None);

    log_with_fields!(
        WARN,
        "connection creation",
        "Failed connecting",
        address = "127.0.0.1:6379",
        attempts = 3_u64
    );
    log_with_fields!(
        ERROR,
        "connection creation",
        "Gave up",
        address = "127.0.0.1:6379"
    );
    log_with_fields!(
        DEBUG,
        "connection creation",
        "Retrying",
        address = "127.0.0.1:6379"
    );
    log_trace_lazy!("connection creation", "Connected");

    let events = events.lock().unwrap();
    assert_eq!(events.len(), 4, "Events: {events:?}");
    assert_eq!(events[0]["address"], "127.0.0.1:6379");
    assert_eq!(events[0]["attempts"], 3);
}
