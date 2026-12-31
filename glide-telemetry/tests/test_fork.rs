// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

#![cfg(unix)]

use glide_telemetry::{
    GlideOpenTelemetry, GlideOpenTelemetryConfigBuilder, GlideOpenTelemetrySignalsExporter,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const CHILD_SPAN: &str = "Forked_Child_Span";

/// Answer each OTLP/HTTP request on `stream` with 200 and pass its body on.
fn serve(stream: TcpStream, bodies: mpsc::Sender<Vec<u8>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let _ = bodies.send(body);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    }
}

/// `fork()` copies only the calling thread, so a child left with the parent's
/// pipeline queues what it records and exports none of it. The OTLP exporter
/// also loses the runtime its parent ran it on.
#[test]
fn forked_child_exports_its_own_spans_and_metrics() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, bodies) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let send = send.clone();
            std::thread::spawn(move || serve(stream, send));
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let metrics = dir.path().join("metrics.json");

    // As in the bindings, the parent initialises on a runtime running on its
    // own thread, and its OTLP exporter runs there.
    let (ready_send, ready) = mpsc::channel();
    let config = GlideOpenTelemetryConfigBuilder::default()
        .with_flush_interval(Duration::from_millis(100))
        .with_trace_exporter(
            GlideOpenTelemetrySignalsExporter::Http(format!("http://{addr}/v1/traces")),
            Some(100),
        )
        .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(metrics.clone()))
        .build();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            GlideOpenTelemetry::initialise(config).unwrap();
            ready_send.send(()).unwrap();
            std::future::pending::<()>().await
        });
    });
    ready.recv_timeout(Duration::from_secs(10)).unwrap();

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let exported = std::panic::catch_unwind(|| {
            GlideOpenTelemetry::new_span(CHILD_SPAN).end();
            GlideOpenTelemetry::record_scope_release().unwrap();
            GlideOpenTelemetry::shutdown();
            std::fs::read_to_string(&metrics)
                .unwrap_or_default()
                .contains("glide.scope.releases")
        });
        unsafe { libc::_exit(if matches!(exported, Ok(true)) { 0 } else { 1 }) };
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            panic!("forked child did not exit within 30 s and was killed");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "the forked child's metrics were not exported (raw wait status {status})"
    );
    let span_exported = std::iter::from_fn(|| {
        bodies
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    })
    .any(|body| {
        body.windows(CHILD_SPAN.len())
            .any(|w| w == CHILD_SPAN.as_bytes())
    });
    assert!(span_exported, "the forked child's span was not exported");
}
