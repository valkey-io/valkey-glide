// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Insecure TLS on a Linux host with no system CA certificates.
//!
//! Insecure TLS never verifies the server, so it must not need the system CA
//! store, which the Linux platform verifier fails without. The test points
//! `SSL_CERT_FILE` and `SSL_CERT_DIR` at empty locations, which replace the
//! system store, and those variables apply to the whole process, so the test
//! has a binary of its own.

#![cfg(target_os = "linux")]

mod constants;
mod utilities;

use crate::utilities::{
    RedisServer, TestConfiguration, assert_connected, block_on_all, create_connection_request,
};
use glide_core::client::StandaloneClient;
use std::time::{Duration, Instant};

#[test]
fn insecure_tls_with_a_ca_connects_without_system_ca_certificates() {
    let empty = tempfile::tempdir().expect("Failed to create temp dir");
    let empty_file = empty.path().join("empty.pem");
    std::fs::write(&empty_file, b"").expect("Failed to write empty CA file");
    // SAFETY: the only test in this binary, and nothing has read the variables yet.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &empty_file);
        std::env::set_var("SSL_CERT_DIR", empty.path());
    }

    block_on_all(async move {
        let server = RedisServer::new_with_tls(true, None);
        let server_addr = server.get_client_addr();
        // The TLS readiness helper needs the system store, so wait for the port.
        let redis::ConnectionAddr::TcpTls { host, port, .. } = &server_addr else {
            panic!("expected a TLS address, got {server_addr:?}");
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect((host.as_str(), *port)).is_err() {
            assert!(Instant::now() < deadline, "server did not start listening");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // `use_tls` selects insecure TLS.
        let mut connection_request = create_connection_request(
            &[server_addr],
            &TestConfiguration {
                use_tls: true,
                shared_server: false,
                ..Default::default()
            },
        );
        connection_request.root_certs = vec![b"not a certificate".to_vec().into()];

        let mut client =
            StandaloneClient::create_client(connection_request.into(), None, None, None)
                .await
                .expect("insecure TLS should not need system CA certificates");

        assert_connected(&mut client).await;
    });
}
