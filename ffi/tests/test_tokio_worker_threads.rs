// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// `GLIDE_TOKIO_WORKER_THREADS` is read from the process environment, so this test has a binary
// of its own: no other test runs while it sets the variable.

use glide_core::connection_request::{ConnectionRequest, NodeAddress};
use glide_core::errors::RequestErrorType;
use glide_ffi::*;
use protobuf::Message;
use std::ffi::{CStr, c_char};

unsafe extern "C-unwind" fn ignore_success(_: usize, _: *const CommandResponse) {}
unsafe extern "C-unwind" fn ignore_failure(_: usize, _: *const c_char, _: RequestErrorType) {}

#[test]
fn async_client_is_created_with_a_huge_worker_thread_count() {
    // usize::MAX, not 65: without the cap, Tokio builds 65 or 1000 workers without error and runs
    // out of memory near 1e8, so only an overflow-sized count reproduces the crash.
    // SAFETY: this binary runs no other test, so nothing reads the environment concurrently.
    unsafe { std::env::set_var("GLIDE_TOKIO_WORKER_THREADS", usize::MAX.to_string()) };
    let mut request = ConnectionRequest::new();
    request.lazy_connect = true;
    let mut address = NodeAddress::new();
    address.host = "127.0.0.1".into();
    address.port = 1;
    request.addresses.push(address);
    let bytes = request.write_to_bytes().unwrap();
    let client_type = ClientType::AsyncClient {
        success_callback: ignore_success,
        failure_callback: ignore_failure,
        allow_stack_response: false,
    };
    unsafe {
        let response = create_client(bytes.as_ptr(), bytes.len(), &client_type, None, None, 0);
        let (client, error) = ((*response).conn_ptr, (*response).connection_error_message);
        assert!(
            error.is_null(),
            "{}",
            CStr::from_ptr(error).to_string_lossy()
        );
        close_client(client);
        free_connection_response(response as *mut ConnectionResponse);
    }
}
