// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use crate::task::JoinHandle;
use std::{
    future::Future,
    task::{Context, Poll},
};

pub struct Runtime;

pub struct EnterGuard;

#[derive(Clone)]
pub struct Handle;

#[derive(Debug)]
pub struct TryCurrentError;

#[derive(Debug, PartialEq, Eq)]
pub enum RuntimeFlavor {
    CurrentThread,
    MultiThread,
}

impl Handle {
    pub fn enter(&self) -> EnterGuard {
        EnterGuard
    }

    /// The mock never establishes a runtime context, so there is never a
    /// current handle.
    pub fn try_current() -> Result<Handle, TryCurrentError> {
        Err(TryCurrentError)
    }

    pub fn runtime_flavor(&self) -> RuntimeFlavor {
        RuntimeFlavor::MultiThread
    }
}

impl Runtime {
    pub fn enter(&self) -> EnterGuard {
        EnterGuard
    }

    pub fn handle(&self) -> Handle {
        Handle
    }

    pub fn shutdown_background(self) {}

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let waker = std::task::Waker::noop();
        let context = &mut Context::from_waker(waker);
        match std::pin::pin!(future).poll(context) {
            Poll::Ready(result) => result,
            _ => panic!("No result found"),
        }
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        // Polled once right away, as a worker thread would, so a task that needs
        // no I/O (a command on the mock client) finishes and runs its callbacks.
        // A task still pending (a pubsub listener) is never polled again.
        let mut future = Box::pin(future);
        let context = &mut Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(context) {
            Poll::Ready(output) => JoinHandle {
                future: Box::pin(std::future::ready(output)),
            },
            Poll::Pending => JoinHandle { future },
        }
    }
}

pub struct Builder;

impl Builder {
    pub fn new_multi_thread() -> Builder {
        Builder
    }

    pub fn new_current_thread() -> Builder {
        Builder
    }

    pub fn enable_all(&mut self) -> &mut Self {
        self
    }

    pub fn worker_threads(&mut self, _val: usize) -> &mut Self {
        self
    }

    pub fn thread_name(&mut self, _val: impl Into<String>) -> &mut Self {
        self
    }

    pub fn thread_stack_size(&mut self, _val: usize) -> &mut Self {
        self
    }

    pub fn build(&mut self) -> Result<Runtime, std::io::Error> {
        Ok(Runtime)
    }
}
