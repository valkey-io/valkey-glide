// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use glide_telemetry::{
    GlideOpenTelemetry, GlideOpenTelemetryConfigBuilder, GlideOpenTelemetrySignalsExporter,
};
use std::{fs, net::TcpListener, time::Duration};
use tempfile::tempdir;

#[tokio::test(flavor = "current_thread")]
async fn shutdown_exports_metrics_even_when_http_tracing_stalls() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let dir = tempdir().unwrap();
    let metrics_path = dir.path().join("metrics.json");
    let config = GlideOpenTelemetryConfigBuilder::default()
        .with_flush_interval(Duration::from_secs(60))
        .with_trace_exporter(
            GlideOpenTelemetrySignalsExporter::Http(format!("http://{addr}/v1/traces")),
            Some(100),
        )
        .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(
            metrics_path.clone(),
        ))
        .build();
    GlideOpenTelemetry::initialise(config).unwrap();
    GlideOpenTelemetry::new_span("shutdown-test").end();
    GlideOpenTelemetry::record_retry_attempt().unwrap();

    // Shutdown occupies the sole runtime thread while the HTTP exporter waits.
    GlideOpenTelemetry::shutdown();
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(metrics_path).unwrap()).unwrap();
    let retry = report["scope_metrics"][0]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|metric| metric["name"] == "glide.retry_attempts")
        .expect("metrics must be flushed before shutdown returns");
    assert_eq!(retry["data_points"][0]["value"].as_u64(), Some(1));
}
