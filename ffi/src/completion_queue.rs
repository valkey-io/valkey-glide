// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Batched completion delivery (PoC).
//!
//! A binding whose runtime pays a lot for every call from a foreign thread (Go:
//! each cgo callback from a Rust thread has to acquire a Go P and wake an M) can
//! pass [`completion_success_callback`] and [`completion_failure_callback`] as
//! its async client callbacks. They do not call into the binding: they append the
//! result to one process-wide queue and, only when the queue goes from "nobody
//! notified" to "notified", write to an eventfd. The binding waits on that
//! eventfd with its own poller and drains many completions per
//! [`completion_queue_take`] call.

use crate::CommandResponse;
use glide_core::errors::RequestErrorType;
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

/// One finished request. Exactly one of `response` and `error_message` is non-null.
#[repr(C)]
pub struct Completion {
    /// The `request_id` the binding passed to `command`.
    pub request_id: usize,
    /// Owned by the receiver; free with `free_command_response`.
    pub response: *const CommandResponse,
    /// Owned by the receiver; free with [`free_completion_error`].
    pub error_message: *mut c_char,
    pub error_type: RequestErrorType,
}

// SAFETY: the pointers are owned by the queue entry and handed over to exactly one receiver.
unsafe impl Send for Completion {}

struct Queue {
    items: VecDeque<Completion>,
    notified: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    items: VecDeque::new(),
    notified: false,
});
static EVENT_FD: AtomicI32 = AtomicI32::new(-1);

fn push(completion: Completion) {
    let notify = {
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        queue.items.push_back(completion);
        !std::mem::replace(&mut queue.notified, true)
    };
    if notify {
        signal(EVENT_FD.load(Ordering::Acquire));
    }
}

#[cfg(target_os = "linux")]
fn signal(fd: i32) {
    if fd >= 0 {
        let one: u64 = 1;
        // A full counter (EAGAIN) still leaves the fd readable, so the result is ignored.
        unsafe { libc::write(fd, &one as *const u64 as *const libc::c_void, 8) };
    }
}

#[cfg(not(target_os = "linux"))]
fn signal(_fd: i32) {}

/// Creates the process-wide queue's eventfd (non-blocking, close-on-exec) on the first
/// call and returns it; later calls return the same fd. Returns -1 if eventfd fails, and
/// always on targets without eventfd: the binding then keeps the per-response callbacks.
#[cfg(not(target_os = "linux"))]
#[unsafe(no_mangle)]
pub extern "C" fn completion_queue_init() -> i32 {
    -1
}

/// Creates the process-wide queue's eventfd (non-blocking, close-on-exec) on the first
/// call and returns it; later calls return the same fd. Returns -1 if eventfd fails.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub extern "C" fn completion_queue_init() -> i32 {
    let current = EVENT_FD.load(Ordering::Acquire);
    if current >= 0 {
        return current;
    }
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return -1;
    }
    match EVENT_FD.compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => fd,
        Err(existing) => {
            unsafe { libc::close(fd) };
            existing
        }
    }
}

/// Success callback that queues the response instead of calling into the binding.
///
/// # Safety
/// `message` must be a heap (arena) response, i.e. the client was created with
/// `allow_stack_response = false`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn completion_success_callback(
    request_id: usize,
    message: *const CommandResponse,
) {
    push(Completion {
        request_id,
        response: message,
        error_message: std::ptr::null_mut(),
        error_type: RequestErrorType::Unspecified,
    });
}

/// Failure callback that copies the message and queues it.
///
/// # Safety
/// `error_message` must be null or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn completion_failure_callback(
    request_id: usize,
    error_message: *const c_char,
    error_type: RequestErrorType,
) {
    let copy = if error_message.is_null() {
        CString::default()
    } else {
        unsafe { CStr::from_ptr(error_message) }.to_owned()
    };
    push(Completion {
        request_id,
        response: std::ptr::null(),
        error_message: copy.into_raw(),
        error_type,
    });
}

/// Moves up to `capacity` completions into `out` and returns how many it moved.
/// When this empties the queue, the next completion writes to the eventfd again.
///
/// # Safety
/// `out` must point to `capacity` writable `Completion` slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn completion_queue_take(out: *mut Completion, capacity: usize) -> usize {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let count = queue.items.len().min(capacity);
    for i in 0..count {
        let item = queue.items.pop_front().expect("count <= len");
        unsafe { out.add(i).write(item) };
    }
    if queue.items.is_empty() {
        queue.notified = false;
    }
    count
}

/// Frees an error message delivered in a [`Completion`].
///
/// # Safety
/// `error_message` must come from a [`Completion`] and be freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn free_completion_error(error_message: *mut c_char) {
    if !error_message.is_null() {
        drop(unsafe { CString::from_raw(error_message) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn queues_and_drains_in_order() {
        let fd = completion_queue_init();
        assert!(fd >= 0);
        unsafe {
            completion_success_callback(7, std::ptr::null());
            let msg = CString::new("boom").unwrap();
            completion_failure_callback(8, msg.as_ptr(), RequestErrorType::Timeout);
        }
        let mut out: Vec<Completion> = Vec::with_capacity(4);
        let n = unsafe { completion_queue_take(out.as_mut_ptr(), 4) };
        unsafe { out.set_len(n) };
        let ids: Vec<usize> = out.iter().map(|c| c.request_id).collect();
        assert!(ids.ends_with(&[7, 8]));
        let err = out.last().unwrap();
        assert_eq!(
            unsafe { CStr::from_ptr(err.error_message) }
                .to_str()
                .unwrap(),
            "boom"
        );
        assert!(matches!(err.error_type, RequestErrorType::Timeout));
        unsafe { free_completion_error(err.error_message) };
        assert!(!QUEUE.lock().unwrap().notified);
    }
}
