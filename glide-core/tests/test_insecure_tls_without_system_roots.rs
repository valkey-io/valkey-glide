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
    RedisServer, TestConfiguration, assert_connected, block_on_all, build_tls_file_paths,
    create_connection_request, wait_for_server_to_become_ready,
};
use glide_core::client::StandaloneClient;

#[test]
fn insecure_tls_connects_without_system_ca_certificates() {
    let empty = tempfile::tempdir().expect("Failed to create temp dir");
    let empty_file = empty.path().join("empty.pem");
    std::fs::write(&empty_file, b"").expect("Failed to write empty CA file");
    // SAFETY: nothing has read these variables yet, and the only other test in
    // this binary, from `utilities`, parses a string and never reads them.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &empty_file);
        std::env::set_var("SSL_CERT_DIR", empty.path());
    }

    block_on_all(async move {
        let tls_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let tls_paths = build_tls_file_paths(&tls_dir);
        let client_cert = tls_paths.read_redis_cert_as_bytes();
        let client_key = tls_paths.read_redis_key_as_bytes();
        let server = RedisServer::new_with_tls(true, Some(tls_paths));
        let server_addr = server.get_client_addr();
        // The first TLS connection in the process: insecure, with no CA and no
        // client identity.
        wait_for_server_to_become_ready(&server_addr).await;

        // `use_tls` selects insecure TLS. The client identity gives this
        // connection a TLS config of its own instead of the shared one.
        let mut connection_request = create_connection_request(
            &[server_addr],
            &TestConfiguration {
                use_tls: true,
                shared_server: false,
                ..Default::default()
            },
        );
        connection_request.root_certs = vec![b"not a certificate".to_vec().into()];
        connection_request.client_cert = client_cert.into();
        connection_request.client_key = client_key.into();

        let mut client =
            StandaloneClient::create_client(connection_request.into(), None, None, None)
                .await
                .expect("insecure TLS should not need system CA certificates");

        assert_connected(&mut client).await;
    });
}
