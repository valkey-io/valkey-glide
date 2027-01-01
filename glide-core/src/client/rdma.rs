// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! The client's RDMA methods: registering memory, transferring through it, the
//! held-memory counters, and closing.
//!
//! Only built with the `rdma` feature. The rest of the RDMA support in the client
//! stays in `mod.rs`: the fields that hold the fabric and the registered regions,
//! the timeout and blocking rules for the transfer commands, and the guards that
//! refuse those commands anywhere else.

use super::{Client, DispatchPermit};

/// What an RDMA transfer hands back: the buffer when the server is known to be
/// done with it, and how the transfer went.
///
/// `M` is the kind of memory the buffer is over; see [`glide_rdma::MemoryKind`].
#[derive(Debug)]
pub enum RdmaOutcome<T, M: glide_rdma::MemoryKind = glide_rdma::Host> {
    /// The server is known to be done with the memory, so the buffer comes back.
    ///
    /// This happens in three ways:
    ///
    /// - The server answered the transfer with its result or with an error
    /// - The transfer was refused before the buffer was lent because of:
    ///   - a buffer was revoked or already registered on another fabric
    ///   - a closed client
    ///   - a full in-flight limit
    ///   - an open circuit breaker
    ///   - a window out of bounds
    /// - The handshake failed, so the transfer was never sent because:
    ///   - the server refused the handshake
    ///   - the server's handshake reply could not be read
    ///   - this client could not open its side of the session
    ///   - an earlier handshake on the same connection never finished
    ///
    ///   (In every handshake failure case but the first, the connection is
    ///   replaced and a cluster client sends the transfer again on the new one).
    Settled {
        /// The buffer that was passed in, ready for the next transfer.
        buffer: glide_rdma::RdmaBuffer<M>,
        /// The transfer's result, or why it was refused or failed.
        result: Result<T, redis::RedisError>,
    },
    /// The server may still be using the memory, so no buffer comes back.
    /// Use a fresh allocation to restart transfers immediately. For externally
    /// owned memory, wait for the supplied owner to drop before reusing it.
    ///
    /// This happens in two ways:
    ///
    /// - The transfer was cancelled or its connection failed. This holds
    ///   even if the command never reached the server.
    /// - The server's reply is neither a result nor an error. For example,
    ///   inside a `MULTI` the server answers `+QUEUED` and runs the transfer
    ///   later on `EXEC`.
    ///
    /// The buffer's region is closed, and its memory is:
    ///
    /// - freed, on efa-direct;
    /// - held until the fabric closes, on tcp (see [`Client::rdma_parked_bytes`]);
    /// - kept until the process exits, if closing the region failed (see
    ///   [`Client::rdma_leaked_bytes`]).
    Recalled(redis::RedisError),
}

/// How a transfer through a shared region ended its window loan.
///
/// Each variant describes this call. Other transfers or threads may revoke the
/// region at any time. See
/// [`Client::rdma_get_shared`] for the allocation owner's lifetime requirements.
#[derive(Debug)]
#[must_use]
pub enum RdmaSharedOutcome<T> {
    /// The window was returned, or the call was refused before lending it.
    /// The result says whether the transfer succeeded, failed or was refused.
    /// This can be returned even when the region is already closed.
    Settled(Result<T, redis::RedisError>),
    /// The call ended by recalling the whole region, including when another
    /// actor had already revoked it or its native close failed. Every window
    /// becomes unavailable for new transfers. Successful revocation wakes existing
    /// transfers. If native close fails, they may still wait for a reply or
    /// connection failure.
    ///
    /// Keep the entire allocation untouched until the registration owner drops.
    /// On tcp the fabric
    /// may retain it until it closes; after a failed close it can retain it for
    /// the rest of the process. Use a fresh allocation to resume immediately.
    Recalled(redis::RedisError),
}

impl<T> RdmaSharedOutcome<T> {
    /// Map a successful transfer's value, preserving how its loan ended.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> RdmaSharedOutcome<U> {
        match self {
            Self::Settled(result) => RdmaSharedOutcome::Settled(result.map(f)),
            Self::Recalled(error) => RdmaSharedOutcome::Recalled(error),
        }
    }
}

/// A RDMA transfer command: how it lends the buffer, how it reads the server's reply,
/// and what it makes of the bytes once the buffer is back.
trait Transfer<M: glide_rdma::MemoryKind> {
    type Reply;

    /// Build the command and lend the buffer, or hand it back with why not.
    // As in glide-rdma: a failed lend returns the buffer inside the `Err`, so the
    // caller never loses memory it registered.
    #[allow(clippy::result_large_err)]
    fn lend(
        &self,
        buffer: glide_rdma::RdmaBuffer<M>,
    ) -> Result<
        (glide_rdma::RdmaCommand, glide_rdma::LentBuffer<M>),
        (glide_rdma::RdmaBuffer<M>, glide_rdma::RdmaError),
    >;

    /// Read the server's answer into what ends the loan.
    fn parse(value: redis::Value) -> redis::RedisResult<glide_rdma::TransferReply>;

    /// Turn a reclaimed loan's receipt into the caller's result.
    fn finish(
        &self,
        buffer: &glide_rdma::RdmaBuffer<M>,
        receipt: Option<glide_rdma::ReadReceipt>,
    ) -> redis::RedisResult<Self::Reply>;
}

/// `BLOB.RDMA_GET` into the `[offset, offset + length)` window.
struct Get<'a> {
    key: &'a [u8],
    offset: usize,
    length: usize,
}

impl Transfer<glide_rdma::Host> for Get<'_> {
    type Reply = Option<glide_rdma::ReadReceipt>;

    fn lend(
        &self,
        buffer: glide_rdma::RdmaBuffer,
    ) -> Result<
        (glide_rdma::RdmaCommand, glide_rdma::LentBuffer),
        (glide_rdma::RdmaBuffer, glide_rdma::RdmaError),
    > {
        buffer.lend_for_get(self.key, self.offset, self.length)
    }

    fn parse(value: redis::Value) -> redis::RedisResult<glide_rdma::TransferReply> {
        crate::rdma::protocol::parse_read_reply(value)
    }

    /// Check the checksum the server reported against the bytes that landed.
    fn finish(
        &self,
        buffer: &glide_rdma::RdmaBuffer,
        receipt: Option<glide_rdma::ReadReceipt>,
    ) -> redis::RedisResult<Self::Reply> {
        if let Some(receipt) = &receipt {
            receipt
                .verify(&buffer.as_host()[self.offset..])
                .map_err(crate::rdma::protocol::as_redis_error)?;
        }
        Ok(receipt)
    }
}

impl Transfer<glide_rdma::Device> for Get<'_> {
    type Reply = Option<glide_rdma::ReadReceipt>;

    fn lend(
        &self,
        buffer: glide_rdma::RdmaBuffer<glide_rdma::Device>,
    ) -> Result<
        (
            glide_rdma::RdmaCommand,
            glide_rdma::LentBuffer<glide_rdma::Device>,
        ),
        (
            glide_rdma::RdmaBuffer<glide_rdma::Device>,
            glide_rdma::RdmaError,
        ),
    > {
        buffer.lend_for_get(self.key, self.offset, self.length)
    }

    fn parse(value: redis::Value) -> redis::RedisResult<glide_rdma::TransferReply> {
        crate::rdma::protocol::parse_read_reply(value)
    }

    /// Device memory cannot be read here, so the receipt goes back unchecked.
    fn finish(
        &self,
        _buffer: &glide_rdma::RdmaBuffer<glide_rdma::Device>,
        receipt: Option<glide_rdma::ReadReceipt>,
    ) -> redis::RedisResult<Self::Reply> {
        Ok(receipt)
    }
}

/// `BLOB.RDMA_SET` out of the `[offset, offset + length)` window.
struct Set<'a, M: glide_rdma::MemoryKind> {
    key: &'a [u8],
    offset: usize,
    length: usize,
    checksum: M::SetChecksum,
}

impl<M: glide_rdma::MemoryKind> Transfer<M> for Set<'_, M> {
    type Reply = ();

    fn lend(
        &self,
        buffer: glide_rdma::RdmaBuffer<M>,
    ) -> Result<
        (glide_rdma::RdmaCommand, glide_rdma::LentBuffer<M>),
        (glide_rdma::RdmaBuffer<M>, glide_rdma::RdmaError),
    > {
        buffer.lend_for_set(self.key, self.offset, self.length, self.checksum)
    }

    fn parse(value: redis::Value) -> redis::RedisResult<glide_rdma::TransferReply> {
        crate::rdma::protocol::parse_write_reply(value)
    }

    fn finish(
        &self,
        _buffer: &glide_rdma::RdmaBuffer<M>,
        _receipt: Option<glide_rdma::ReadReceipt>,
    ) -> redis::RedisResult<()> {
        Ok(())
    }
}

/// End a loan the server is done with. `reply` is what the server answered: the
/// transfer's result or the error it replied with. A handshake failure that kept
/// the transfer from being sent counts as an error reply.
fn reclaim_rdma_loan<M: glide_rdma::MemoryKind>(
    loan: glide_rdma::LentBuffer<M>,
    reply: Result<glide_rdma::TransferReply, redis::RedisError>,
) -> RdmaOutcome<Option<glide_rdma::ReadReceipt>, M> {
    let (reply, error) = match reply {
        Ok(reply) => (reply, None),
        Err(error) => {
            // `server_is_done_with` accepts every `ExtensionError`, including
            // ones the client built, which prove nothing about the server. None
            // should reach a transfer; catch one in tests if it does.
            debug_assert!(
                !crate::rdma::looks_built_locally(&error),
                "handing back a buffer after a client error: {error}"
            );
            (glide_rdma::TransferReply::Failed, Some(error))
        }
    };
    // SAFETY: `reply` is the server's answer to this loan's command or an error
    // that `crate::rdma::server_is_done_with` accepts, so the server is done with
    // the window.
    let (buffer, result) = match unsafe { loan.reclaim(reply) } {
        Ok((buffer, receipt)) => (buffer, error.map_or(Ok(receipt), Err)),
        Err((buffer, error)) => (buffer, Err(crate::rdma::protocol::as_redis_error(error))),
    };
    RdmaOutcome::Settled { buffer, result }
}

/// End a loan the server may still be using: close the region, then free its
/// memory on efa-direct or park it until the fabric closes on tcp. No buffer comes
/// back.
fn recall_rdma_loan<T, M: glide_rdma::MemoryKind>(
    loan: glide_rdma::LentBuffer<M>,
    error: redis::RedisError,
) -> RdmaOutcome<T, M> {
    // If the region fails to close, the server may still reach the memory. The
    // loan that comes back is dropped here, which keeps that memory for the life
    // of the process and counts it as leaked; the close is never tried again.
    let _ = loan.recall();
    RdmaOutcome::Recalled(error)
}

impl Client {
    /// Register memory for the server to transfer data into or out of.
    ///
    /// Registration is expensive and pins pages against `RLIMIT_MEMLOCK`, so a
    /// caller should register a region once and advertise windows of it per
    /// transfer rather than registering per operation.
    ///
    /// `memory` must own its bytes, as a `Vec<u8>` or `Box<[u8]>` does. For memory
    /// the owner keeps reaching through its own pointer, such as memory a C caller
    /// allocated, use [`Self::register_rdma_region_raw`] instead: wrapping that
    /// pointer in an `AsMut` type and passing it here is undefined behavior; see
    /// [`glide_rdma::RdmaFabric::register`].
    ///
    /// The region is revoked when the client is closed with [`Self::close_rdma`].
    pub fn register_rdma_region(
        &self,
        memory: impl AsMut<[u8]> + Send + 'static,
    ) -> Result<glide_rdma::RdmaBuffer, redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        self.rdma_regions
            .register(rdma_fabric, |pending| pending.register(memory))
    }

    /// Register memory owned outside Rust, such as memory a C caller allocated,
    /// by its address.
    ///
    /// Use this instead of [`Self::register_rdma_region`] when the owner keeps its
    /// own pointer to the memory and reads or writes through it between transfers;
    /// see [`glide_rdma::RdmaFabric::register_raw`] for why.
    ///
    /// `owner` is dropped once the fabric is done with the memory, which is when the
    /// memory may be freed. It is dropped at once if registration fails, including
    /// when the client has no RDMA configuration or is closed.
    ///
    /// The region is revoked when the client is closed with [`Self::close_rdma`].
    ///
    /// # Safety
    ///
    /// The same as [`glide_rdma::RdmaFabric::register_raw`].
    pub unsafe fn register_rdma_region_raw(
        &self,
        memory: std::ptr::NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<glide_rdma::RdmaBuffer, redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        // SAFETY: the caller upholds `register_raw`'s contract.
        self.rdma_regions.register(rdma_fabric, |pending| unsafe {
            pending.register_raw(memory, owner)
        })
    }

    /// Register device memory, such as CUDA memory, owned outside Rust, by its
    /// address. `runtime` names the device runtime it belongs to.
    ///
    /// The client must have been created with device memory enabled in its RDMA
    /// configuration. The buffer that comes back is never read or written here, so
    /// [`Self::rdma_set_device`] takes a [`glide_rdma::DeviceSetChecksum`] for it,
    /// and [`Self::rdma_get_device`] leaves checking the landed bytes to the caller.
    /// Synchronizing device work with transfers is also left to the caller; see
    /// [`glide_rdma::RdmaFabric::register_device_raw`].
    ///
    /// `owner` is dropped as for [`Self::register_rdma_region_raw`], and the region
    /// is revoked when the client is closed with [`Self::close_rdma`].
    ///
    /// # Safety
    ///
    /// The same as [`glide_rdma::RdmaFabric::register_device_raw`].
    pub unsafe fn register_rdma_device_region_raw(
        &self,
        memory: std::ptr::NonNull<[u8]>,
        runtime: glide_rdma::DeviceRuntime,
        owner: impl Send + 'static,
    ) -> Result<glide_rdma::RdmaBuffer<glide_rdma::Device>, redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        // SAFETY: the caller upholds `register_device_raw`'s contract.
        self.rdma_regions.register(rdma_fabric, |pending| unsafe {
            pending.register_device_raw(memory, runtime, owner)
        })
    }

    /// [`Self::register_rdma_device_region_raw`] for host memory registered as
    /// device memory, so tests run the device path without a GPU, on the tcp
    /// provider. Only in builds with the `rdma-tcp-dev` feature.
    ///
    /// # Safety
    ///
    /// The same as [`Self::register_rdma_region_raw`].
    #[cfg(feature = "rdma-tcp-dev")]
    #[doc(hidden)]
    pub unsafe fn register_rdma_system_as_device_raw(
        &self,
        memory: std::ptr::NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<glide_rdma::RdmaBuffer<glide_rdma::Device>, redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        // SAFETY: the caller upholds `register_system_as_device`'s contract.
        self.rdma_regions.register(rdma_fabric, |pending| unsafe {
            pending.register_system_as_device(memory, owner)
        })
    }

    /// Bytes of registered memory this client is holding back because transfers
    /// ended before the server was known to be done with them, so the server might
    /// still write into them. Only grows while the client lives.
    ///
    /// Stays at zero on efa-direct, where closing a region stops the server's writes.
    /// On tcp, which is for development, every transfer whose buffer does not come
    /// back holds its memory: one that was cancelled, abandoned, lost its
    /// connection, or got a reply that was neither a result nor an error; see
    /// [`RdmaOutcome`].
    ///
    /// This count covers every client on the same fabric. Parked memory is freed
    /// when the last fabric handle drops, including those held by clients,
    /// buffers, loans and sessions. If any region failed to close, the fabric
    /// keeps the parked memory for the life of the process.
    ///
    /// To start with a fresh fabric, give new clients another group name. After
    /// a failed close, new clients of the same group also get a fresh fabric.
    ///
    /// # Errors
    ///
    /// When the client was created without an RDMA configuration.
    pub fn rdma_parked_bytes(&self) -> Result<usize, redis::RedisError> {
        Ok(self.require_rdma_fabric()?.parked_bytes())
    }

    /// Bytes retained for the life of the process because their region failed to
    /// close. Cleanup counts the allocation when it keeps the memory, which can
    /// be later than the failed close.
    ///
    /// A failed close needs a device or driver error, so this should stay at zero.
    /// Once it is not, the server might still write into that memory, so it is never
    /// freed, and this client's other held memory ([`Self::rdma_parked_bytes`]) can no
    /// longer be freed either. Each failure is also logged at error level.
    ///
    /// Watch this against a threshold of your own, and restart the process once it is
    /// passed. Until then, a new client can keep transferring with newly registered
    /// memory.
    ///
    /// Like [`Self::rdma_parked_bytes`], this counts every client on this client's
    /// fabric. Once a close fails, the fabric leaves its group: a new client
    /// of the group opens a fresh fabric, which refuses regions from the old one.
    ///
    /// # Errors
    ///
    /// When the client was created without an RDMA configuration.
    pub fn rdma_leaked_bytes(&self) -> Result<usize, redis::RedisError> {
        Ok(self.require_rdma_fabric()?.leaked_bytes())
    }

    /// Cancel every transfer this client has in flight through its own regions,
    /// and refuse new transfers, shared ones included.
    ///
    /// Revokes every region registered through this client or any clone of it.
    /// The server can then no longer reach that memory. Bytes that landed
    /// before the revoke stay.
    ///
    /// Shared regions are not revoked: they belong to the fabric, not this client;
    /// see [`glide_rdma::RdmaSharedBuffer::revoke`]. So transfers through them
    /// carry on until the server replies. To cancel one, successfully revoke its
    /// region, which ends every transfer through it. Nor are buffers that another
    /// client with the same `group` in [`RdmaSetting::Shared`](crate::rdma::RdmaSetting::Shared)
    /// registered, even when this client transfers through them:
    /// closing that client, or revoking them, cancels such a transfer.
    ///
    /// When libfabric cannot close a region, that region stays registered
    /// and a transfer using it keeps waiting for the server's reply. Every other
    /// region is still revoked.
    pub fn close_rdma(&self) -> Result<(), redis::RedisError> {
        self.rdma_regions.close()
    }

    /// Read a value directly into the `[offset, offset + length)` window of
    /// registered memory.
    ///
    /// The buffer is lent to the server for the transfer and handed back with
    /// the result once the server is known to be done with it; see
    /// [`RdmaOutcome`].
    ///
    /// `Ok(None)` means the key does not exist. `Ok(Some(receipt))` means the
    /// bytes are already in the window by the time this returns and match the
    /// checksum the server reported.
    pub async fn rdma_get(
        &mut self,
        key: &[u8],
        buffer: glide_rdma::RdmaBuffer,
        offset: usize,
        length: usize,
    ) -> RdmaOutcome<Option<glide_rdma::ReadReceipt>> {
        let get = Get {
            key,
            offset,
            length,
        };
        self.transfer(&get, buffer).await
    }

    /// [`Self::rdma_get`] into device memory from
    /// [`Self::register_rdma_device_region_raw`].
    ///
    /// Device memory cannot be read here, so the landed bytes are not checked.
    /// `Ok(Some(receipt))` means they are in the window, and `receipt.checksum` is
    /// the server's CRC-32c of them, for the caller to check if it wants to. When
    /// device work may read them is as [`glide_rdma::RdmaFabric::register_device_raw`]
    /// says.
    pub async fn rdma_get_device(
        &mut self,
        key: &[u8],
        buffer: glide_rdma::RdmaBuffer<glide_rdma::Device>,
        offset: usize,
        length: usize,
    ) -> RdmaOutcome<Option<glide_rdma::ReadReceipt>, glide_rdma::Device> {
        let get = Get {
            key,
            offset,
            length,
        };
        self.transfer(&get, buffer).await
    }

    /// Store a value the server reads directly out of the `[offset, offset + length)`
    /// window of registered memory.
    ///
    /// `checksum` decides whether the server checks the bytes it read against a
    /// CRC-32c before storing them, refusing them if they differ; see
    /// [`glide_rdma::SetChecksum`].
    ///
    /// Hands the buffer back as [`Self::rdma_get`] does.
    pub async fn rdma_set(
        &mut self,
        key: &[u8],
        buffer: glide_rdma::RdmaBuffer,
        offset: usize,
        length: usize,
        checksum: glide_rdma::SetChecksum,
    ) -> RdmaOutcome<()> {
        let set = Set {
            key,
            offset,
            length,
            checksum,
        };
        self.transfer(&set, buffer).await
    }

    /// [`Self::rdma_set`] out of device memory from
    /// [`Self::register_rdma_device_region_raw`].
    ///
    /// Device memory cannot be read here, so `checksum` is a
    /// [`glide_rdma::DeviceSetChecksum`]: none, or one the caller computed. Device
    /// work that writes the window must have finished first; see
    /// [`glide_rdma::RdmaFabric::register_device_raw`].
    pub async fn rdma_set_device(
        &mut self,
        key: &[u8],
        buffer: glide_rdma::RdmaBuffer<glide_rdma::Device>,
        offset: usize,
        length: usize,
        checksum: glide_rdma::DeviceSetChecksum,
    ) -> RdmaOutcome<(), glide_rdma::Device> {
        let set = Set::<glide_rdma::Device> {
            key,
            offset,
            length,
            checksum,
        };
        self.transfer(&set, buffer).await
    }

    /// The steps every transfer runs, in this order:
    ///
    /// 1. [`Self::check_rdma_buffer`], then [`Self::rdma_preflight`].
    /// 2. [`Transfer::lend`], which builds the command and lends the buffer, or
    ///    refuses a window out of bounds.
    /// 3. [`Self::rdma_transfer`], which sends the command and ends the loan.
    /// 4. [`Transfer::finish`] once the buffer is back.
    ///
    /// A refusal in step 1 or 2 hands the buffer straight back since nothing has
    /// been lent yet. So a check that every transfer needs belongs in step 1.
    async fn transfer<M: glide_rdma::MemoryKind, T: Transfer<M>>(
        &mut self,
        transfer: &T,
        buffer: glide_rdma::RdmaBuffer<M>,
    ) -> RdmaOutcome<T::Reply, M> {
        if let Err(error) = self.check_rdma_buffer(&buffer) {
            // A close marks the client closed before it revokes each region, so
            // the buffer may not be revoked yet. Wait for the close to reach it, so
            // the caller sees the region revoked, as it is about to be, rather than
            // usable. Waited for here and not in the check, which only borrows the
            // buffer: a `RdmaBuffer` is not `Sync`, so holding that borrow across an
            // `.await` would stop the transfer's future being `Send`.
            if self.rdma_regions.is_closed() {
                self.rdma_regions.close_finished().await;
            }
            return RdmaOutcome::Settled {
                buffer,
                result: Err(error),
            };
        }
        let permit = match self.rdma_preflight().await {
            Ok(permit) => permit,
            Err(error) => {
                if self.rdma_regions.is_closed() {
                    self.rdma_regions.close_finished().await;
                }
                return RdmaOutcome::Settled {
                    buffer,
                    result: Err(error),
                };
            }
        };
        let (command, loan) = match transfer.lend(buffer) {
            Ok(lent) => lent,
            Err((buffer, error)) => {
                return RdmaOutcome::Settled {
                    buffer,
                    result: Err(crate::rdma::protocol::as_redis_error(error)),
                };
            }
        };
        match self.rdma_transfer(command, loan, permit, T::parse).await {
            RdmaOutcome::Settled { buffer, result } => {
                let result = result.and_then(|receipt| transfer.finish(&buffer, receipt));
                RdmaOutcome::Settled { buffer, result }
            }
            RdmaOutcome::Recalled(error) => RdmaOutcome::Recalled(error),
        }
    }

    /// Send a lent buffer's command and end the loan, as [`RdmaOutcome`] describes.
    ///
    /// The loan ends one of two ways:
    ///
    /// - Reclaimed, handing the buffer back, when `parse` accepts the reply or
    ///   [`crate::rdma::server_is_done_with`] accepts the error.
    /// - Recalled, closing the region first, in every other case: a reply `parse`
    ///   rejects, any other error, or a revoke that wins the race against the
    ///   reply.
    ///
    /// A reply `parse` rejects is recalled because the server may have queued the
    /// transfer rather than run it, as it does inside a `MULTI` (`+QUEUED`).
    /// [`Self::rdma_preflight`] refuses an open `MULTI`, but cannot catch one that
    /// a clone opens after admission while this transfer waits to be sent.
    ///
    /// A reply proves the server is done only with the attempt it answers. That
    /// is enough, because the cluster client sends a transfer again only when the
    /// server refused it without running it, or when it was never sent. So no
    /// earlier attempt can still be using the memory.
    ///
    /// A connection error with `is_command_not_sent()` is still recalled unless
    /// the handshake built it, preserving the owned-buffer behavior.
    ///
    /// `permit` is what [`Self::rdma_preflight`] returned in [`Self::transfer`],
    /// before the buffer was lent.
    ///
    /// If this future is dropped, so is the loan, which also closes the region.
    async fn rdma_transfer<M: glide_rdma::MemoryKind>(
        &mut self,
        command: glide_rdma::RdmaCommand,
        loan: glide_rdma::LentBuffer<M>,
        permit: DispatchPermit,
        parse: fn(redis::Value) -> redis::RedisResult<glide_rdma::TransferReply>,
    ) -> RdmaOutcome<Option<glide_rdma::ReadReceipt>, M> {
        let mut command = crate::rdma::protocol::redis_command(&command);
        let cmd_name = super::CmdName::of(&command);
        // Keep the in-flight slot on `command` until this function returns, past
        // a revoke that ends the dispatch while the transfer may still be in
        // flight, and past the recall below.
        let mut permit = permit;
        permit.attach_slot_to(&mut command);
        let reply = tokio::select! {
            // A reply that is ready wins over a revoke that is also ready: the
            // transfer did finish, so the caller should hear that it did.
            biased;
            reply = self.dispatch(permit, &mut command, cmd_name, None) => Some(reply),
            () = loan.revoked() => None,
        };
        match reply {
            Some(Ok(value)) => match parse(value) {
                Ok(reply) => reclaim_rdma_loan(loan, Ok(reply)),
                Err(error) => recall_rdma_loan(loan, error),
            },
            Some(Err(error)) => {
                // Decided before the error is rewritten as a cancellation below.
                let server_is_done = crate::rdma::server_is_done_with(&error);
                if server_is_done {
                    reclaim_rdma_loan(loan, Err(error))
                } else {
                    let cause = self.rdma_cancel_cause(&loan).await;
                    let error = crate::rdma::cancelled_if(Err(error), cause)
                        .expect_err("an error stays an error");
                    recall_rdma_loan(loan, error)
                }
            }
            None => {
                // The revoke fired, so something cancelled the transfer.
                let cause = self.rdma_cancel_cause(&loan).await;
                let error = crate::rdma::cancellation(
                    cause.unwrap_or(crate::rdma::CancelCause::RegionRevoked),
                );
                recall_rdma_loan(loan, error)
            }
        }
    }

    /// Check for an open `MULTI`, reconcile IAM, then take a dispatch permit.
    /// [`Self::transfer`] runs these checks before lending, so a refusal hands
    /// the owned buffer back. The send uses the returned permit.
    ///
    /// A transfer sent while a `MULTI` is open would be queued, and the server would
    /// answer `+QUEUED` instead of replying to the transfer. [`Self::rdma_transfer`]
    /// would then have to recall the buffer, since the queued transfer can still use
    /// it on `EXEC`. Refusing here hands it back instead.
    ///
    /// The rest of [`Self::send_command`] is skipped on purpose: `BLOB.*` is what
    /// `refuse_direct_command` refuses, it does not open or close a transaction, and
    /// it is not a pubsub command. Shared windows use [`Self::shared_preflight`].
    /// Their direct connections read the current IAM token when reconnecting,
    /// so revoking a window during admission leaves a pending rotation intact.
    async fn rdma_preflight(&mut self) -> Result<DispatchPermit, redis::RedisError> {
        self.check_rdma_transaction()?;
        self.reconcile_iam_before_dispatch().await?;
        let permit = DispatchPermit::take(self).await?;
        self.check_rdma_transaction()?;
        self.check_rdma_open()?;
        Ok(permit)
    }

    fn check_rdma_transaction(&self) -> Result<(), redis::RedisError> {
        if self.multi_active.load(std::sync::atomic::Ordering::Acquire) {
            return Err(crate::rdma::protocol::configuration_error(
                "an RDMA transfer cannot run inside an open MULTI; send EXEC or DISCARD first"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn check_rdma_open(&self) -> Result<(), redis::RedisError> {
        if self.rdma_regions.is_closed() {
            return Err(crate::rdma::protocol::cancelled(
                "the client is closed, so it cannot start a transfer",
            ));
        }
        Ok(())
    }

    /// What cancelled the transfer that lent `loan`, if anything.
    ///
    /// A close revokes only this client's regions. Wait for it to finish before
    /// checking whether the transfer's region was actually revoked.
    fn rdma_cancel_cause<M: glide_rdma::MemoryKind>(
        &self,
        loan: &glide_rdma::LentBuffer<M>,
    ) -> impl std::future::Future<Output = Option<crate::rdma::CancelCause>> + '_ {
        let revoker = loan.revoker();
        async move {
            let cause = if self.rdma_regions.is_closed() {
                self.rdma_regions.close_finished().await;
                crate::rdma::CancelCause::ClientClosed
            } else {
                crate::rdma::CancelCause::RegionRevoked
            };
            revoker.is_released().then_some(cause)
        }
    }

    /// Refuse a buffer this client cannot transfer through, naming why.
    fn check_rdma_buffer<M: glide_rdma::MemoryKind>(
        &self,
        buffer: &glide_rdma::RdmaBuffer<M>,
    ) -> Result<(), redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        if !buffer.is_registered_on(rdma_fabric) {
            return Err(crate::rdma::protocol::configuration_error(
                "buffer is registered on a different fabric".to_string(),
            ));
        }
        self.check_rdma_open()?;
        if buffer.is_revoked() {
            return Err(crate::rdma::protocol::cancelled(
                "the region was revoked, so nothing can transfer through it",
            ));
        }
        Ok(())
    }

    /// The fabric this client opened or an error naming what is missing.
    fn require_rdma_fabric(&self) -> Result<&glide_rdma::RdmaFabric, redis::RedisError> {
        self.rdma_fabric
            .as_ref()
            .map(crate::rdma::Fabric::get)
            .ok_or_else(|| {
                crate::rdma::protocol::configuration_error(
                    "this client has no RDMA fabric: pass an RDMA configuration when creating it"
                        .to_string(),
                )
            })
    }
}

/// Transfers through a shared region. Clients sharing its fabric via
/// [`RdmaSetting::Shared`](crate::rdma::RdmaSetting::Shared) with the same `group`
/// may use it at once, a window each. The region belongs to the fabric, so
/// [`Client::close_rdma`] leaves it alone.
impl Client {
    /// Register memory owned outside Rust as a shared region.
    ///
    /// # Safety
    ///
    /// The same as [`glide_rdma::RdmaFabric::register_shared_raw`].
    pub unsafe fn register_rdma_shared_region_raw(
        &self,
        memory: std::ptr::NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<glide_rdma::RdmaSharedBuffer, redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        if self.rdma_regions.is_closed() {
            return Err(crate::rdma::protocol::cancelled(
                "the client is closed, so it cannot register memory",
            ));
        }
        // SAFETY: the caller upholds `register_shared_raw`'s contract.
        unsafe { rdma_fabric.register_shared_raw(memory, owner) }
            .map_err(crate::rdma::protocol::as_redis_error)
    }

    /// [`Self::rdma_get`] through a window of a shared region.
    ///
    /// Returns [`RdmaSharedOutcome::Settled`] when refused before lending or
    /// when the window is handed back: the server replied with a result or an
    /// error, or the transfer was never sent, such as when the connection was
    /// lost before it went out. The following cases return
    /// [`RdmaSharedOutcome::Recalled`] and recall the whole region:
    ///
    /// - A reply that is neither, such as `+QUEUED` from a `MULTI` a clone opened
    ///   on the connection, since the server may still run the transfer.
    /// - A read the server says ran past the window, which may have reached other
    ///   windows.
    /// - A connection lost after the transfer may have gone out.
    /// - A region revoked while the transfer has a lent window.
    ///
    /// Successful revocation wakes existing transfers on any thread or client.
    /// If native close fails, the region refuses new loans, but existing transfers
    /// may still wait for a reply or connection failure.
    ///
    /// Each variant describes this call. After `Settled(Err(_))`, use
    /// [`glide_rdma::RdmaSharedBuffer::is_closed`] to check whether the region
    /// still accepts new loans. A sibling can revoke the region after that check.
    /// If the region is closed or the outcome is `Recalled`, keep the allocation
    /// untouched until the registration owner drops. `Recalled` can include
    /// a failed native close.
    ///
    /// Dropping a transfer after lending its window returns no outcome and
    /// queues a revoke on the fabric's closing thread. Leave the entire allocation
    /// untouched until the owner supplied at registration is dropped. The fabric
    /// can retain the memory after [`glide_rdma::RdmaFabric::wait_for_closes`] returns,
    /// including for the rest of the process if revocation failed. Register a
    /// fresh allocation to resume transfers immediately.
    pub async fn rdma_get_shared(
        &mut self,
        key: &[u8],
        region: &glide_rdma::RdmaSharedBuffer,
        offset: usize,
        length: usize,
    ) -> RdmaSharedOutcome<Option<glide_rdma::ReadReceipt>> {
        let permit = match self.shared_preflight(region).await {
            Ok(permit) => permit,
            Err(error) => return RdmaSharedOutcome::Settled(Err(error)),
        };
        let (command, loan) = match region.lend_for_get(key, offset, length) {
            Ok(lent) => lent,
            Err(error) => {
                return RdmaSharedOutcome::Settled(Err(crate::rdma::protocol::as_redis_error(
                    error,
                )));
            }
        };
        self.shared_transfer(
            command,
            loan,
            permit,
            crate::rdma::protocol::parse_read_reply,
        )
        .await
    }

    /// [`Self::rdma_set`] through a window of a shared region. Ends as
    /// [`Self::rdma_get_shared`] does, including when dropped once its window is
    /// lent.
    pub async fn rdma_set_shared(
        &mut self,
        key: &[u8],
        region: &glide_rdma::RdmaSharedBuffer,
        offset: usize,
        length: usize,
        checksum: glide_rdma::SetChecksum,
    ) -> RdmaSharedOutcome<()> {
        let permit = match self.shared_preflight(region).await {
            Ok(permit) => permit,
            Err(error) => return RdmaSharedOutcome::Settled(Err(error)),
        };
        let (command, loan) = match region.lend_for_set(key, offset, length, checksum) {
            Ok(lent) => lent,
            Err(error) => {
                return RdmaSharedOutcome::Settled(Err(crate::rdma::protocol::as_redis_error(
                    error,
                )));
            }
        };
        self.shared_transfer(
            command,
            loan,
            permit,
            crate::rdma::protocol::parse_write_reply,
        )
        .await
        .map(|_| ())
    }

    /// [`Self::rdma_transfer`] for a lent window.
    async fn shared_transfer(
        &mut self,
        command: glide_rdma::RdmaCommand,
        loan: glide_rdma::LentWindow,
        permit: DispatchPermit,
        parse: fn(redis::Value) -> redis::RedisResult<glide_rdma::TransferReply>,
    ) -> RdmaSharedOutcome<Option<glide_rdma::ReadReceipt>> {
        let mut command = crate::rdma::protocol::redis_command(&command);
        let cmd_name = super::CmdName::of(&command);
        let mut permit = permit;
        permit.attach_slot_to(&mut command);
        let revoked = loan.revoked();
        let reply = tokio::select! {
            // As in `rdma_transfer`: a reply that is ready wins over a revoke.
            biased;
            reply = self.dispatch(permit, &mut command, cmd_name, None) => Some(reply),
            () = revoked => None,
        };
        let reclaim = |loan: glide_rdma::LentWindow, reply| {
            // SAFETY: as in `reclaim_rdma_loan`.
            match unsafe { loan.reclaim(reply) } {
                Err(error @ glide_rdma::RdmaError::PayloadTooLarge { .. }) => {
                    // Reclaim revoked the region; checksum errors leave it alone.
                    RdmaSharedOutcome::Recalled(crate::rdma::protocol::as_redis_error(error))
                }
                result => RdmaSharedOutcome::Settled(
                    result.map_err(crate::rdma::protocol::as_redis_error),
                ),
            }
        };
        match reply {
            Some(Ok(value)) => match parse(value) {
                Ok(reply) => reclaim(loan, reply),
                Err(error) => {
                    let _ = loan.recall();
                    RdmaSharedOutcome::Recalled(error)
                }
            },
            Some(Err(error)) if crate::rdma::server_is_done_with(&error) => {
                // As in `reclaim_rdma_loan`.
                debug_assert!(
                    !crate::rdma::looks_built_locally(&error),
                    "handing back a window after a client error: {error}"
                );
                match reclaim(loan, glide_rdma::TransferReply::Failed) {
                    RdmaSharedOutcome::Settled(result) => {
                        RdmaSharedOutcome::Settled(result.and(Err(error)))
                    }
                    RdmaSharedOutcome::Recalled(error) => RdmaSharedOutcome::Recalled(error),
                }
            }
            Some(Err(error)) if crate::rdma::never_sent(&error) => {
                // Unlike `rdma_transfer`, which recalls it: a recall here would end
                // every transfer through the region, not just this one.
                // SAFETY: `never_sent` says no attempt of this command is running.
                unsafe { loan.cancel_unsent() };
                RdmaSharedOutcome::Settled(Err(error))
            }
            Some(Err(error)) => {
                let cause = self.shared_cancel_cause(&loan);
                let _ = loan.recall();
                RdmaSharedOutcome::Recalled(
                    crate::rdma::cancelled_if(Err(error), cause).expect_err("stays an error"),
                )
            }
            None => {
                let cause = self.shared_cancel_cause(&loan);
                let _ = loan.recall();
                RdmaSharedOutcome::Recalled(crate::rdma::cancellation(
                    cause.unwrap_or(crate::rdma::CancelCause::RegionRevoked),
                ))
            }
        }
    }

    /// Only a revoke cancels a shared transfer: closing the client leaves the region.
    fn shared_cancel_cause(
        &self,
        loan: &glide_rdma::LentWindow,
    ) -> Option<crate::rdma::CancelCause> {
        loan.is_revoked()
            .then_some(crate::rdma::CancelCause::RegionRevoked)
    }

    async fn shared_preflight(
        &mut self,
        region: &glide_rdma::RdmaSharedBuffer,
    ) -> Result<DispatchPermit, redis::RedisError> {
        let rdma_fabric = self.require_rdma_fabric()?;
        if !region.is_registered_on(rdma_fabric) {
            return Err(crate::rdma::protocol::configuration_error(
                "region is registered on a different fabric. Use the same `group` in \
                 `RdmaSetting::Shared` for every client that uses it. If its fabric had \
                 a close failure, register a fresh allocation on the new fabric \
                 (see `rdma_leaked_bytes`)"
                    .to_string(),
            ));
        }
        self.check_rdma_open()?;
        if region.is_revoked() {
            return Err(crate::rdma::protocol::cancelled(
                "the region was revoked, so nothing can transfer through it",
            ));
        }
        tokio::select! {
            biased;
            () = region.revoked() => Err(crate::rdma::cancellation(crate::rdma::CancelCause::RegionRevoked)),
            permit = async {
                self.check_rdma_transaction()?;
                if self.is_pool_managed.load(std::sync::atomic::Ordering::Acquire) {
                    self.prepare_for_borrow().await?;
                }
                let permit = DispatchPermit::take(self).await?;
                self.check_rdma_transaction()?;
                self.check_rdma_open()?;
                Ok(permit)
            } => permit,
        }
    }
}
