// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! `glide.timeout_errors` counts every command that fails because its request timeout elapsed.
//!
//! A command with a request timeout races two timers of the same length: the timeout watchdog and the
//! connection's own response timeout. Whichever fires first fails the command, and the counter must not
//! depend on which one that was. On macOS the connection's timer usually wins (the watchdog thread wakes
//! later under timer coalescing), so before the fix the multiplexed test counted few or none of the
//! timeouts there. Commands on a scope connection time out through a timer of their own, and are counted
//! too.
//!
//! A file of its own because OpenTelemetry is initialised once per process. The counter is shared by the
//! tests here, so each runs serially and asserts on how far the counter moved during it.

mod constants;
mod utilities;

use glide_core::client::{AuthGeneration, Client};
use glide_telemetry::{
    GlideOpenTelemetry, GlideOpenTelemetryConfigBuilder, GlideOpenTelemetrySignalsExporter,
};
use redis::aio::MultiplexedConnection;
use redis::{GlideConnectionOptions, RedisConnectionInfo};
use rstest::rstest;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use utilities::*;

const TIMEOUTS: u64 = 5;
const REQUEST_TIMEOUT_MS: u32 = 200;
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// The file the metrics are exported to, OpenTelemetry being initialised on the first call.
fn metrics_file() -> &'static Path {
    static FILE: OnceLock<PathBuf> = OnceLock::new();
    FILE.get_or_init(|| {
        let file =
            std::env::temp_dir().join(format!("glide-timeout-metric-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        GlideOpenTelemetry::initialise(
            GlideOpenTelemetryConfigBuilder::default()
                .with_flush_interval(FLUSH_INTERVAL)
                .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(file.clone()))
                .build(),
        )
        .unwrap();
        file
    })
}

/// `glide.timeout_errors` in each export so far, oldest first: a cumulative counter, 0 until it first
/// moves.
fn timeout_error_exports() -> Vec<u64> {
    std::fs::read_to_string(metrics_file())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .map(|json| {
            json["scope_metrics"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|scope| scope["metrics"].as_array().into_iter().flatten())
                .find(|metric| metric["name"] == "glide.timeout_errors")
                .and_then(|metric| metric["data_points"][0]["value"].as_u64())
                .unwrap_or(0)
        })
        .collect()
}

/// How far `glide.timeout_errors` moved while `timeouts` ran. Each test ends on an export collected after
/// its last count, so the last export already holds every earlier count. Every count is recorded before
/// its command returns, so the second export after `timeouts` was collected after all of them: a late
/// doubled count still fails the assert.
async fn timeouts_counted_during(timeouts: impl std::future::Future<Output = ()>) -> u64 {
    let before = timeout_error_exports().last().copied().unwrap_or(0);
    timeouts.await;
    let wanted = timeout_error_exports().len() + 2;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let exports = timeout_error_exports();
        if exports.len() >= wanted {
            return exports[exports.len() - 1] - before;
        }
        assert!(Instant::now() < deadline, "the exporter stopped exporting");
        tokio::time::sleep(FLUSH_INTERVAL).await;
    }
}

/// A standalone server, a client to it with a short request timeout, and a raw connection to it with no
/// response timeout of its own.
async fn server_client_and_connection() -> (BackingServer, Client, MultiplexedConnection) {
    metrics_file();
    let server = BackingServer::Standalone(Some(RedisServer::new(ServerType::Tcp { tls: false })));
    let client = create_client(
        &server,
        TestConfiguration {
            request_timeout: Some(REQUEST_TIMEOUT_MS),
            ..Default::default()
        },
    )
    .await;
    let BackingServer::Standalone(Some(redis_server)) = &server else {
        unreachable!("a standalone server was just started")
    };
    let connection = redis::Client::open(redis::ConnectionInfo {
        addr: redis_server.get_client_addr(),
        redis: RedisConnectionInfo::default(),
    })
    .unwrap()
    .get_multiplexed_async_connection(GlideConnectionOptions::default())
    .await
    .unwrap();
    (server, client, connection)
}

/// The server stops answering for longer than the request timeout; the pause's own reply comes first.
async fn pause_server(client: &mut Client) {
    let mut pause = redis::cmd("CLIENT");
    pause.arg("PAUSE").arg(REQUEST_TIMEOUT_MS * 2).arg("ALL");
    client.send_command(&mut pause, None).await.unwrap();
}

/// Waits for the pause to end with a PING on `connection`, which can't time out and move the counter.
async fn wait_out_pause(connection: &mut MultiplexedConnection) {
    let _: String = redis::cmd("PING").query_async(connection).await.unwrap();
}

#[rstest]
#[serial_test::serial]
#[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
fn every_request_timeout_is_counted_whichever_timer_fires_first() {
    block_on_all(async {
        let (_server, mut client, mut connection) = server_client_and_connection().await;

        let counted = timeouts_counted_during(async {
            for _ in 0..TIMEOUTS {
                pause_server(&mut client).await;
                let mut get = redis::cmd("GET");
                get.arg("timeout-metric");
                let err = client.send_command(&mut get, None).await.unwrap_err();
                assert!(err.is_timeout(), "{err}");
                wait_out_pause(&mut connection).await;
            }
        })
        .await;

        assert_eq!(counted, TIMEOUTS);
    });
}

/// Sends GETs on a scope connection while the server is paused, and asserts each times out and is
/// counted. A `response_timeout` of its own on the command races the request timeout
/// `send_command_on_connection` applies, and fails the command first when shorter.
#[rstest]
#[case::request_timeout(None)]
#[case::shorter_response_timeout(Some(Duration::from_millis(u64::from(REQUEST_TIMEOUT_MS) / 4)))]
#[serial_test::serial]
#[timeout(SHORT_STANDALONE_TEST_TIMEOUT)]
fn a_timeout_on_a_scope_connection_is_counted(#[case] response_timeout: Option<Duration>) {
    block_on_all(async {
        // The raw connection stands in for a scoped one, which also has no response timeout of its own.
        let (_server, mut client, mut scope_connection) = server_client_and_connection().await;
        let mut auth_generation = AuthGeneration::NEVER;

        let counted = timeouts_counted_during(async {
            for _ in 0..TIMEOUTS {
                pause_server(&mut client).await;
                let mut get = redis::cmd("GET");
                get.arg("timeout-metric");
                get.set_response_timeout(response_timeout);
                let err = client
                    .send_command_on_connection(
                        &get,
                        &mut scope_connection,
                        &mut auth_generation,
                        false,
                    )
                    .await
                    .unwrap_err();
                assert!(err.is_timeout(), "{err}");
                wait_out_pause(&mut scope_connection).await;
            }
        })
        .await;

        assert_eq!(counted, TIMEOUTS);
    });
}
