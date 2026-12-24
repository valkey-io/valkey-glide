// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use glide_telemetry::{
    GlideOpenTelemetry, GlideOpenTelemetryConfigBuilder, GlideOpenTelemetrySignalsExporter,
};
use std::{net::TcpListener, sync::mpsc, thread, time::Duration};

#[test]
fn http_traces_and_metrics_shutdown_share_a_deadline_on_a_current_thread_runtime() {
    let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = endpoint.local_addr().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let worker = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let config = GlideOpenTelemetryConfigBuilder::default()
                .with_flush_interval(Duration::from_secs(60))
                .with_trace_exporter(
                    GlideOpenTelemetrySignalsExporter::Http(format!("http://{addr}/v1/traces")),
                    Some(100),
                )
                .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::Http(format!(
                    "http://{addr}/v1/metrics"
                )))
                .build();
            GlideOpenTelemetry::initialise(config).unwrap();
            GlideOpenTelemetry::new_span("shutdown-test").end();
            GlideOpenTelemetry::record_retry_attempt().unwrap();
            ready_tx.send(()).unwrap();

            // Calling shutdown synchronously occupies the only Tokio thread.
            GlideOpenTelemetry::shutdown();
            done_tx.send(()).unwrap();
        });
    });

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("HTTP exporter should initialize");
    done_rx
        .recv_timeout(Duration::from_secs(8))
        .expect("shutdown should return even when the reader cannot make progress");
    worker.join().unwrap();
}
