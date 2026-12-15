// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! RDMA integration tests that need no fabric hardware and no server module.
//!
//! Most run against a mock server, which can answer the `BLOB.*` commands with
//! anything, including nothing. A few run against real servers without the
//! module. Requires the `rdma-tcp-dev` feature. Needs libfabric since these tests
//! open a fabric, but over the `tcp` provider rather than a real card.

#![cfg(feature = "rdma-tcp-dev")]

mod constants;
mod utilities;

#[cfg(test)]
mod dma_tests {
    use crate::utilities::mocks::{Mock, ServerMock};
    use crate::utilities::*;
    use glide_core::client::{Client, NodeAddress};
    use glide_core::client::{RdmaOutcome, RdmaSharedOutcome};
    use glide_core::rdma::{FabricConfig, Provider, RdmaSetting};
    use glide_rdma::RdmaBuffer;
    use redis::FromRedisValue;
    use redis::{ConnectionAddr, Value};
    use std::collections::HashMap;

    /// Unwrap a transfer that must succeed, and the buffer it hands back.
    fn succeeded<T, M: glide_rdma::MemoryKind>(
        outcome: RdmaOutcome<T, M>,
        what: impl std::fmt::Display,
    ) -> (RdmaBuffer<M>, T) {
        let (buffer, value) = match outcome {
            RdmaOutcome::Settled {
                buffer,
                result: Ok(value),
            } => (buffer, value),
            RdmaOutcome::Settled {
                result: Err(error), ..
            } => panic!("{what}: {error}"),
            RdmaOutcome::Recalled(error) => panic!("{what}: recalled: {error}"),
        };
        assert!(
            !buffer.is_revoked(),
            "{what}: a finished transfer keeps its region"
        );
        (buffer, value)
    }

    /// Unwrap a transfer that must fail and still hand its buffer back.
    fn handed_back<T>(
        outcome: RdmaOutcome<T>,
        what: impl std::fmt::Display,
    ) -> (RdmaBuffer, redis::RedisError) {
        match outcome {
            RdmaOutcome::Settled {
                buffer,
                result: Err(error),
            } => (buffer, error),
            RdmaOutcome::Settled { result: Ok(_), .. } => panic!("{what}: it succeeded"),
            RdmaOutcome::Recalled(error) => panic!("{what}: recalled: {error}"),
        }
    }

    /// Unwrap a transfer that must fail without handing its buffer back.
    fn recalled<T>(outcome: RdmaOutcome<T>, what: impl std::fmt::Display) -> redis::RedisError {
        match outcome {
            RdmaOutcome::Recalled(error) => error,
            RdmaOutcome::Settled { result: Ok(_), .. } => panic!("{what}: it succeeded"),
            RdmaOutcome::Settled {
                result: Err(error), ..
            } => panic!("{what}: the buffer came back: {error}"),
        }
    }

    fn shared_succeeded<T>(outcome: RdmaSharedOutcome<T>, what: &str) -> T {
        match outcome {
            RdmaSharedOutcome::Settled(Ok(value)) => value,
            RdmaSharedOutcome::Settled(Err(error)) => panic!("{what}: {error}"),
            RdmaSharedOutcome::Recalled(error) => panic!("{what}: recalled: {error}"),
        }
    }

    fn shared_settled_error<T>(outcome: RdmaSharedOutcome<T>, what: &str) -> redis::RedisError {
        match outcome {
            RdmaSharedOutcome::Settled(Err(error)) => error,
            RdmaSharedOutcome::Settled(Ok(_)) => panic!("{what}: it succeeded"),
            RdmaSharedOutcome::Recalled(error) => panic!("{what}: recalled: {error}"),
        }
    }

    fn shared_recalled<T>(outcome: RdmaSharedOutcome<T>, what: &str) -> redis::RedisError {
        match outcome {
            RdmaSharedOutcome::Recalled(error) => error,
            RdmaSharedOutcome::Settled(Ok(_)) => panic!("{what}: it succeeded"),
            RdmaSharedOutcome::Settled(Err(error)) => panic!("{what}: settled: {error}"),
        }
    }

    fn extract_port(addr: &redis::ConnectionAddr) -> u16 {
        match addr {
            redis::ConnectionAddr::Tcp(_, port) => *port,
            redis::ConnectionAddr::TcpTls { port, .. } => *port,
            other => panic!("unexpected address type: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_server_without_the_module_still_serves_ordinary_commands() {
        let server = RedisServer::new(ServerType::Tcp { tls: false });
        let port = extract_port(&server.get_client_addr());
        wait_for_server_to_become_ready(&server.get_client_addr()).await;

        let request = glide_core::client::ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            // tcp is the development provider: it opens a real endpoint
            // without EFA hardware, which is all this test needs.
            rdma: RdmaSetting::Configured(FabricConfig::new(Provider::Tcp)),
            ..Default::default()
        };

        // Asking for RDMA is asking for a faster path to some keys, not for a
        // different client. A server that cannot serve it is still a server.
        let mut client = Client::new(request, None)
            .await
            .expect("a server without the module still yields a working client");

        let mut set = redis::cmd("SET");
        set.arg("plain-key").arg("plain-value");
        client
            .send_command(&mut set, None)
            .await
            .expect("SET works on a client that asked for RDMA");

        let mut get = redis::cmd("GET");
        get.arg("plain-key");
        let reply = client
            .send_command(&mut get, None)
            .await
            .expect("GET works");
        assert_eq!(
            String::from_owned_redis_value(reply).expect("GET returns text"),
            "plain-value"
        );

        // Only a transfer handshakes, so a transfer is where the missing module
        // is reported.
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("the client has a fabric, so it registers");
        let (buffer, error) = handed_back(
            client.rdma_get(b"plain-key", buffer, 0, 4096).await,
            "a node that refused the handshake cannot serve a transfer",
        );
        let message = error.to_string();
        assert!(
            message.contains("no RDMA module loaded"),
            "the transfer error must name what the server is missing: {error}"
        );
        assert!(
            message.contains(&port.to_string()),
            "and which node is missing it: {error}"
        );
        // The transfer command was never sent, so the buffer comes back usable.
        assert!(!buffer.is_revoked());
        assert_eq!(client.rdma_parked_bytes().unwrap(), 0);
    }

    #[tokio::test]
    async fn a_cluster_without_the_module_still_serves_ordinary_commands() {
        const PRIMARIES: u16 = 3;

        let cluster = cluster::RedisCluster::new(false, &None, Some(PRIMARIES), Some(0));
        let ports: Vec<u16> = cluster
            .get_server_addresses()
            .iter()
            .map(extract_port)
            .collect();

        let request = glide_core::client::ConnectionRequest {
            addresses: ports
                .iter()
                .map(|port| NodeAddress {
                    host: "127.0.0.1".to_string(),
                    port: *port,
                    unix_socket_path: None,
                })
                .collect(),
            cluster_mode_enabled: true,
            request_timeout: Some(10_000),
            rdma: RdmaSetting::Configured(FabricConfig::new(Provider::Tcp)),
            ..Default::default()
        };

        let mut client = Client::new(request, None)
            .await
            .expect("a cluster without the module still yields a working client");

        // Building the connections sends no handshake, so the cluster is as usable
        // as it would be with RDMA switched off.
        let mut set = redis::cmd("SET");
        set.arg("plain-key").arg("plain-value");
        client
            .send_command(&mut set, None)
            .await
            .expect("SET works across a cluster that asked for RDMA");

        let mut get = redis::cmd("GET");
        get.arg("plain-key");
        let reply = client
            .send_command(&mut get, None)
            .await
            .expect("GET works");
        assert_eq!(
            String::from_owned_redis_value(reply).expect("GET returns text"),
            "plain-value"
        );
    }

    /// A close marks the client closed before it revokes each region, so a
    /// transfer can be refused in between. Its region can never transfer again,
    /// so it must come back revoked, not looking usable.
    ///
    /// Transfers race the close, so a run without the fix only fails some of the
    /// time; several transfers looping at once make that most of the time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_transfer_refused_while_the_client_closes_comes_back_revoked() {
        const TRANSFERS: usize = 8;
        let server = RedisServer::new(ServerType::Tcp { tls: false });
        let port = extract_port(&server.get_client_addr());
        wait_for_server_to_become_ready(&server.get_client_addr()).await;
        let request = glide_core::client::ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            rdma: RdmaSetting::Configured(FabricConfig::new(Provider::Tcp)),
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("connects");

        // Without the module every transfer fails fast and hands its buffer back,
        // so each task keeps transferring until the close cancels one.
        let transfers: Vec<_> = (0..TRANSFERS)
            .map(|_| {
                let mut client = client.clone();
                let mut buffer = client.register_rdma_region(vec![0u8; 4096]).unwrap();
                tokio::spawn(async move {
                    loop {
                        match client.rdma_get(b"key", buffer, 0, 4096).await {
                            RdmaOutcome::Settled {
                                buffer: back,
                                result: Err(error),
                            } => {
                                if error.to_string().contains("RDMA transfer cancelled") {
                                    return back.is_revoked();
                                }
                                buffer = back;
                            }
                            // No buffer back means the region closed.
                            RdmaOutcome::Recalled(_) => return true,
                            RdmaOutcome::Settled { result: Ok(_), .. } => {
                                panic!("a server without the module cannot serve a transfer")
                            }
                        }
                    }
                })
            })
            .collect();

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        client.close_rdma().expect("every region closes");
        for transfer in transfers {
            assert!(
                transfer.await.unwrap(),
                "a transfer cancelled by the close must see its region revoked"
            );
        }
    }

    /// A client built without RDMA says what is missing, whether it is asked to
    /// register memory or to transfer.
    #[tokio::test]
    async fn a_client_without_a_fabric_names_the_cause() {
        let server = RedisServer::new(ServerType::Tcp { tls: false });
        let port = extract_port(&server.get_client_addr());
        wait_for_server_to_become_ready(&server.get_client_addr()).await;

        let request = glide_core::client::ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port,
                unix_socket_path: None,
            }],
            ..Default::default()
        };
        let mut client = Client::new(request, None)
            .await
            .expect("plain client connects");

        let error = client
            .register_rdma_region(vec![0u8; 4096])
            .expect_err("a client without a fabric cannot register");
        assert!(error.to_string().contains("RDMA configuration"), "{error}");
        let (memory, owner, released) = foreign_memory();
        let error = unsafe { client.register_rdma_region_raw(memory, owner) }
            .expect_err("nor register raw memory");
        assert!(error.to_string().contains("RDMA configuration"), "{error}");
        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "and the owner is dropped"
        );
        unsafe { free_foreign_memory(memory) };
        for error in [
            client
                .rdma_parked_bytes()
                .expect_err("no fabric, so nothing to report"),
            client
                .rdma_leaked_bytes()
                .expect_err("no fabric, so nothing to report"),
        ] {
            assert!(error.to_string().contains("RDMA configuration"), "{error}");
        }

        // A buffer cannot be made without a fabric, so borrow one from a
        // standalone tcp endpoint purely to have something to pass.
        let fabric =
            glide_rdma::RdmaFabric::open(&glide_rdma::FabricConfig::new(glide_rdma::Provider::Tcp))
                .expect("tcp fabric opens");
        let buffer = fabric.register(vec![0u8; 4096]).expect("registers");
        let (_, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "a transfer that never started hands the buffer back",
        );
        assert!(error.to_string().contains("RDMA configuration"), "{error}");
    }

    // ---- against a mock server ----------------------------------------------
    //
    // A mock can answer `BLOB.*` commands without a server module, including with
    // errors and with no reply at all, which a live server cannot be made to do.

    /// What a standalone client asks a node before it will use it.
    fn primary_responses() -> HashMap<String, Value> {
        HashMap::from([
            (
                "*1\r\n$4\r\nPING\r\n".to_string(),
                Value::BulkString(b"PONG".to_vec().into()),
            ),
            (
                "*2\r\n$4\r\nINFO\r\n$11\r\nREPLICATION\r\n".to_string(),
                Value::BulkString(b"role:master\r\n".to_vec().into()),
            ),
        ])
    }

    /// A `BLOB.RDMA_HELLO` reply naming one peer and the endpoint it belongs to.
    ///
    /// The address comes from a real tcp endpoint rather than a handwritten
    /// sockaddr, because what `fi_av_insert` accepts is platform-specific -- a
    /// BSD `sockaddr_in` leads with `sin_len`, a Linux one does not. Nothing is
    /// ever sent to it; the insert is a local operation. The endpoint is returned
    /// so the caller can hold it open and keep the address its own.
    fn hello_reply() -> (glide_rdma::RdmaFabric, String) {
        let peer =
            glide_rdma::RdmaFabric::open(&glide_rdma::FabricConfig::new(glide_rdma::Provider::Tcp))
                .expect("tcp fabric opens");
        let hex = glide_rdma::encode_hex(peer.local_address());
        let reply = format!("*1\r\n${}\r\n{hex}\r\n", hex.len());
        (peer, reply)
    }

    fn mock_address(mock: &ServerMock) -> NodeAddress {
        match mock
            .get_addresses()
            .first()
            .expect("the mock has an address")
        {
            ConnectionAddr::Tcp(host, port) => NodeAddress {
                host: host.clone(),
                port: *port,
                unix_socket_path: None,
            },
            other => panic!("unexpected mock address: {other:?}"),
        }
    }

    async fn rdma_client_against(mock: &ServerMock) -> Client {
        let request = glide_core::client::ConnectionRequest {
            addresses: vec![mock_address(mock)],
            rdma: RdmaSetting::Configured(FabricConfig::new(Provider::Tcp)),
            ..Default::default()
        };
        Client::new(request, None).await.expect(
            "building a client sends no BLOB.RDMA_HELLO, so the mock needs no script for it",
        )
    }

    /// A transfer that fails before its command is sent never gave the server the
    /// memory, so the buffer must come back usable, not revoked. Hitting the in-flight
    /// limit is the everyday case: it is back-pressure under load.
    #[tokio::test]
    async fn a_transfer_refused_by_the_inflight_limit_hands_back_a_usable_buffer() {
        let (_peer, mock) = server_that_never_answers("BLOB.RDMA_GET");
        let request = glide_core::client::ConnectionRequest {
            addresses: vec![mock_address(&mock)],
            rdma: RdmaSetting::Configured(FabricConfig::new(Provider::Tcp)),
            inflight_requests_limit: Some(1),
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("connects");

        // Take the one in-flight slot with a transfer the server never answers.
        let mut holding = client.clone();
        let first = client.register_rdma_region(vec![0u8; 4096]).unwrap();
        let _held = tokio::spawn(async move { holding.rdma_get(b"key", first, 0, 4096).await });
        wait_for_commands(&mock, 2).await;

        let mut refused = client.clone();
        let second = client.register_rdma_region(vec![0u8; 4096]).unwrap();
        let (buffer, error) = handed_back(
            refused.rdma_get(b"key", second, 0, 4096).await,
            "no in-flight slot is free",
        );
        assert!(error.to_string().contains("inflight"), "{error}");
        assert!(!buffer.is_revoked(), "and it can be lent again");
        assert_eq!(client.rdma_parked_bytes().unwrap(), 0);
    }

    /// A transfer inside an open `MULTI` would be queued, and the `+QUEUED` reply
    /// does not mean the server is done with the memory. So the transfer is refused
    /// before anything is sent, and the buffer comes back untouched.
    #[tokio::test]
    async fn a_transfer_inside_an_open_multi_is_refused_before_it_is_sent() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("MULTI".to_string(), vec!["+OK\r\n".to_string()]),
            ("EXEC".to_string(), vec!["*0\r\n".to_string()]),
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            // What a server answers for a command queued inside a transaction.
            ("BLOB.RDMA_GET".to_string(), vec!["+QUEUED\r\n".to_string()]),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;

        client
            .send_command(&mut redis::cmd("MULTI"), None)
            .await
            .expect("MULTI is accepted");
        let buffer = client.register_rdma_region(vec![0u8; 4096]).unwrap();
        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "a transfer cannot run inside a transaction",
        );
        assert!(error.to_string().contains("MULTI"), "{error}");
        assert!(!buffer.is_revoked(), "and it can be lent again");
        assert_eq!(
            mock.get_number_of_received_commands(),
            1,
            "only the MULTI reached the server: no handshake and no transfer"
        );

        // Once the transaction ends, transfers are allowed again.
        client
            .send_command(&mut redis::cmd("EXEC"), None)
            .await
            .expect("EXEC is accepted");
        let error = recalled(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "the transfer was queued, so the server may still write into the memory",
        );
        assert!(
            !error.to_string().contains("inside an open MULTI"),
            "EXEC closed the transaction, so the transfer was sent: {error}"
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            4,
            "EXEC, then the handshake and the transfer"
        );
    }

    /// A byte count and its checksum, which is what a read reply carries. The
    /// mock writes nothing, so the checksum is that of the eight zero bytes every
    /// test's region starts with.
    const READ_REPLY: &str = "*2\r\n:8\r\n:2351477386\r\n";

    /// A refusal from a node that will not take writes, which a node may send in
    /// answer to the handshake.
    const READONLY: &str = "-READONLY You can't write against a read only replica.\r\n";

    #[tokio::test]
    async fn the_session_is_opened_by_the_first_transfer_and_only_once() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            // A second handshake would take this reply and fail the transfer
            // that sent it, so the test cannot pass if one is ever sent.
            (
                "BLOB.RDMA_HELLO".to_string(),
                vec![hello, "-ERR a second BLOB.RDMA_HELLO\r\n".to_string()],
            ),
            ("BLOB.RDMA_GET".to_string(), vec![READ_REPLY.to_string()]),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);

        let mut client = rdma_client_against(&mock).await;

        assert_eq!(
            mock.get_number_of_received_commands(),
            0,
            "building a connection must not handshake: a client that never \
             transfers should cost exactly what it costs without RDMA"
        );

        let mut buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");
        for attempt in 1..=2 {
            buffer = succeeded(client.rdma_get(b"key", buffer, 0, 4096).await, attempt).0;
        }

        assert_eq!(
            mock.get_number_of_received_commands(),
            3,
            "one BLOB.RDMA_HELLO for the two BLOB.RDMA_GETs, not one each"
        );
    }

    /// A reply the mock never sends: an empty script entry writes nothing.
    const NO_REPLY: &str = "";

    /// A mock whose handshake succeeds and whose `command` is never answered.
    fn server_that_never_answers(command: &str) -> (glide_rdma::RdmaFabric, ServerMock) {
        let (peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            (command.to_string(), vec![NO_REPLY.to_string()]),
        ]);
        (
            peer,
            ServerMock::new_with_command_scripts(primary_responses(), scripts),
        )
    }

    /// How long a transfer is given to show it is really stuck before it is
    /// cancelled, and how long the cancellation is given to take effect.
    const STUCK: std::time::Duration = std::time::Duration::from_millis(200);
    const PROMPTLY: std::time::Duration = std::time::Duration::from_secs(5);

    async fn wait_for_commands(mock: &ServerMock, count: u16) {
        tokio::time::timeout(PROMPTLY, async {
            while mock.get_number_of_received_commands() < count {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the mock received the scripted commands");
    }

    /// Memory for a region that records when it is freed.
    struct Tracked {
        bytes: Vec<u8>,
        freed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl AsMut<[u8]> for Tracked {
        fn as_mut(&mut self) -> &mut [u8] {
            &mut self.bytes
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.freed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn tracked() -> (Tracked, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let freed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let memory = Tracked {
            bytes: vec![0u8; 4096],
            freed: freed.clone(),
        };
        (memory, freed)
    }

    /// Sets its flag when dropped, as the owner of raw memory.
    struct Released(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Released {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Memory a C caller owns, reached only through its raw pointer, with an owner
    /// for `register_rdma_region_raw` and the flag it sets once dropped.
    fn foreign_memory() -> (
        std::ptr::NonNull<[u8]>,
        Released,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let memory = Box::into_raw(vec![0u8; 4096].into_boxed_slice());
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            std::ptr::NonNull::new(memory).unwrap(),
            Released(released.clone()),
            released,
        )
    }

    /// Frees memory from `foreign_memory`.
    unsafe fn free_foreign_memory(memory: std::ptr::NonNull<[u8]>) {
        drop(unsafe { Box::from_raw(memory.as_ptr()) });
    }

    /// Raw memory is a region like any other: closing the client revokes it, and
    /// its owner is dropped once the region is closed. After the close a raw
    /// registration is refused and its owner dropped at once.
    #[tokio::test]
    async fn closing_the_client_revokes_raw_memory_and_drops_its_owner() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([("BLOB.RDMA_HELLO".to_string(), vec![hello])]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let client = rdma_client_against(&mock).await;
        let (memory, owner, released) = foreign_memory();
        let buffer = unsafe { client.register_rdma_region_raw(memory, owner) }.expect("registers");
        assert_eq!(buffer.capacity(), 4096);

        client.close_rdma().expect("the region closes");
        assert!(buffer.is_revoked());
        assert!(
            !released.load(std::sync::atomic::Ordering::SeqCst),
            "the buffer still holds it"
        );
        drop(buffer);
        assert!(
            freed_promptly(&released).await,
            "dropped once the region is closed"
        );
        unsafe { free_foreign_memory(memory) };

        let (memory, owner, released) = foreign_memory();
        let refused = unsafe { client.register_rdma_region_raw(memory, owner) }
            .expect_err("no registration after close");
        assert!(refused.to_string().contains("closed"), "{refused}");
        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "and the owner is dropped"
        );
        unsafe { free_foreign_memory(memory) };
    }

    /// A client whose RDMA configuration did not ask for device memory refuses a
    /// device region by naming the setting, and drops the owner at once.
    #[tokio::test]
    async fn a_client_without_device_memory_refuses_a_device_region() {
        let mock = ServerMock::new(primary_responses());
        let client = rdma_client_against(&mock).await;
        let (memory, owner, released) = foreign_memory();
        let refused = unsafe {
            client.register_rdma_device_region_raw(memory, glide_rdma::DeviceRuntime::Cuda, owner)
        }
        .expect_err("the fabric was opened without device memory");
        assert!(refused.to_string().contains("device memory"), "{refused}");
        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "a refused registration drops the owner"
        );
        unsafe { free_foreign_memory(memory) };
    }

    /// Wait up to [`PROMPTLY`] for `freed` to be set.
    async fn freed_promptly(freed: &std::sync::atomic::AtomicBool) -> bool {
        let deadline = tokio::time::Instant::now() + PROMPTLY;
        while !freed.load(std::sync::atomic::Ordering::SeqCst) {
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        true
    }

    /// Revoking one region cancels the transfer using it without closing the
    /// client, and the error says that is what happened.
    ///
    /// The test fabric is tcp, where closing a region does not stop a write already
    /// accepted, so the cancelled transfer's memory is parked until the fabric
    /// closes. The caller can see how much, and a new client is the way to get it
    /// back.
    #[tokio::test]
    async fn revoking_a_region_cancels_the_transfer_and_parks_its_memory() {
        let (_peer, mock) = server_that_never_answers("BLOB.RDMA_GET");
        let client = rdma_client_against(&mock).await;
        let (memory, freed) = tracked();
        let buffer = client.register_rdma_region(memory).expect("registers");
        let revoker = buffer.revoker();

        let mut transferring = client.clone();
        let transfer =
            tokio::spawn(async move { transferring.rdma_get(b"key", buffer, 0, 4096).await });
        wait_for_commands(&mock, 2).await;
        revoker.revoke().expect("the region closes");
        let cancelled = recalled(
            tokio::time::timeout(PROMPTLY, transfer)
                .await
                .expect("revoking the region ends the wait")
                .unwrap(),
            "a recalled loan's memory is parked until the fabric closes",
        );
        assert!(
            cancelled.to_string().contains("region was revoked"),
            "{cancelled}"
        );

        mock.close().await;
        assert!(
            !freed.load(std::sync::atomic::Ordering::SeqCst),
            "without a reply, tcp memory stays parked"
        );
        assert_eq!(
            client.rdma_parked_bytes().unwrap(),
            4096,
            "and the caller can see how much"
        );
        assert_eq!(client.rdma_leaked_bytes().unwrap(), 0, "parked, not leaked");

        // A new client is the way to get it back: once this one and the buffers
        // registered through it are gone, its fabric closes and frees the memory.
        drop(client);
        assert!(freed_promptly(&freed).await);
    }

    /// The hung-server case: no reply is coming, so only closing the client can
    /// end the wait. It must also leave the region revoked, since that is what
    /// makes returning early safe.
    #[tokio::test]
    async fn closing_the_client_cancels_a_read_the_server_never_answers() {
        let (_peer, mock) = server_that_never_answers("BLOB.RDMA_GET");
        let client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let mut transferring = client.clone();
        let transfer =
            tokio::spawn(async move { transferring.rdma_get(b"key", buffer, 0, 4096).await });
        wait_for_commands(&mock, 2).await;
        assert!(!transfer.is_finished(), "the server never replies");

        client.close_rdma().expect("the region closes");

        let cancelled = recalled(
            tokio::time::timeout(PROMPTLY, transfer)
                .await
                .expect("closing the client ends the wait")
                .unwrap(),
            "a recalled loan's memory is parked until the fabric closes",
        );
        assert_eq!(cancelled.kind(), redis::ErrorKind::ClientError);
        assert!(
            cancelled.to_string().contains("RDMA transfer cancelled"),
            "{cancelled}"
        );
        // Closing also revoked the region, but the close is what gets named.
        assert!(
            cancelled.to_string().contains("the client was closed"),
            "{cancelled}"
        );
    }

    /// The handshake has no timeout either, so a node that never answers it keeps
    /// the transfer waiting past the client's request timeout. Closing the client
    /// ends the wait, and the buffer, lent before the handshake, does not come back.
    #[tokio::test]
    async fn closing_the_client_cancels_a_transfer_whose_handshake_is_never_answered() {
        let scripts = HashMap::from([("BLOB.RDMA_HELLO".to_string(), vec![NO_REPLY.to_string()])]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let request_timeout = std::time::Duration::from_millis(20);
        assert!(request_timeout < STUCK);
        let request = glide_core::client::ConnectionRequest {
            addresses: vec![mock_address(&mock)],
            rdma: RdmaSetting::Configured(FabricConfig::new(Provider::Tcp)),
            request_timeout: Some(request_timeout.as_millis() as u32),
            ..Default::default()
        };
        let client = Client::new(request, None).await.expect("builds");
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let mut transferring = client.clone();
        let transfer =
            tokio::spawn(async move { transferring.rdma_get(b"key", buffer, 0, 4096).await });
        wait_for_commands(&mock, 1).await;
        tokio::time::sleep(STUCK).await;
        assert!(
            !transfer.is_finished(),
            "the request timeout does not cut the handshake short"
        );

        client.close_rdma().expect("the region closes");

        let cancelled = recalled(
            tokio::time::timeout(PROMPTLY, transfer)
                .await
                .expect("closing the client ends the wait")
                .unwrap(),
            "the buffer was lent before the handshake",
        );
        assert!(
            cancelled.to_string().contains("RDMA transfer cancelled"),
            "{cancelled}"
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            1,
            "only the handshake reached the server"
        );
    }

    /// A handshake reply this client cannot read means the server opened a session
    /// this client cannot use. The transfer was never sent, so its buffer comes
    /// back, and the connection is replaced: the next transfer handshakes and runs
    /// on the new one.
    #[tokio::test]
    async fn a_malformed_handshake_reply_is_followed_by_a_transfer_on_a_new_connection() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            (
                "BLOB.RDMA_HELLO".to_string(),
                vec!["+OK\r\n".to_string(), hello],
            ),
            ("BLOB.RDMA_GET".to_string(), vec![READ_REPLY.to_string()]),
        ]);
        let mock =
            ServerMock::new_with_command_scripts_accepting_reconnects(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "OK is not a handshake reply",
        );
        assert_eq!(error.kind(), redis::ErrorKind::FatalSendError, "{error}");
        assert!(
            error
                .to_string()
                .contains("malformed BLOB.RDMA_HELLO reply"),
            "{error}"
        );
        assert!(!buffer.is_revoked(), "and it can be lent again");

        let (_, receipt) = succeeded(
            tokio::time::timeout(PROMPTLY, client.rdma_get(b"key", buffer, 0, 4096))
                .await
                .expect("the client reconnects"),
            "the transfer runs on the new connection",
        );
        assert_eq!(receipt.map(|receipt| receipt.bytes_written), Some(8));
        assert_eq!(
            mock.get_number_of_accepted_connections(),
            2,
            "the connection was replaced"
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            3,
            "one handshake on each connection, then the transfer"
        );
    }

    /// The same after a cancelled handshake, which is the realistic way to get
    /// here. The handshake may still have opened a session on the server, which
    /// refuses a second one on the same connection. So the next transfer sends no
    /// handshake there: it fails, hands its buffer back, and replaces the
    /// connection. The one after that handshakes and runs on the new connection.
    #[tokio::test]
    async fn a_cancelled_handshake_is_followed_by_a_transfer_on_a_new_connection() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            (
                "BLOB.RDMA_HELLO".to_string(),
                vec![NO_REPLY.to_string(), hello],
            ),
            ("BLOB.RDMA_GET".to_string(), vec![READ_REPLY.to_string()]),
        ]);
        let mock =
            ServerMock::new_with_command_scripts_accepting_reconnects(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let cancelled_buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");
        let revoker = cancelled_buffer.revoker();

        let mut transferring = client.clone();
        let transfer = tokio::spawn(async move {
            transferring
                .rdma_get(b"key", cancelled_buffer, 0, 4096)
                .await
        });
        wait_for_commands(&mock, 1).await;
        revoker.revoke().expect("the region closes");
        recalled(
            tokio::time::timeout(PROMPTLY, transfer)
                .await
                .expect("revoking the region ends the wait")
                .unwrap(),
            "the handshake was cancelled",
        );

        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");
        let (buffer, error) = handed_back(
            tokio::time::timeout(PROMPTLY, client.rdma_get(b"key", buffer, 0, 4096))
                .await
                .expect("the transfer does not wait on the cancelled handshake"),
            "the old connection cannot carry a transfer",
        );
        assert_eq!(error.kind(), redis::ErrorKind::FatalSendError, "{error}");
        assert!(error.to_string().contains("did not finish"), "{error}");
        assert!(!buffer.is_revoked(), "and it can be lent again");

        let (_, receipt) = succeeded(
            tokio::time::timeout(PROMPTLY, client.rdma_get(b"key", buffer, 0, 4096))
                .await
                .expect("the client reconnects"),
            "the transfer runs on the new connection",
        );
        assert_eq!(receipt.map(|receipt| receipt.bytes_written), Some(8));
        assert_eq!(
            mock.get_number_of_accepted_connections(),
            2,
            "the connection was replaced"
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            3,
            "the cancelled handshake, one on the new connection, then the transfer"
        );
    }

    /// The server accepted the handshake, but this client could not open its
    /// side of the session with the address the server sent. The server's side
    /// is open, so the connection is replaced, and the buffer comes back.
    #[tokio::test]
    async fn a_session_the_client_cannot_open_replaces_the_connection() {
        // Hex that decodes, but is not an address the fabric can reach.
        let unusable_address = "*1\r\n$2\r\n00\r\n".to_string();
        let scripts = HashMap::from([("BLOB.RDMA_HELLO".to_string(), vec![unusable_address])]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "the session could not be opened",
        );
        assert_eq!(error.kind(), redis::ErrorKind::FatalSendError, "{error}");
        assert!(
            error
                .to_string()
                .contains("could not open the RDMA session"),
            "{error}"
        );
        assert!(!buffer.is_revoked());
        assert_eq!(
            mock.get_number_of_received_commands(),
            1,
            "only the handshake was sent"
        );
    }

    #[tokio::test]
    async fn closing_the_client_cancels_a_write_the_server_never_answers() {
        let (_peer, mock) = server_that_never_answers("BLOB.RDMA_SET");
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![1u8; 4096])
            .expect("registers");

        let closer = client.clone();
        let closing = async {
            wait_for_commands(&mock, 2).await;
            closer.close_rdma().expect("the region closes");
        };
        let transfer = client.rdma_set(b"key", buffer, 0, 4096, glide_rdma::SetChecksum::Skip);
        let (outcome, ()) =
            tokio::time::timeout(PROMPTLY, async { tokio::join!(transfer, closing) })
                .await
                .expect("closing the client ends the wait");
        let cancelled = recalled(
            outcome,
            "a recalled loan's memory is parked until the fabric closes",
        );
        assert!(
            cancelled.to_string().contains("RDMA transfer cancelled"),
            "{cancelled}"
        );
    }

    /// `BLOB.*` sent any other way than `rdma_get` and `rdma_set` would skip their
    /// window checks, progress and cancellation, so the client refuses it before
    /// anything reaches the server.
    #[tokio::test]
    async fn rdma_commands_sent_directly_are_refused() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            ("BLOB.RDMA_GET".to_string(), vec![READ_REPLY.to_string()]),
            ("BLOB.RDMA_SET".to_string(), vec!["+OK\r\n".to_string()]),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;

        for name in ["BLOB.RDMA_HELLO", "BLOB.RDMA_GET", "blob.rdma_set"] {
            let mut command = redis::cmd(name);
            command.arg("key").arg("7").arg("4096");
            let refused = client
                .send_command(&mut command, None)
                .await
                .expect_err("a direct RDMA command is refused");
            assert_eq!(refused.kind(), redis::ErrorKind::ClientError, "{refused}");
        }

        let mut batch = redis::pipe();
        batch.cmd("SET").arg("key").arg("value");
        batch
            .cmd("BLOB.RDMA_SET")
            .arg("key")
            .arg("8")
            .arg("7")
            .arg("4096");
        client
            .send_pipeline(
                &batch,
                None,
                false,
                None,
                redis::PipelineRetryStrategy {
                    retry_server_error: false,
                    retry_connection_error: false,
                },
            )
            .await
            .expect_err("a batch holding an RDMA command is refused");
        client
            .send_transaction(&batch, None, None, false)
            .await
            .expect_err("so is a transaction");

        assert_eq!(
            mock.get_number_of_received_commands(),
            0,
            "refused before anything was sent, the batch's SET included"
        );

        // The approved path still works on the same client.
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");
        succeeded(client.rdma_get(b"key", buffer, 0, 4096).await, "rdma_get");
    }

    /// Nothing RDMA can start after a close, but the client is otherwise intact.
    #[tokio::test]
    async fn a_closed_client_refuses_rdma_and_still_serves_other_commands() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([("BLOB.RDMA_HELLO".to_string(), vec![hello])]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let registered_before = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        client.close_rdma().expect("closes");
        client.close_rdma().expect("closing again is harmless");

        let refused = client
            .register_rdma_region(vec![0u8; 4096])
            .expect_err("no registration after close");
        assert!(refused.to_string().contains("closed"), "{refused}");
        let (_, refused) = handed_back(
            client.rdma_get(b"key", registered_before, 0, 4096).await,
            "no transfer after close",
        );
        assert!(refused.to_string().contains("closed"), "{refused}");
        assert_eq!(
            mock.get_number_of_received_commands(),
            0,
            "a refused transfer sends nothing, not even the handshake"
        );

        let pong = client
            .send_command(&mut redis::cmd("PING"), None)
            .await
            .expect("other commands are unaffected");
        assert_eq!(pong, Value::BulkString(b"PONG".to_vec().into()));
    }

    /// The promotion case, which is why a refusal cannot be remembered.
    ///
    /// A node refuses the handshake, for example a replica that will not take
    /// writes. The connection built against it stays usable, and once the node
    /// will take it, for example after a promotion, the next transfer has to ask
    /// again on the same connection rather than having written the node off.
    #[tokio::test]
    async fn a_refused_handshake_is_tried_again_by_the_next_transfer() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            (
                "BLOB.RDMA_HELLO".to_string(),
                vec![READONLY.to_string(), hello],
            ),
            ("BLOB.RDMA_GET".to_string(), vec![READ_REPLY.to_string()]),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);

        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let (buffer, refused) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "a node that refuses the handshake cannot transfer",
        );
        // The transfer command was never sent, so the server never touched the
        // memory and the buffer is still usable.
        assert!(!buffer.is_revoked());
        assert!(
            refused.to_string().contains("refused the RDMA handshake"),
            "the error must say the handshake was refused: {refused}"
        );
        assert_eq!(
            refused.kind(),
            redis::ErrorKind::ReadOnly,
            "a replica's refusal stays READONLY so a cluster client retries it"
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            1,
            "a refused handshake sends no transfer"
        );

        // Same client, same connection, same buffer -- only the node's answer changed.
        succeeded(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "the next transfer asks again, and this time it is answered",
        );

        assert_eq!(
            mock.get_number_of_received_commands(),
            3,
            "the retry handshook again and then transferred"
        );
    }

    /// Any error the server answers the handshake with, not only `READONLY`, means
    /// the transfer command was never sent, so the buffer comes back usable.
    #[tokio::test]
    async fn an_error_reply_to_the_handshake_hands_back_a_usable_buffer() {
        let scripts = HashMap::from([(
            "BLOB.RDMA_HELLO".to_string(),
            vec!["-ERR not accepting sessions\r\n".to_string()],
        )]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let (buffer, refused) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "a refused handshake cannot transfer",
        );
        assert!(
            refused.to_string().contains("refused the RDMA handshake"),
            "{refused}"
        );
        assert!(!buffer.is_revoked());
        assert_eq!(
            mock.get_number_of_received_commands(),
            1,
            "only the handshake was sent"
        );
        assert_eq!(client.rdma_parked_bytes().unwrap(), 0);
    }

    /// A mock that handshakes and then answers `BLOB.RDMA_GET` with each reply in turn.
    fn server_answering_reads(replies: &[&str]) -> (glide_rdma::RdmaFabric, ServerMock) {
        let (peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            (
                "BLOB.RDMA_GET".to_string(),
                replies.iter().map(|reply| reply.to_string()).collect(),
            ),
        ]);
        (
            peer,
            ServerMock::new_with_command_scripts(primary_responses(), scripts),
        )
    }

    /// An error reply means the server is done with the memory, so the buffer
    /// comes back usable rather than revoked.
    #[tokio::test]
    async fn an_error_reply_hands_back_a_buffer_that_can_be_lent_again() {
        let (_peer, mock) = server_answering_reads(&["-ERR no room\r\n", READ_REPLY]);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "the server said no",
        );
        assert!(error.to_string().contains("no room"), "{error}");
        assert!(!buffer.is_revoked(), "the server replied, so it is done");

        let (_, receipt) = succeeded(client.rdma_get(b"key", buffer, 0, 4096).await, "retry");
        assert_eq!(receipt.map(|receipt| receipt.bytes_written), Some(8));
    }

    /// A reply that is neither a result nor an error does not prove the server is
    /// done: it may have queued the transfer to run later. So the buffer does not
    /// come back, and on tcp its memory is parked until the fabric closes.
    #[tokio::test]
    async fn a_reply_that_is_not_a_read_result_recalls_the_buffer() {
        let (_peer, mock) = server_answering_reads(&["+OK\r\n"]);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        recalled(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "OK is not a read reply, so the server may not be done with the memory",
        );
        assert_eq!(client.rdma_parked_bytes().unwrap(), 4096);
    }

    /// A clone can open a `MULTI` on the shared connection after this transfer's
    /// check for one, so the transfer gets queued without the client knowing. The
    /// `+QUEUED` reply means the server will run it on `EXEC`, so the buffer must
    /// not come back.
    #[tokio::test]
    async fn a_queued_read_recalls_the_buffer() {
        let (_peer, mock) = server_answering_reads(&["+QUEUED\r\n"]);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        recalled(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "QUEUED is not a read reply, so the server may still write into the memory",
        );
        assert_eq!(client.rdma_parked_bytes().unwrap(), 4096);
    }

    /// The same for a write: a queued `BLOB.RDMA_SET` would read the memory on
    /// `EXEC`, after the caller might have changed it.
    #[tokio::test]
    async fn a_queued_write_recalls_the_buffer() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            ("BLOB.RDMA_SET".to_string(), vec!["+QUEUED\r\n".to_string()]),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![1u8; 4096])
            .expect("registers");

        recalled(
            client
                .rdma_set(b"key", buffer, 0, 4096, glide_rdma::SetChecksum::Skip)
                .await,
            "QUEUED is not a write reply, so the server may still read the memory",
        );
        assert_eq!(client.rdma_parked_bytes().unwrap(), 4096);
    }

    #[tokio::test]
    async fn a_reply_larger_than_the_window_is_an_error_and_keeps_the_buffer() {
        let (_peer, mock) = server_answering_reads(&["*2\r\n:4097\r\n:0\r\n"]);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 8192])
            .expect("registers");

        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "more than the window held",
        );
        assert_eq!(
            error.kind(),
            redis::ErrorKind::UserOperationError,
            "{error}"
        );
        assert!(!buffer.is_revoked());
    }

    /// `rdma_get` checks every read against the checksum in the reply. A mismatch
    /// is an error, and since the server replied, the buffer comes back usable.
    #[tokio::test]
    async fn a_read_whose_checksum_does_not_match_is_an_error_and_keeps_the_buffer() {
        // Eight bytes, with a checksum that is not that of eight zero bytes.
        let (_peer, mock) = server_answering_reads(&["*2\r\n:8\r\n:1\r\n", READ_REPLY]);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");

        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 0, 4096).await,
            "the bytes that landed do not match the reply",
        );
        assert_eq!(error.kind(), redis::ErrorKind::ClientError, "{error}");
        assert!(error.to_string().contains("checksum mismatch"), "{error}");
        assert!(!buffer.is_revoked());
        succeeded(client.rdma_get(b"key", buffer, 0, 4096).await, "retry");
    }

    /// GLIDE cannot read device memory, so a device get hands back the server's
    /// checksum without checking it, even one a host get would reject. The
    /// region is host memory registered as device memory, so this runs on tcp.
    #[tokio::test]
    async fn a_device_read_hands_back_the_servers_checksum_unchecked() {
        let (_peer, mock) = server_answering_reads(&["*2\r\n:8\r\n:1\r\n"]);
        let mut client = rdma_client_against(&mock).await;
        let (memory, owner, released) = foreign_memory();
        let buffer = unsafe { client.register_rdma_system_as_device_raw(memory, owner) }
            .expect("registers as a device region");

        let (buffer, receipt) = succeeded(
            client.rdma_get_device(b"key", buffer, 0, 4096).await,
            "a device get does not check the bytes",
        );
        let receipt = receipt.expect("the reply carried a receipt");
        assert_eq!(receipt.bytes_written, 8);
        assert_eq!(receipt.checksum, 1, "the server's checksum, as it sent it");

        let fabric = buffer.fabric().clone();
        drop(buffer);
        fabric.wait_for_closes();
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
        unsafe { free_foreign_memory(memory) };
    }

    /// A set of device memory hands its buffer back once the server replies.
    /// What the command carries is checked in glide-rdma, since the mock does
    /// not record it.
    #[tokio::test]
    async fn a_device_write_hands_back_its_buffer() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            ("BLOB.RDMA_SET".to_string(), vec!["+OK\r\n".to_string()]),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = rdma_client_against(&mock).await;
        let (memory, owner, released) = foreign_memory();
        let buffer = unsafe { client.register_rdma_system_as_device_raw(memory, owner) }
            .expect("registers as a device region");

        let (buffer, ()) = succeeded(
            client
                .rdma_set_device(
                    b"key",
                    buffer,
                    0,
                    4096,
                    glide_rdma::DeviceSetChecksum::Known(0x1234),
                )
                .await,
            "a device set",
        );

        let fabric = buffer.fabric().clone();
        drop(buffer);
        fabric.wait_for_closes();
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
        unsafe { free_foreign_memory(memory) };
    }

    /// The caller gave up on the reply, for example with a timeout. The server may
    /// still write into the memory, so the region must close before anything else
    /// can touch it.
    #[tokio::test]
    async fn abandoning_a_transfer_revokes_its_region() {
        let (_peer, mock) = server_that_never_answers("BLOB.RDMA_GET");
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");
        let revoker = buffer.revoker();
        let closed = buffer.revoked();

        tokio::select! {
            _ = client.rdma_get(b"key", buffer, 0, 4096) => panic!("unexpected reply"),
            () = wait_for_commands(&mock, 2) => (),
        }

        // Dropping the transfer dropped the loan, which queued the close on the
        // fabric's closing thread rather than closing the region in the drop.
        tokio::time::timeout(PROMPTLY, closed)
            .await
            .expect("dropping the transfer closed the region");
        assert!(revoker.is_released());
    }

    /// A window that runs past the end is refused before anything is sent, and the
    /// buffer is untouched.
    #[tokio::test]
    async fn a_window_past_the_end_is_refused_without_a_transfer() {
        let (_peer, mock) = server_answering_reads(&[READ_REPLY]);
        let mut client = rdma_client_against(&mock).await;
        let buffer = client
            .register_rdma_region(vec![0u8; 1024])
            .expect("registers");

        let (buffer, error) = handed_back(
            client.rdma_get(b"key", buffer, 768, 512).await,
            "the window runs past the end",
        );
        assert!(error.to_string().contains("1024"), "{error}");
        assert!(!buffer.is_revoked());
        assert_eq!(
            mock.get_number_of_received_commands(),
            0,
            "nothing was sent"
        );
    }

    /// Groups are process-wide, so each test names its own.
    async fn group_client_against(mock: &ServerMock, group: &str) -> Client {
        let request = glide_core::client::ConnectionRequest {
            addresses: vec![mock_address(mock)],
            rdma: RdmaSetting::Shared {
                group: group.to_string(),
                config: FabricConfig::new(Provider::Tcp),
            },
            ..Default::default()
        };
        Client::new(request, None).await.expect("connects")
    }

    /// Answers `BLOB.RDMA_GET` with each of `replies` in turn, across every
    /// connection.
    fn shared_server(handshakes: usize, replies: &[&str]) -> (glide_rdma::RdmaFabric, ServerMock) {
        let (peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello; handshakes]),
            (
                "BLOB.RDMA_GET".to_string(),
                replies.iter().map(|reply| reply.to_string()).collect(),
            ),
        ]);
        (
            peer,
            ServerMock::new_with_command_scripts_accepting_reconnects(primary_responses(), scripts),
        )
    }

    #[tokio::test]
    async fn a_close_can_cancel_a_registration_waiting_for_another_clients_owner() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct Owner {
            bytes: Vec<u8>,
            resume: mpsc::Receiver<()>,
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.resume.recv_timeout(Duration::from_secs(10));
            }
        }
        struct Memory(Vec<u8>, mpsc::Sender<()>);
        impl AsMut<[u8]> for Memory {
            fn as_mut(&mut self) -> &mut [u8] {
                self.1.send(()).unwrap();
                &mut self.0
            }
        }

        let (_peer, mock) = shared_server(2, &[]);
        let group = "test-rdma-owner-registration";
        let a = group_client_against(&mock, group).await;
        let b = group_client_against(&mock, group).await;
        let (release, resume) = mpsc::channel();
        let mut owner = Owner {
            bytes: vec![0; 64],
            resume,
        };
        let memory = std::ptr::NonNull::from(owner.bytes.as_mut_slice());
        // SAFETY: the owner holds the allocation and no transfer uses it.
        drop(unsafe { a.register_rdma_shared_region_raw(memory, owner) }.unwrap());

        std::thread::scope(|scope| {
            let (started, registering) = mpsc::channel();
            let registration = scope.spawn(|| b.register_rdma_region(Memory(vec![0; 64], started)));
            registering.recv_timeout(Duration::from_secs(5)).unwrap();
            let (done, closed) = mpsc::channel();
            let client = &b;
            scope.spawn(move || {
                let _ = done.send(client.close_rdma());
            });
            let close = closed.recv_timeout(Duration::from_secs(5));
            drop(release);
            close
                .expect("closing must return while the owner is still running")
                .unwrap();
            let error = registration
                .join()
                .unwrap()
                .expect_err("close won before the pin");
            assert!(
                error.to_string().contains("the client is closed"),
                "{error}"
            );
        });
    }

    /// Closing the client that registered the region leaves it to the other.
    #[tokio::test]
    async fn two_clients_of_a_group_transfer_through_one_shared_region() {
        let (_peer, mock) = shared_server(2, &[READ_REPLY, READ_REPLY, READ_REPLY]);
        let group = "test-rdma-two-clients";
        let (mut a, mut b) = (
            group_client_against(&mock, group).await,
            group_client_against(&mock, group).await,
        );
        let (memory, owner, released) = foreign_memory();
        let region =
            unsafe { a.register_rdma_shared_region_raw(memory, owner) }.expect("registers");

        let (first, second) = tokio::join!(
            a.rdma_get_shared(b"key", &region, 0, 8),
            b.rdma_get_shared(b"key", &region, 1024, 8)
        );
        for receipt in [first, second] {
            assert_eq!(
                shared_succeeded(receipt, "transfers").map(|r| r.bytes_written),
                Some(8)
            );
        }

        a.close_rdma().expect("closes");
        assert!(
            !region.is_closed(),
            "the region belongs to the fabric, not to a"
        );
        let receipt = shared_succeeded(
            b.rdma_get_shared(b"key", &region, 0, 8).await,
            "b carries on",
        );
        assert_eq!(receipt.map(|r| r.bytes_written), Some(8));

        drop((region, a, b));
        assert!(freed_promptly(&released).await);
        unsafe { free_foreign_memory(memory) };
    }

    #[tokio::test]
    async fn a_shared_region_is_refused_by_a_client_on_another_fabric() {
        let (_peer, mock) = shared_server(2, &[READ_REPLY]);
        let owner_client = group_client_against(&mock, "test-rdma-other-fabric").await;
        let mut stranger = rdma_client_against(&mock).await;
        let (memory, owner, released) = foreign_memory();
        let region = unsafe { owner_client.register_rdma_shared_region_raw(memory, owner) }
            .expect("registers");

        let error = shared_settled_error(
            stranger.rdma_get_shared(b"key", &region, 0, 8).await,
            "a different fabric",
        );
        assert!(error.to_string().contains("different fabric"), "{error}");
        assert!(!region.is_closed(), "refused before anything was lent");

        drop((region, owner_client, stranger));
        assert!(freed_promptly(&released).await);
        unsafe { free_foreign_memory(memory) };
    }

    /// A handshake this client could not finish keeps the transfer from being sent.
    /// The window comes back, the region stays open, and the next transfer runs on
    /// a new connection.
    #[tokio::test]
    async fn a_shared_transfer_whose_session_could_not_open_keeps_the_region() {
        // Hex that decodes, but is not an address the fabric can reach, then a
        // usable handshake on the connection that replaces it.
        let unusable_address = "*1\r\n$2\r\n00\r\n".to_string();
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![unusable_address, hello]),
            ("BLOB.RDMA_GET".to_string(), vec![READ_REPLY.to_string()]),
        ]);
        let mock =
            ServerMock::new_with_command_scripts_accepting_reconnects(primary_responses(), scripts);
        let mut client = group_client_against(&mock, "test-rdma-session-not-opened").await;
        let (memory, owner, released) = foreign_memory();
        let region =
            unsafe { client.register_rdma_shared_region_raw(memory, owner) }.expect("registers");

        let error = shared_settled_error(
            client.rdma_get_shared(b"key", &region, 0, 8).await,
            "the session could not be opened",
        );
        assert_eq!(error.kind(), redis::ErrorKind::FatalSendError, "{error}");
        assert!(
            !region.is_closed(),
            "nothing was sent, so the region stays open"
        );

        let receipt = shared_succeeded(
            client.rdma_get_shared(b"key", &region, 0, 8).await,
            "the same window is lendable again, on a new connection",
        );
        assert_eq!(receipt.map(|r| r.bytes_written), Some(8));

        drop((region, client));
        assert!(freed_promptly(&released).await);
        unsafe { free_foreign_memory(memory) };
    }

    async fn single_node_rdma_cluster(
        group: &str,
        hello: String,
        recovery_queue: u32,
    ) -> (Client, ServerMock) {
        let listener = get_listener_on_available_port();
        let address = listener.local_addr().unwrap();
        let ip = address.ip().to_string();
        let mut responses = primary_responses();
        let primary = Value::Array(vec![
            Value::BulkString(ip.as_bytes().to_vec().into()),
            Value::Int(address.port().into()),
            Value::BulkString(vec![b'a'; 40].into()),
        ]);
        responses.insert(
            "*2\r\n$7\r\nCLUSTER\r\n$5\r\nSLOTS\r\n".into(),
            Value::Array(vec![Value::Array(vec![
                Value::Int(0),
                Value::Int(16383),
                primary,
            ])]),
        );
        let set_name = redis::cmd("CLIENT")
            .arg("SETNAME")
            .arg(redis::cluster_async::testing::MANAGEMENT_CONN_NAME)
            .get_packed_command();
        responses.insert(String::from_utf8(set_name).unwrap(), Value::Okay);
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".into(), vec![hello]),
            ("BLOB.RDMA_GET".into(), vec![READ_REPLY.into()]),
        ]);
        let mock = ServerMock::new_with_listener_and_setinfo_response(
            responses,
            listener,
            mocks::SetInfoResponse::Ok,
            scripts,
            u16::MAX,
        );
        let request = glide_core::client::ConnectionRequest {
            addresses: vec![NodeAddress {
                host: ip,
                port: address.port(),
                unix_socket_path: None,
            }],
            cluster_mode_enabled: true,
            periodic_checks: Some(glide_core::client::PeriodicCheck::Disabled),
            recovery_requests_queue_size: Some(recovery_queue),
            inflight_requests_limit: Some(1),
            request_timeout: Some(60_000),
            rdma: RdmaSetting::Shared {
                group: group.to_string(),
                config: FabricConfig::new(Provider::Tcp),
            },
            ..Default::default()
        };
        let client = tokio::time::timeout(PROMPTLY, Client::new(request, None))
            .await
            .expect("cluster setup completes")
            .unwrap();
        (client, mock)
    }

    #[tokio::test]
    async fn cluster_rejection_before_dispatch_preserves_the_shared_region() {
        let group = "test-rdma-cluster-never-sent";
        let (mut a, rejected) = single_node_rdma_cluster(group, "*0\r\n".into(), 0).await;
        let (_peer, hello) = hello_reply();
        let (mut b, healthy) = single_node_rdma_cluster(group, hello, 32).await;
        let mut bytes = vec![0; 4096];
        let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
        let region = unsafe { a.register_rdma_shared_region_raw(memory, bytes) }.unwrap();

        let error = shared_settled_error(
            tokio::time::timeout(PROMPTLY, a.rdma_get_shared(b"key", &region, 0, 8))
                .await
                .expect("the cluster rejects the retry during recovery"),
            "cluster retry never sent",
        );
        assert!(
            error.kind() == redis::ErrorKind::ConnectionNotFoundForRoute
                || error.to_string().contains("Connection in recovery"),
            "{error}",
        );
        assert!(error.is_command_not_sent(), "{error}");
        assert_eq!(rejected.get_number_of_received_commands(), 1, "only HELLO");
        assert!(!region.is_closed());

        let receipt = shared_succeeded(
            tokio::time::timeout(PROMPTLY, b.rdma_get_shared(b"key", &region, 0, 8))
                .await
                .expect("the sibling completes the read"),
            "the sibling can lend the same window",
        );
        assert_eq!(receipt.map(|r| r.bytes_written), Some(8));
        assert_eq!(
            healthy.get_number_of_received_commands(),
            2,
            "HELLO and GET"
        );
    }

    #[tokio::test]
    async fn cluster_revoke_during_handshake_releases_the_inflight_slot() {
        let (mut client, mock) =
            single_node_rdma_cluster("test-rdma-cluster-cancel-hello", NO_REPLY.into(), 32).await;
        let mut bytes = vec![0; 4096];
        let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
        let region = unsafe { client.register_rdma_shared_region_raw(memory, bytes) }.unwrap();
        let mut borrower = client.clone();
        let transfer = borrower.rdma_get_shared(b"key", &region, 0, 8);
        let revoke = async {
            wait_for_commands(&mock, 1).await;
            assert_eq!(client.available_inflight_count(), 0);
            region.revoke().unwrap();
        };
        let (result, ()) = tokio::time::timeout(PROMPTLY, async { tokio::join!(transfer, revoke) })
            .await
            .expect("revoking ends the transfer with HELLO unanswered");
        let cancelled = shared_recalled(result, "revoke during handshake");
        assert!(
            cancelled.to_string().contains("region was revoked"),
            "{cancelled}"
        );

        let pong = tokio::time::timeout(PROMPTLY, async {
            while client.available_inflight_count() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            client.send_command(&mut redis::cmd("PING"), None).await
        })
        .await
        .expect("the only slot becomes available while HELLO is still unanswered")
        .expect("ordinary commands recover");
        assert_eq!(String::from_owned_redis_value(pong).unwrap(), "PONG");
        assert_eq!(mock.get_number_of_received_commands(), 1, "only HELLO");
    }

    /// Closing the connection's writer after a successful handshake makes the next
    /// transfer fail before enqueue. A new connection can use the same window.
    #[test]
    fn a_shared_transfer_that_was_never_sent_keeps_the_region() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let (_peer, mock) = shared_server(2, &[READ_REPLY]);
        // Dropping the first runtime closes the pipeline writer and its
        // background connection checker before the next send.
        let (mut client, region) = runtime().block_on(async {
            let mut client = group_client_against(&mock, "test-rdma-never-sent").await;
            let mut bytes = vec![0u8; 4096];
            let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
            let region = unsafe { client.register_rdma_shared_region_raw(memory, bytes) }.unwrap();
            shared_succeeded(
                client.rdma_get_shared(b"key", &region, 0, 8).await,
                "opens the session",
            );
            (client, region)
        });

        runtime().block_on(async {
            let error = shared_settled_error(
                tokio::time::timeout(PROMPTLY, client.rdma_get_shared(b"key", &region, 0, 8))
                    .await
                    .expect("the pipeline has closed"),
                "the command was never sent",
            );
            assert_eq!(error.kind(), redis::ErrorKind::FatalSendError, "{error}");
            assert_eq!(
                mock.get_number_of_received_commands(),
                2,
                "only the first handshake and read arrived"
            );
            let receipt = shared_succeeded(
                tokio::time::timeout(PROMPTLY, client.rdma_get_shared(b"key", &region, 0, 8))
                    .await
                    .expect("the client reconnects"),
                "the same window lends again, on a new connection",
            );
            assert_eq!(receipt.map(|r| r.bytes_written), Some(8));
        });
    }

    #[tokio::test]
    async fn a_lost_reply_closes_the_shared_region_only_after_the_transfer_was_sent() {
        let (_target, hello) = hello_reply();
        for (group, hello, commands_received) in [
            ("test-rdma-lost-handshake", NO_REPLY, 1),
            ("test-rdma-lost-read", hello.as_str(), 2),
        ] {
            let scripts = HashMap::from([
                ("BLOB.RDMA_HELLO".to_string(), vec![hello.to_string()]),
                ("BLOB.RDMA_GET".to_string(), vec![NO_REPLY.to_string()]),
            ]);
            let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
            let (_peer, healthy_mock) = shared_server(1, &[READ_REPLY]);
            let mut client = group_client_against(&mock, group).await;
            let mut healthy = group_client_against(&healthy_mock, group).await;
            let mut bytes = vec![0u8; 4096];
            let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
            let region = unsafe { client.register_rdma_shared_region_raw(memory, bytes) }.unwrap();

            let transfer = client.rdma_get_shared(b"key", &region, 0, 8);
            let disconnect = async {
                wait_for_commands(&mock, commands_received).await;
                mock.close().await;
            };
            let (result, ()) =
                tokio::time::timeout(PROMPTLY, async { tokio::join!(transfer, disconnect) })
                    .await
                    .expect("closing the connection returns the transport error");
            let error = if commands_received == 1 {
                shared_settled_error(result, "HELLO was lost before GET")
            } else {
                shared_recalled(result, "GET was sent before the connection was lost")
            };
            assert_eq!(error.kind(), redis::ErrorKind::FatalReceiveError, "{error}");

            if commands_received == 1 {
                let receipt = shared_succeeded(
                    healthy.rdma_get_shared(b"key", &region, 0, 8).await,
                    "the other client can lend the same window",
                );
                assert_eq!(receipt.map(|r| r.bytes_written), Some(8));
            } else {
                assert!(region.is_closed(), "the read may still be writing");
                let refused = shared_settled_error(
                    healthy.rdma_get_shared(b"key", &region, 128, 8).await,
                    "even a disjoint window must be refused",
                );
                assert!(refused.to_string().contains("revoked"), "{refused}");
                assert_eq!(healthy_mock.get_number_of_received_commands(), 0);
            }
        }
    }

    /// An error reply means the server is done with the window, so the region
    /// stays usable; a reply that is neither a result nor an error does not, so
    /// the region closes for every transfer through it.
    #[tokio::test]
    async fn only_a_reply_that_proves_the_server_done_keeps_the_shared_region() {
        let (_peer, mock) =
            shared_server(1, &["-ERR no room\r\n", "$-1\r\n", READ_REPLY, "+OK\r\n"]);
        let mut client = group_client_against(&mock, "test-rdma-replies").await;
        let (memory, owner, released) = foreign_memory();
        let region =
            unsafe { client.register_rdma_shared_region_raw(memory, owner) }.expect("registers");

        let error = shared_settled_error(
            client.rdma_get_shared(b"key", &region, 0, 8).await,
            "shared transfer is refused",
        );
        assert!(error.to_string().contains("no room"), "{error}");
        assert!(!region.is_closed(), "the server replied, so it is done");
        assert!(
            shared_succeeded(
                client.rdma_get_shared(b"key", &region, 0, 8).await,
                "a missing key settles the window",
            )
            .is_none()
        );
        shared_succeeded(client.rdma_get_shared(b"key", &region, 0, 8).await, "retry");

        shared_recalled(
            client.rdma_get_shared(b"key", &region, 0, 8).await,
            "OK is not a read reply",
        );
        assert!(
            region.is_closed(),
            "the server may still write into the region"
        );
        let refused = shared_settled_error(
            client.rdma_get_shared(b"key", &region, 512, 8).await,
            "shared transfer is refused",
        );
        assert!(refused.to_string().contains("revoked"), "{refused}");

        // Parked once the region is let go of, since until then the caller holds it.
        drop(region);
        let deadline = tokio::time::Instant::now() + PROMPTLY;
        while client.rdma_parked_bytes().unwrap() != 4096 {
            assert!(tokio::time::Instant::now() < deadline, "parked on tcp");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!released.load(std::sync::atomic::Ordering::SeqCst));

        drop(client);
        assert!(
            freed_promptly(&released).await,
            "freed once the fabric closes"
        );
        unsafe { free_foreign_memory(memory) };
    }

    #[rstest::rstest]
    #[case::oversized("test-rdma-shared-oversized", "*2\r\n:9\r\n:0\r\n", true)]
    #[case::checksum("test-rdma-shared-checksum", "*2\r\n:8\r\n:1\r\n", false)]
    #[tokio::test]
    async fn a_shared_read_distinguishes_oversized_receipts_from_checksum_errors(
        #[case] group: &str,
        #[case] reply: &str,
        #[case] recalls: bool,
    ) {
        let (_peer, mock) = shared_server(1, &[reply, READ_REPLY]);
        let mut client = group_client_against(&mock, group).await;
        let mut bytes = vec![0; 4096];
        let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
        // SAFETY: bytes owns the allocation for the registration's lifetime.
        let region = unsafe { client.register_rdma_shared_region_raw(memory, bytes) }.unwrap();

        let outcome = client.rdma_get_shared(b"key", &region, 0, 8).await;
        if recalls {
            let error = shared_recalled(outcome, "the receipt exceeds the lent window");
            assert_eq!(
                error.kind(),
                redis::ErrorKind::UserOperationError,
                "{error}"
            );
            assert!(region.is_closed());
            shared_settled_error(
                client.rdma_get_shared(b"key", &region, 512, 8).await,
                "a disjoint window on the recalled region is refused before lending",
            );
            assert_eq!(
                mock.get_number_of_received_commands(),
                2,
                "HELLO and one GET"
            );
        } else {
            let error = shared_settled_error(outcome, "the checksum differs");
            assert_eq!(error.kind(), redis::ErrorKind::ClientError, "{error}");
            assert!(error.to_string().contains("checksum mismatch"), "{error}");
            assert!(!region.is_closed());
            shared_succeeded(
                client.rdma_get_shared(b"key", &region, 0, 8).await,
                "the same window can be lent again",
            );
        }
    }

    #[tokio::test]
    async fn shared_sets_preserve_their_loan_disposition() {
        let (_peer, hello) = hello_reply();
        let scripts = HashMap::from([
            ("BLOB.RDMA_HELLO".to_string(), vec![hello]),
            (
                "BLOB.RDMA_SET".to_string(),
                vec![
                    "-ERR no room\r\n".to_string(),
                    "+OK\r\n".to_string(),
                    "+QUEUED\r\n".to_string(),
                ],
            ),
        ]);
        let mock = ServerMock::new_with_command_scripts(primary_responses(), scripts);
        let mut client = group_client_against(&mock, "test-rdma-shared-set-outcome").await;
        let mut bytes = vec![0; 4096];
        let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
        // SAFETY: bytes owns the allocation for the registration's lifetime.
        let region = unsafe { client.register_rdma_shared_region_raw(memory, bytes) }.unwrap();

        shared_settled_error(
            client.rdma_get_shared(b"key", &region, 4096, 1).await,
            "GET refuses an out-of-bounds window before lending",
        );
        shared_settled_error(
            client
                .rdma_set_shared(b"key", &region, 4096, 1, glide_rdma::SetChecksum::Skip)
                .await,
            "SET refuses an out-of-bounds window before lending",
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            0,
            "no window was lent"
        );
        assert!(!region.is_closed());

        let refused = shared_settled_error(
            client
                .rdma_set_shared(b"key", &region, 0, 8, glide_rdma::SetChecksum::Skip)
                .await,
            "a server error settles SET",
        );
        assert!(refused.to_string().contains("no room"), "{refused}");
        assert!(!region.is_closed());
        shared_succeeded(
            client
                .rdma_set_shared(b"key", &region, 0, 8, glide_rdma::SetChecksum::Skip)
                .await,
            "OK settles SET",
        );
        shared_recalled(
            client
                .rdma_set_shared(b"key", &region, 0, 8, glide_rdma::SetChecksum::Skip)
                .await,
            "QUEUED does not prove that SET finished",
        );
        assert!(region.is_closed());
        shared_settled_error(
            client
                .rdma_set_shared(b"key", &region, 512, 8, glide_rdma::SetChecksum::Skip)
                .await,
            "a closed region refuses SET before lending",
        );
        assert_eq!(
            mock.get_number_of_received_commands(),
            4,
            "HELLO and three SETs"
        );
    }

    /// Revoking a shared region and dropping an unanswered transfer both close
    /// the region before its owner can be released.
    #[rstest::rstest]
    #[case::revoke("test-rdma-revoke", true)]
    #[case::drop_future("test-rdma-abandon", false)]
    #[tokio::test]
    async fn cancelling_a_shared_transfer(#[case] group: &str, #[case] revoke: bool) {
        let (_peer, mock) = server_that_never_answers("BLOB.RDMA_GET");
        let mut client = group_client_against(&mock, group).await;
        let (memory, owner, released) = foreign_memory();
        let region =
            unsafe { client.register_rdma_shared_region_raw(memory, owner) }.expect("registers");
        let closed = region.revoked();
        let mut transfer = Box::pin(client.rdma_get_shared(b"key", &region, 0, 8));

        tokio::select! {
            result = &mut transfer => panic!("unexpected reply: {result:?}"),
            () = wait_for_commands(&mock, 2) => (),
        }
        assert!(futures::poll!(transfer.as_mut()).is_pending());
        if revoke {
            region.revoke().expect("closes");
            let cancelled = shared_recalled(
                tokio::time::timeout(PROMPTLY, &mut transfer)
                    .await
                    .expect("revoking ends the wait"),
                "cancelled after lending",
            );
            assert!(
                cancelled.to_string().contains("region was revoked"),
                "{cancelled}"
            );
        }
        drop(transfer);
        tokio::time::timeout(PROMPTLY, closed)
            .await
            .expect("cancelling the transfer closed the region");
        assert!(region.is_closed());

        mock.close().await;
        drop((region, client));
        assert!(freed_promptly(&released).await);
        unsafe { free_foreign_memory(memory) };
    }

    /// A client of a group can transfer through a region another client of the
    /// group registered with `register_rdma_region`. Closing the client using it
    /// leaves the region alone, so the transfer keeps waiting; closing the client
    /// that registered it revokes the region, which ends the transfer.
    #[tokio::test]
    async fn a_region_shared_by_group_clients_is_revoked_only_by_the_client_that_registered_it() {
        let (_peer, mock) = shared_server(2, &[NO_REPLY]);
        let group = "test-rdma-another-clients-region";
        let (owner, user) = (
            group_client_against(&mock, group).await,
            group_client_against(&mock, group).await,
        );
        let buffer = owner
            .register_rdma_region(vec![0u8; 4096])
            .expect("registers");
        let mut revoked = Box::pin(buffer.revoked());

        let mut transferring = user.clone();
        let mut transfer = Box::pin(transferring.rdma_get(b"key", buffer, 0, 8));
        tokio::select! {
            _ = &mut transfer => panic!("unexpected reply"),
            () = wait_for_commands(&mock, 2) => (),
        }

        user.close_rdma().expect("closes");
        assert!(
            futures::poll!(&mut revoked).is_pending(),
            "the region is the owner's, so closing the user leaves it"
        );
        assert!(
            futures::poll!(&mut transfer).is_pending(),
            "closing the user does not end its transfer"
        );

        owner.close_rdma().expect("closes");
        assert!(futures::poll!(&mut revoked).is_ready());
        let cancelled = recalled(
            tokio::time::timeout(PROMPTLY, transfer)
                .await
                .expect("revoking the region ends the wait"),
            "the server may still write into the region",
        );
        assert!(
            cancelled.to_string().contains("RDMA transfer cancelled"),
            "{cancelled}"
        );
        mock.close().await;
    }

    #[tokio::test]
    async fn closing_the_borrower_preserves_a_subsequent_transport_error() {
        let (_peer, mock) = shared_server(1, &[NO_REPLY]);
        let group = "test-rdma-borrower-disconnect";
        let owner = group_client_against(&mock, group).await;
        let mut borrower = group_client_against(&mock, group).await;
        let closer = borrower.clone();
        let buffer = owner.register_rdma_region(vec![0u8; 4096]).unwrap();
        let revoker = buffer.revoker();

        let transfer = borrower.rdma_get(b"key", buffer, 0, 8);
        let disconnect = async {
            wait_for_commands(&mock, 2).await;
            closer.close_rdma().unwrap();
            assert!(
                !revoker.is_released(),
                "the borrower's close leaves the owner's region live"
            );
            mock.close().await;
        };
        let (outcome, ()) =
            tokio::time::timeout(PROMPTLY, async { tokio::join!(transfer, disconnect) })
                .await
                .expect("the connection closed with an unanswered transfer");
        let error = recalled(outcome, "the server may have received the read");
        assert_eq!(error.kind(), redis::ErrorKind::FatalReceiveError, "{error}");
        assert!(
            revoker.is_released(),
            "the unanswered read recalled the region"
        );
    }

    #[tokio::test]
    async fn a_closed_client_refuses_shared_regions() {
        let (_peer, mock) = shared_server(1, &[]);
        let mut client = group_client_against(&mock, "test-rdma-closed").await;
        let (memory, owner, released) = foreign_memory();
        let region =
            unsafe { client.register_rdma_shared_region_raw(memory, owner) }.expect("registers");

        client.close_rdma().expect("closes");
        let refused = shared_settled_error(
            client.rdma_get_shared(b"key", &region, 0, 8).await,
            "shared transfer is refused",
        );
        assert!(refused.to_string().contains("closed"), "{refused}");
        assert!(!region.is_closed(), "refused before anything was lent");

        let (other, other_owner, other_released) = foreign_memory();
        unsafe { client.register_rdma_shared_region_raw(other, other_owner) }
            .expect_err("no registration after close");
        assert!(other_released.load(std::sync::atomic::Ordering::SeqCst));
        unsafe { free_foreign_memory(other) };

        drop((region, client));
        assert!(freed_promptly(&released).await);
        unsafe { free_foreign_memory(memory) };
    }
}
