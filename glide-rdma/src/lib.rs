// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! RDMA support for Valkey GLIDE.
//!
//! An RDMA session is opened by the client sending a `BLOB.RDMA_HELLO` command with
//! its fabric endpoint. `BLOB.RDMA_GET` and `BLOB.RDMA_SET` use the RESP connection to
//! coordinate with the server, but the server performs the data transfer itself
//! against the client host memory that it registered for RDMA. The RESP reply
//! carries only a byte count and a checksum.
//!
//! `RdmaBuffer` and `LentBuffer` loans bytes to the server for the duration of
//! a transfer. The memory can be accessed again only after the loan ends. The
//! memory is host memory or, through `RdmaFabric::register_device_raw`, device
//! memory such as CUDA memory, which the crate never reads; see `MemoryKind`.
//! `RdmaSharedBuffer` and `LentWindow` do the same for host memory a window at a
//! time, so many transfers can share one registration.

#[cfg(feature = "libfabric")]
mod buffer;
mod checksum;
#[cfg(feature = "libfabric")]
mod closer;
mod command;
mod config;
#[cfg(feature = "libfabric")]
mod endpoint;
mod error;
#[cfg(feature = "libfabric")]
mod fabric;
#[cfg(feature = "libfabric")]
mod info;
#[cfg(feature = "libfabric")]
mod libfabric_dl;
#[cfg(feature = "libfabric")]
mod memory;
#[cfg(feature = "libfabric")]
mod progress;
mod region_ref;
mod session;
#[cfg(feature = "libfabric")]
mod shared;

#[cfg(feature = "libfabric")]
pub use buffer::{LentBuffer, RdmaBuffer, RdmaRevoker};
pub use checksum::checksum;
pub use command::{RdmaCommand, ReadReceipt, SetChecksum, TransferReply, hello, needs_session};
pub use config::{FabricConfig, Provider};
pub use error::RdmaError;
#[cfg(feature = "libfabric")]
pub use fabric::{OpenGroupError, PendingRegistration, RdmaFabric, RdmaSession};
#[cfg(feature = "libfabric")]
pub use libfabric_dl::{ensure_loaded, header_api_version};
#[cfg(feature = "libfabric")]
pub use memory::{Device, DeviceRuntime, DeviceSetChecksum, Host, MemoryKind};
#[cfg(feature = "libfabric")]
pub use progress::ProgressGuard;
pub use region_ref::{InvalidHex, decode_hex, encode_hex};
pub use session::Handshake;
#[cfg(feature = "libfabric")]
pub use shared::{LentWindow, RdmaSharedBuffer};
