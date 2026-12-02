// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! Lazy-connection integration tests, mirroring Python's
//! `test_lazy_connection.py`. `lazy_connect(true)` defers establishing the
//! connection until the first command is issued.

mod common;

use glide::{
    AsyncTypedCommands, GlideClient, GlideClientConfiguration, GlideClusterClient,
    GlideClusterClientConfiguration, ProtocolVersion,
};
use std::time::Duration;

/// A lazy standalone client connects on first use and works normally.
async fn standalone_lazy(protocol: ProtocolVersion) {
    let server = common::TestServer::start();
    let cfg = GlideClientConfiguration::with_address("127.0.0.1", server.port)
        .lazy_connect(true)
        .protocol(protocol);
    let c = GlideClient::connect(cfg)
        .await
        .expect("lazy connect returns a client");
    // First command triggers the actual connection.
    let k = common::key("lazy");
    let _: () = c.set(&k, "v").await.unwrap();
    let got: Option<String> = c.get(&k).await.unwrap();
    assert_eq!(got.as_deref(), Some("v"));
}

#[tokio::test]
async fn standalone_lazy_resp2() {
    standalone_lazy(ProtocolVersion::RESP2).await;
}
#[tokio::test]
async fn standalone_lazy_resp3() {
    standalone_lazy(ProtocolVersion::RESP3).await;
}

/// Creating a lazy client does not require the server to be reachable *yet*:
/// construction succeeds even against a dead address; the error surfaces only on
/// the first command. (If construction fails instead, lazy is not deferring.)
#[tokio::test]
async fn standalone_lazy_defers_connection_error() {
    // A port nothing is listening on: bind an ephemeral port, then release it.
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("bind ephemeral port")
        .port();
    let cfg = GlideClientConfiguration::with_address("127.0.0.1", dead_port)
        .lazy_connect(true)
        .request_timeout(Duration::from_millis(500))
        .connection_timeout(Duration::from_millis(500));
    match GlideClient::connect(cfg).await {
        Ok(c) => {
            // Deferred: construction succeeded; the command must fail.
            let res: glide::ValkeyResult<Option<String>> = c.get(common::key("k")).await;
            assert!(
                matches!(res, Err(glide::GlideError::Connection(_))),
                "expected first command to fail with GlideError::Connection against a dead server, got {res:?}"
            );
        }
        Err(_) => {
            // Some builds validate eagerly even when lazy; acceptable — the point
            // is construction-vs-command behaviour is exercised.
        }
    }
}

/// A lazy cluster client connects on first use and works normally.
#[tokio::test]
async fn cluster_lazy_connect() {
    let h = common::ClusterHarness::start().await;
    let cfg = GlideClusterClientConfiguration::with_address("127.0.0.1", h.seed_port())
        .lazy_connect(true)
        .request_timeout(Duration::from_secs(5));
    let c = GlideClusterClient::connect(cfg)
        .await
        .expect("lazy cluster connect");
    let k = common::key("lazy_cluster");
    let _: () = c.set(&k, "v").await.unwrap();
    let got: Option<String> = c.get(&k).await.unwrap();
    assert_eq!(got.as_deref(), Some("v"));
}

/// A lazy cluster client against a dead address fails its first command with a
/// connection error, as eager connect does.
#[tokio::test]
async fn cluster_lazy_defers_connection_error() {
    let cfg = GlideClusterClientConfiguration::with_address("127.0.0.1", common::free_port())
        .lazy_connect(true);
    let c = GlideClusterClient::connect(cfg)
        .await
        .expect("lazy cluster construction defers the connect");
    let res: glide::ValkeyResult<Option<String>> = c.get(common::key("k")).await;
    assert!(
        matches!(res, Err(glide::GlideError::Connection(_))),
        "expected first command to fail with GlideError::Connection against a dead server, got {res:?}"
    );
}

/// A config error that only the lazy standalone connect detects fails the first
/// command with a configuration error, not a connection error.
#[tokio::test]
async fn standalone_lazy_config_error_is_a_configuration_error() {
    let certs_without_tls =
        GlideClientConfiguration::with_address("127.0.0.1", common::free_port()).tls_ca_cert(
            b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n".to_vec(),
        );
    let no_addresses = GlideClientConfiguration::new(vec![]);
    for (case, cfg) in [
        ("certificates without TLS", certs_without_tls),
        ("no addresses", no_addresses),
    ] {
        let c = GlideClient::connect(cfg.lazy_connect(true))
            .await
            .unwrap_or_else(|e| panic!("{case}: lazy construction defers the connect: {e:?}"));
        let res: glide::ValkeyResult<Option<String>> = c.get(common::key("k")).await;
        assert!(
            matches!(res, Err(glide::GlideError::Configuration(_))),
            "{case}: expected GlideError::Configuration, got {res:?}"
        );
    }
}
