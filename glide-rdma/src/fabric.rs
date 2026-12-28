// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::buffer::{HostMemory, RdmaBuffer, RdmaRevoker};
use crate::closer::Closer;
use crate::config::FabricConfig;
use crate::endpoint::{LibfabricEndpoint, RegisteredMemory, Registration, RegistrationState};
use crate::error::RdmaError;
use crate::memory::{Device, DeviceRuntime, MemoryKind};
use crate::progress::{ProgressDriver, ProgressGuard};
use crate::region_ref::RegionRef;
use crate::session::Handshake;
use crate::shared::RdmaSharedBuffer;

/// One address vector entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PeerHandle(u64);

/// The client's libfabric domain representing one network device open for use.
///
/// # What blocks
///
/// These calls can wait on libfabric, for microseconds on tcp and up to
/// milliseconds on efa for large regions, so avoid making them on an async
/// runtime's worker thread where that matters:
///
/// - [`Self::register`]: registers the memory, after waiting for any region this
///   fabric is still closing.
/// - [`Self::open_session`] and dropping an [`RdmaSession`]: edit the address
///   vector, which waits for any region closing at that moment.
/// - [`RdmaBuffer::revoke`], [`RdmaSharedBuffer::revoke`], [`crate::RdmaRevoker::revoke`],
///   [`crate::LentBuffer::recall`] and [`crate::LentWindow::recall`]: close the region
///   before returning.
/// - [`Self::wait_for_closes`]: waits for the regions of buffers dropped before it.
/// - Lending a window of an [`RdmaSharedBuffer`], ending one with
///   [`crate::LentWindow::reclaim`] or [`crate::LentWindow::cancel_unsent`], and
///   [`RdmaSharedBuffer::is_closed`]: can wait for a close of its region already
///   under way. A reclaim that finds a read ran past its window closes the region
///   before returning.
/// - Dropping the last handle to the fabric, from any thread but its closing
///   thread: stops the progress thread and closes the endpoint.
///
/// Dropping an [`RdmaBuffer`], an [`RdmaSharedBuffer`], a [`crate::LentBuffer`] or a
/// [`crate::LentWindow`] does not block: the fabric's closing thread closes the
/// region and then frees or parks the memory.
#[derive(Clone, Debug)]
pub struct RdmaFabric {
    inner: Arc<FabricInner>,
}

/// A registration whose revoker can be recorded before memory is pinned.
#[derive(Debug)]
pub struct PendingRegistration<'a> {
    fabric: &'a RdmaFabric,
    state: Arc<RegistrationState>,
}

impl PendingRegistration<'_> {
    /// If revoked before the native registration, it fails with [`RdmaError::Revoked`].
    /// Otherwise this revokes the registered region.
    pub fn revoker(&self) -> RdmaRevoker {
        RdmaRevoker::new(self.state.handle())
    }

    /// Register host memory as in [`RdmaFabric::register`].
    pub fn register(
        self,
        memory: impl AsMut<[u8]> + Send + 'static,
    ) -> Result<RdmaBuffer, RdmaError> {
        self.register_host(HostMemory::new(memory))
    }

    /// Register caller-owned memory as in [`RdmaFabric::register_raw`].
    ///
    /// # Safety
    ///
    /// As for [`RdmaFabric::register_raw`].
    pub unsafe fn register_raw(
        self,
        memory: NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<RdmaBuffer, RdmaError> {
        // SAFETY: the caller upholds `from_raw`'s contract.
        self.register_host(unsafe { HostMemory::from_raw(memory, owner) })
    }

    /// Register caller-owned device memory as in [`RdmaFabric::register_device_raw`].
    ///
    /// # Safety
    ///
    /// As for [`RdmaFabric::register_device_raw`].
    pub unsafe fn register_device_raw(
        self,
        memory: NonNull<[u8]>,
        runtime: DeviceRuntime,
        owner: impl Send + 'static,
    ) -> Result<RdmaBuffer<Device>, RdmaError> {
        if !self.fabric.inner.device_memory {
            return Err(RdmaError::Configuration(
                "this fabric was opened without device memory; enable device memory in \
                 the RDMA configuration to register it"
                    .into(),
            ));
        }
        // SAFETY: the caller upholds `from_raw`'s contract except that device memory
        // is never read or written through `bytes`.
        let host = unsafe { HostMemory::from_raw(memory, owner) };
        self.register_memory(host, |endpoint, bytes| {
            // SAFETY: as for `register_memory`, and `bytes` is memory of `runtime`.
            unsafe { endpoint.register_remote_device(bytes, runtime) }
        })
    }

    /// Register test host memory as device memory, as [`RdmaFabric::register_system_as_device`].
    ///
    /// # Safety
    ///
    /// As for [`RdmaFabric::register_raw`].
    #[cfg(any(test, feature = "tcp-dev"))]
    #[doc(hidden)]
    pub unsafe fn register_system_as_device(
        self,
        memory: NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<RdmaBuffer<Device>, RdmaError> {
        // SAFETY: the caller upholds the raw registration contract.
        let host = unsafe { HostMemory::from_raw(memory, owner) };
        self.register_memory(host, |endpoint, bytes| {
            // SAFETY: this test allocation is host memory, represented as device memory.
            unsafe { endpoint.register_remote_device(bytes, DeviceRuntime::SystemForTests) }
        })
    }

    fn register_host(self, host: HostMemory) -> Result<RdmaBuffer, RdmaError> {
        self.register_memory(host, |endpoint, bytes| {
            // SAFETY: as for `register_memory`.
            unsafe { endpoint.register_remote(bytes) }
        })
    }

    fn register_memory<M: MemoryKind>(
        self,
        host: HostMemory,
        pin: impl FnOnce(&mut LibfabricEndpoint, NonNull<[u8]>) -> Result<RegisteredMemory, RdmaError>,
    ) -> Result<RdmaBuffer<M>, RdmaError> {
        if host.len() == 0 {
            return Err(RdmaError::Configuration("cannot register 0 bytes".into()));
        }
        self.fabric.wait_for_closes();
        // `host` outlives the registration, including a failure to pin it.
        let registration = self.state.register(self.fabric, || {
            pin(&mut self.fabric.endpoint(), host.bytes_ptr())
        })?;
        let region_ref = self.fabric.region_ref(&registration);
        Ok(RdmaBuffer::new(
            registration,
            region_ref,
            host,
            self.fabric.clone(),
        ))
    }
}

#[derive(Debug)]
struct FabricInner {
    /// Closes regions for the buffers and loans dropped on this fabric. Every
    /// close it has queued holds a handle to the fabric, so by the time this
    /// drops it has nothing left to run.
    closer: Closer,
    /// `None` for efa-direct.
    progress: Option<ProgressDriver>,
    endpoint: Mutex<LibfabricEndpoint>,
    parked: Mutex<Vec<HostMemory>>,
    /// Total length of `parked`, readable without the lock.
    parked_bytes: AtomicUsize,
    /// Bytes kept for the life of the process because their region failed to close.
    leaked_bytes: AtomicUsize,
    /// Whether a region on this fabric failed to close. `RegionState::Abandoned` then
    /// holds the fabric, so it can never close. Set at the failed close, which can be
    /// long before [`Self::leaked_bytes`] counts the memory when its owner drops.
    has_abandoned_region: AtomicBool,
    /// [`crate::config::Provider::close_stops_writes`] for this fabric's provider.
    close_stops_writes: bool,
    /// Opened with [`FabricConfig::with_device_memory`], so device memory can be
    /// registered.
    device_memory: bool,
    address: Vec<u8>,
    uses_virtual_addressing: bool,
    /// Every peer address currently in the address vector and how many sessions
    /// depend on it.
    peers: Mutex<HashMap<Vec<u8>, PeerEntry>>,
    #[cfg(test)]
    hooks: tests::CloseHooks,
}

#[derive(Debug)]
struct PeerEntry {
    handle: PeerHandle,
    /// Sessions holding this address. At zero the entry leaves the address vector.
    sessions: usize,
}

/// One RESP connection's RDMA session.
/// The server holds an RDMA session for each new client connection, so
/// this is the client-side version of RDMA sessions.
#[derive(Debug)]
pub struct RdmaSession {
    fabric: RdmaFabric,
    addresses: Vec<Vec<u8>>,
}

impl Drop for RdmaSession {
    fn drop(&mut self) {
        self.fabric.release_peers(&self.addresses);
    }
}

/// A group rejected the request, or its first member could not open the fabric.
#[derive(Debug, thiserror::Error)]
pub enum OpenGroupError {
    /// The name was empty or the group's existing configuration differed.
    #[error("fabric configuration error: {0}")]
    GroupConfiguration(String),
    /// The error returned by [`RdmaFabric::open`].
    #[error(transparent)]
    Fabric(#[from] RdmaError),
}

impl RdmaFabric {
    /// Open an endpoint for `config`.
    pub fn open(config: &FabricConfig) -> Result<Self, RdmaError> {
        crate::libfabric_dl::ensure_loaded()?;
        let endpoint = LibfabricEndpoint::open(config)?;
        let address = endpoint.local_address()?;
        let uses_virtual_addressing = endpoint.uses_virtual_addressing();
        let progress = config
            .provider()
            .needs_manual_progress()
            .then(|| ProgressDriver::new(endpoint.completion_queue()));
        Ok(Self {
            inner: Arc::new(FabricInner {
                closer: Closer::start()?,
                progress,
                endpoint: Mutex::new(endpoint),
                parked: Mutex::new(Vec::new()),
                parked_bytes: AtomicUsize::new(0),
                leaked_bytes: AtomicUsize::new(0),
                has_abandoned_region: AtomicBool::new(false),
                close_stops_writes: config.provider().close_stops_writes(),
                device_memory: config.device_memory(),
                address,
                uses_virtual_addressing,
                peers: Mutex::new(HashMap::new()),
                #[cfg(test)]
                hooks: tests::CloseHooks::default(),
            }),
        })
    }

    /// The fabric of `group`, opened for `config` if nothing holds it, so that
    /// clients naming one group share one endpoint and the memory registered on
    /// it. Held weakly: the fabric closes once its last holder drops. Groups are per
    /// process: in a forked child no group holds a fabric until a client of it opens one.
    ///
    /// A fabric that can never close, because one of its regions failed to close,
    /// leaves its group: clients already on it keep it, and the group's next client
    /// opens a new one. Memory registered on the old fabric does not serve the new.
    ///
    /// # Errors
    ///
    /// When `group` is empty, when it is open with a configuration other than
    /// `config`, or as [`Self::open`].
    pub fn open_in_group(group: &str, config: &FabricConfig) -> Result<Self, RdmaError> {
        Self::try_open_in_group(group, config).map_err(|err| match err {
            OpenGroupError::GroupConfiguration(message) => RdmaError::Configuration(message),
            OpenGroupError::Fabric(err) => err,
        })
    }

    /// Like [`Self::open_in_group`], distinguishing a rejected group configuration
    /// from errors returned by [`Self::open`].
    pub fn try_open_in_group(group: &str, config: &FabricConfig) -> Result<Self, OpenGroupError> {
        if group.is_empty() {
            return Err(OpenGroupError::GroupConfiguration(
                "a fabric group name must not be empty".into(),
            ));
        }
        // Drop any upgraded fabric after releasing `groups`. Its parked memory
        // owners can run caller code that opens a group.
        let existing;
        // Held across the open, so two clients starting together open one fabric.
        let mut groups = groups().lock().unwrap_or_else(PoisonError::into_inner);
        // Reap dead entries without keeping unrelated fabrics alive.
        groups.retain(|(_, _, fabric)| fabric.strong_count() > 0);
        if let Some(index) = groups.iter().position(|(name, _, _)| name == group) {
            let (_, open, fabric) = &groups[index];
            existing = fabric.upgrade();
            if let Some(inner) = &existing
                && !inner.has_abandoned_region.load(Ordering::Relaxed)
            {
                if open != config {
                    return Err(OpenGroupError::GroupConfiguration(format!(
                        "fabric group {group:?} is open with {open}, but a client of it asked for \
                         {config}"
                    )));
                }
                return Ok(Self {
                    inner: Arc::clone(inner),
                });
            }
            groups.swap_remove(index);
        }
        let fabric = Self::open(config)?;
        groups.push((
            group.to_string(),
            config.clone(),
            Arc::downgrade(&fabric.inner),
        ));
        #[cfg(test)]
        {
            drop(groups);
            tests::after_group_unlock();
        }
        Ok(fabric)
    }

    /// Start a registration that another thread can revoke while it waits for
    /// the fabric's closing thread.
    pub fn pending_registration(&self) -> PendingRegistration<'_> {
        PendingRegistration {
            fabric: self,
            state: RegistrationState::pending(),
        }
    }

    /// Register host memory for the server to RMA against.
    ///
    /// Registration is expensive and pins pages against `RLIMIT_MEMLOCK`, so reuse a
    /// buffer, lending a different window of it to each transfer, rather than
    /// registering per transfer.
    ///
    /// Waits first for every region this fabric is still closing, so the pages of
    /// a buffer dropped just before are no longer pinned.
    ///
    /// `memory` must own its bytes, as a `Vec<u8>` or `Box<[u8]>` does, so that
    /// nothing outside it can reach them. `memory.as_mut()` is called once, here,
    /// and every later access goes through the slice it returns. A write through
    /// any other pointer to the same bytes invalidates that slice, and then every
    /// later transfer is undefined behavior. So an `AsMut` wrapper around a raw
    /// pointer the owner keeps using, such as memory a C caller allocated, is
    /// unsound here, even with an `unsafe impl Send`. Use [`Self::register_raw`]
    /// for that.
    pub fn register(
        &self,
        memory: impl AsMut<[u8]> + Send + 'static,
    ) -> Result<RdmaBuffer, RdmaError> {
        self.pending_registration().register(memory)
    }

    /// Register memory owned outside Rust, such as memory a C caller allocated,
    /// by its address.
    ///
    /// Use this instead of [`Self::register`] when the owner keeps its own pointer to
    /// the memory and reads or writes through it between transfers: to fill a window
    /// before a set, or read one after a get. Any `&mut [u8]` the owner could hand to
    /// [`Self::register`] would be invalidated by such a write, and every later
    /// transfer would read through an invalid pointer. This forms a reference only
    /// for the moment a transfer, [`RdmaBuffer::as_host`] or
    /// [`RdmaBuffer::as_host_mut`] reads or writes the memory.
    ///
    /// `owner` is dropped once the fabric is done with the memory, exactly when a
    /// value passed to [`Self::register`] would be. That is when the memory may be
    /// freed, and never before. It is dropped at once if registration fails.
    ///
    /// # Safety
    ///
    /// * `memory` must be valid for reads and writes, stay at the same address,
    ///   and be safe to use from any thread, until `owner` is dropped.
    /// * Nothing else may read or write the memory while a transfer of it is in
    ///   flight, or while a slice returned by [`RdmaBuffer::as_host`] or
    ///   [`RdmaBuffer::as_host_mut`] is alive.
    pub unsafe fn register_raw(
        &self,
        memory: NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<RdmaBuffer, RdmaError> {
        // SAFETY: the caller upholds the same contract.
        unsafe { self.pending_registration().register_raw(memory, owner) }
    }

    /// Register device memory, such as CUDA memory, owned outside Rust, by its
    /// address. `runtime` names the device runtime it belongs to.
    ///
    /// The returned buffer is a [`RdmaBuffer<Device>`], which never reads or writes
    /// the memory: it has no [`RdmaBuffer::as_host`], a set cannot compute a
    /// checksum of it, and a get hands back the server's checksum without checking
    /// the landed bytes against it.
    ///
    /// The NIC reaches the memory directly, outside the device runtime's ordering,
    /// and this crate synchronizes nothing with the device. That is left to the
    /// caller:
    ///
    /// * Device work that writes a window must have finished before a set of it is
    ///   lent, for example by synchronizing its stream. CUDA calls such as
    ///   `cudaMemset`, or `cudaMemcpy` from pageable host memory, can return before
    ///   their writes land, unless the allocation has
    ///   `CU_POINTER_ATTRIBUTE_SYNC_MEMOPS` set.
    /// * Device work must not touch a window while a get of it is in flight. Device
    ///   work that reads the landed bytes must be submitted after the get returns,
    ///   since work already running may see stale ones. On a device whose
    ///   `CU_DEVICE_ATTRIBUTE_GPU_DIRECT_RDMA_WRITES_ORDERING` does not order them,
    ///   the caller first calls `cuFlushGPUDirectRDMAWrites`, which is a no-op where
    ///   the device does.
    ///
    /// The fabric must have been opened with [`FabricConfig::with_device_memory`].
    /// `owner` is dropped as for [`Self::register_raw`], at once if registration fails.
    ///
    /// For CUDA memory, make the primary context of the memory's GPU current on the
    /// calling thread first, for example with `cudaSetDevice`. libfabric uses that
    /// context to look up the memory and never sets one itself.
    ///
    /// Without it, registration over dmabuf fails, and libfabric logs
    /// `CUDA_ERROR_INVALID_CONTEXT`. libfabric 2.6.0 also fails when another GPU's
    /// context is current. After a failed dmabuf registration, libfabric may stop
    /// using dmabuf for the rest of the process. The peer memory path
    /// (`FI_HMEM_CUDA_USE_DMABUF=0`) does not need a context.
    ///
    /// # Safety
    ///
    /// * `memory` must be memory of `runtime`, allocated, and stay at the
    ///   same address until `owner` is dropped.
    /// * Nothing else may write the memory while a transfer of it is in flight.
    pub unsafe fn register_device_raw(
        &self,
        memory: NonNull<[u8]>,
        runtime: DeviceRuntime,
        owner: impl Send + 'static,
    ) -> Result<RdmaBuffer<Device>, RdmaError> {
        // SAFETY: the caller upholds the same contract.
        unsafe {
            self.pending_registration()
                .register_device_raw(memory, runtime, owner)
        }
    }

    /// Whether the provider opened this fabric with `FI_HMEM`.
    #[cfg(test)]
    pub(crate) fn offers_device_memory(&self) -> bool {
        self.endpoint().offers_device_memory()
    }

    /// Host memory registered as device memory through `FI_HMEM_SYSTEM`, so tests
    /// drive the device path on providers without a GPU, such as tcp.
    ///
    /// Unlike [`Self::register_device_raw`], this does not need a fabric opened with
    /// [`FabricConfig::with_device_memory`]: the memory is host memory, which needs no
    /// `FI_HMEM`. Only in builds with the `tcp-dev` feature, for tests.
    ///
    /// # Safety
    ///
    /// As for [`Self::register_raw`].
    #[cfg(any(test, feature = "tcp-dev"))]
    #[doc(hidden)]
    pub unsafe fn register_system_as_device(
        &self,
        memory: NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<RdmaBuffer<Device>, RdmaError> {
        // SAFETY: the caller upholds `register_raw`'s contract.
        unsafe {
            self.pending_registration()
                .register_system_as_device(memory, owner)
        }
    }

    /// Register memory owned outside Rust as a [`RdmaSharedBuffer`].
    ///
    /// # Safety
    ///
    /// As [`Self::register_raw`], except that the caller may keep using the memory
    /// that no transfer holds:
    ///
    /// * A window is held from the `lend_for_get` or `lend_for_set` call that lends
    ///   it until [`crate::LentWindow::reclaim`] or [`crate::LentWindow::cancel_unsent`]
    ///   returns. Lending a set may read the window for its checksum, and reclaiming a
    ///   get reads it to verify.
    /// * Once a loan ends without a reply, by [`crate::LentWindow::recall`] or by
    ///   being dropped, the server may still write any window that was lent, so the
    ///   caller must leave all of the memory alone until `owner` is dropped. On tcp
    ///   that is once the fabric closes, and if the region failed to close, never.
    pub unsafe fn register_shared_raw(
        &self,
        memory: NonNull<[u8]>,
        owner: impl Send + 'static,
    ) -> Result<RdmaSharedBuffer, RdmaError> {
        // SAFETY: the caller upholds `register_raw`'s contract.
        unsafe { self.register_raw(memory, owner) }.map(RdmaBuffer::into_shared)
    }

    /// Open one RDMA session for one RESP connection.
    pub fn open_session(&self, handshake: &Handshake) -> Result<RdmaSession, RdmaError> {
        let mut held: Vec<Vec<u8>> = Vec::with_capacity(handshake.peers.len());
        for address in &handshake.peers {
            if let Err(error) = self.hold_peer(address) {
                // Give back what this call took, so a half-opened session leaves
                // the address vector as it found it.
                self.release_peers(&held);
                return Err(error);
            }
            held.push(address.clone());
        }
        Ok(RdmaSession {
            fabric: self.clone(),
            addresses: held,
        })
    }

    /// Take a reference to `address`, inserting it if this is the first.
    fn hold_peer(&self, address: &[u8]) -> Result<(), RdmaError> {
        let mut peers = self.peers();
        if let Some(entry) = peers.get_mut(address) {
            entry.sessions += 1;
            return Ok(());
        }
        let handle = PeerHandle(self.endpoint().fi_av_insert(address)?);
        peers.insert(
            address.to_vec(),
            PeerEntry {
                handle,
                sessions: 1,
            },
        );
        Ok(())
    }

    /// Give back one reference to each address, releasing any that reach zero.
    fn release_peers(&self, addresses: &[Vec<u8>]) {
        let mut peers = self.peers();
        for address in addresses {
            let Some(entry) = peers.get_mut(address) else {
                continue;
            };
            entry.sessions -= 1;
            if entry.sessions == 0 {
                let entry = peers.remove(address).expect("just looked it up");
                let _ = self.endpoint().fi_av_remove(entry.handle.0);
            }
        }
    }

    fn peers(&self) -> MutexGuard<'_, HashMap<Vec<u8>, PeerEntry>> {
        self.inner
            .peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Drive progress until the returned guard drops.
    /// Hold it across a transfer's RESP round trip so the server's RMA is serviced.
    /// `None` when the provider needs no polling, which is the efa-direct case.
    #[must_use]
    pub fn drive_progress(&self) -> Option<ProgressGuard> {
        self.inner.progress.as_ref().map(ProgressDriver::drive)
    }

    /// Close a region on this fabric's closing thread rather than the caller's:
    /// `close` runs there with this handle, which keeps the fabric open until
    /// it has.
    pub(crate) fn close_later(self, close: impl FnOnce(&RdmaFabric) + Send + 'static) {
        let queue = self.inner.closer.queue();
        queue.submit(Box::new(move || close(&self)));
    }

    /// Whether the calling thread is this fabric's closing thread, running a close.
    pub(crate) fn is_closing_thread(&self) -> bool {
        self.inner.closer.is_current_thread()
    }

    /// How many threads are in [`Self::wait_for_closes`].
    #[cfg(test)]
    pub(crate) fn closes_waited_for(&self) -> usize {
        self.inner.closer.queue().waiting()
    }

    /// Wait until every [`RdmaBuffer`], [`crate::LentBuffer`],
    /// [`crate::RdmaSharedBuffer`] and [`crate::LentWindow`] dropped on this fabric
    /// before this call has finished closing its region and has freed, parked or
    /// leaked its memory.
    ///
    /// Dropping one of them only queues that work for the fabric's closing
    /// thread. Call this when the caller needs it done, for example before
    /// handing back memory it does not own: once this returns, the memory of
    /// such a buffer has been dropped unless it was parked or leaked, which
    /// [`Self::parked_bytes`] and [`Self::leaked_bytes`] count.
    ///
    /// Buffers dropped while this waits are not waited for. Called from the
    /// closing thread itself, it returns at once.
    pub fn wait_for_closes(&self) {
        self.inner.closer.queue().wait_until_idle();
    }

    /// Dispose of the memory of a loan that ended without the server's reply.
    /// `closed` is whether its region closed successfully.
    ///
    /// The memory is freed now when the region closed on a provider whose close also
    /// stops writes already in flight, parked until this fabric closes when it closed
    /// on any other provider, and leaked when it failed to close.
    pub(crate) fn release_unanswered(&self, host: HostMemory, closed: bool) {
        if !closed {
            self.leak(host);
        } else if self.inner.close_stops_writes {
            drop(host);
        } else {
            self.park(host);
        }
    }

    /// Keep `host` allocated for the life of the process because its region failed
    /// to close, and count it in [`Self::leaked_bytes`].
    ///
    /// The memory is forgotten before anything else runs, so even a panic while
    /// counting or logging cannot free memory the server may still write to.
    pub(crate) fn leak(&self, host: HostMemory) {
        let bytes = host.len();
        std::mem::forget(host);
        self.note_leaked(bytes);
    }

    /// Count `bytes` the caller is keeping for the life of the process because their
    /// region failed to close.
    ///
    /// A failed close means the device may still let the server write into the
    /// memory, so it can never safely be freed. It also keeps this fabric open for
    /// good, so nothing parked on it is freed either.
    fn note_leaked(&self, bytes: usize) {
        let total = self.inner.leaked_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        glide_logger::log_error(
            "rdma fabric",
            format!(
                "an RDMA memory region failed to close, so its {bytes} bytes stay allocated \
                 until the process exits ({total} bytes in all), and this fabric can no \
                 longer close. Create a new client to keep transferring; restart the \
                 process when the leaked total passes your threshold"
            ),
        );
    }

    /// Record that a region on this fabric failed to close and now holds the fabric
    /// for good, so [`Self::open_in_group`] stops handing it out.
    pub(crate) fn note_abandoned_region(&self) {
        self.inner
            .has_abandoned_region
            .store(true, Ordering::Relaxed);
    }

    /// Keep `host` allocated until this fabric closes; see [`crate::LentBuffer`].
    /// Only the endpoint closing guarantees no accepted write can still land in it.
    fn park(&self, host: HostMemory) {
        let bytes = host.len();
        self.inner
            .parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(host);
        let total = self.inner.parked_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        glide_logger::log_debug(
            "rdma fabric",
            format!(
                "parked {bytes} bytes of registered memory until the fabric closes, {total} in all"
            ),
        );
    }

    /// Bytes parked by loans that ended without a reply. Only grows; freed when the
    /// last handle drops, and every buffer, loan and session on the fabric holds one.
    /// To get them back sooner, drop this fabric's buffers and create a new client,
    /// which opens a new fabric. In a fabric group, every client of the group holds
    /// the fabric, so all of them must drop.
    ///
    /// Stays at zero on efa-direct, where a successful close stops the server's writes
    /// and the memory is freed at once.
    pub fn parked_bytes(&self) -> usize {
        self.inner.parked_bytes.load(Ordering::Relaxed)
    }

    /// Bytes kept for the life of the process because their region failed to close.
    /// Only grows.
    ///
    /// After a failed close the device may still let the server write into the memory,
    /// so it is never freed, and this fabric can never close, which also keeps any
    /// [`Self::parked_bytes`] for good. Such a fabric leaves its group, so a new client
    /// opens a new fabric even when it names the same group; see
    /// [`Self::open_in_group`]. A failed close needs a device or driver error,
    /// and each one is logged at error level.
    ///
    /// Restart the process when the leaked total passes your chosen threshold.
    pub fn leaked_bytes(&self) -> usize {
        self.inner.leaked_bytes.load(Ordering::Relaxed)
    }

    /// Whether `self` and `other` are the same open fabric, rather than two opened
    /// separately.
    pub(crate) fn is(&self, other: &RdmaFabric) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// This endpoint's local fabric address.
    pub fn local_address(&self) -> &[u8] {
        &self.inner.address
    }

    /// Close a fid belonging to this domain, returning libfabric's result code.
    pub(crate) fn fi_close(&self, fid: *mut glide_libfabric_sys::bindgen::fid) -> i32 {
        #[cfg(test)]
        if self.inner.hooks.record_close() {
            return -libc::EBUSY;
        }
        // this is the domain synchronization lock
        let _domain = self.endpoint();
        // SAFETY: the caller owns `fid`, it is live, and is closed exactly once. The
        // guard above excludes every other call into this domain for the duration.
        unsafe { glide_libfabric_sys::bindgen::fi_close(fid) }
    }

    fn endpoint(&self) -> MutexGuard<'_, LibfabricEndpoint> {
        self.inner
            .endpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn region_ref(&self, registration: &Registration) -> RegionRef {
        RegionRef {
            remote_key: registration.remote_key(),
            remote_address: if self.inner.uses_virtual_addressing {
                registration.address()
            } else {
                // for offset-addressed providers like tcp
                0
            },
        }
    }
}

type Groups = Vec<(String, FabricConfig, std::sync::Weak<FabricInner>)>;

/// The fabric groups of this process, as glide-core's `fork_slot` keeps its globals.
///
/// A forked child gets an empty table and leaks the inherited one without dropping
/// it: the child has none of the threads of the fabrics in it, and its lock may be
/// held by a thread that did not survive the fork.
fn groups() -> &'static Mutex<Groups> {
    struct Table {
        epoch: u64,
        groups: Mutex<Groups>,
    }
    static TABLE: AtomicPtr<Table> = AtomicPtr::new(std::ptr::null_mut());

    let epoch = process_epoch();
    let mut seen = TABLE.load(Ordering::Acquire);
    loop {
        // SAFETY: a published table is never freed.
        if let Some(table) = unsafe { seen.as_ref() }
            && table.epoch == epoch
        {
            return &table.groups;
        }
        let fresh = Box::into_raw(Box::new(Table {
            epoch,
            groups: Mutex::new(Vec::new()),
        }));
        match TABLE.compare_exchange(seen, fresh, Ordering::AcqRel, Ordering::Acquire) {
            // `seen` is null or inherited, and leaked on purpose.
            // SAFETY: just published, and never freed.
            Ok(_) => return unsafe { &(*fresh).groups },
            Err(current) => {
                // SAFETY: `fresh` was never published.
                drop(unsafe { Box::from_raw(fresh) });
                seen = current;
            }
        }
    }
}

/// Changes in a forked child, by glide-core's `fork_slot` rule: on Linux a token in a
/// `MADV_WIPEONFORK` page, which the kernel zeroes in every child, so it holds for a
/// fork that skips `pthread_atfork` handlers; elsewhere, or where `madvise` fails,
/// the process id.
pub(crate) fn process_epoch() -> u64 {
    #[cfg(target_os = "linux")]
    if let Some(cell) = wipe_on_fork_cell() {
        let token = cell.load(Ordering::Acquire);
        if token != 0 {
            return token;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        let token = (nanos ^ (u64::from(std::process::id()) << 32)) | 1;
        return match cell.compare_exchange(0, token, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => token,
            Err(winner) => winner,
        };
    }
    // shortcut: a grandchild forked from a child that never opened a group, and given the
    // pid of the exited grandparent that did, takes its table; upgrade with fork_slot.rs,
    // which has the same limit, e.g. to a pthread_atfork counter.
    u64::from(std::process::id())
}

#[cfg(target_os = "linux")]
fn wipe_on_fork_cell() -> Option<&'static std::sync::atomic::AtomicU64> {
    // Null until decided, for good. Dangling stands for "no page": it is never a
    // page address.
    static CELL: AtomicPtr<std::sync::atomic::AtomicU64> = AtomicPtr::new(std::ptr::null_mut());
    let unavailable = NonNull::dangling().as_ptr();
    let mut cell = CELL.load(Ordering::Acquire);
    if cell.is_null() {
        // SAFETY: maps and advises a fresh page of our own; it is unmapped only if
        // never published.
        unsafe {
            let len = libc::sysconf(libc::_SC_PAGESIZE) as usize;
            let page = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            // Kernels before 4.14, or a sandbox that denies it, fail here.
            let ours = if page == libc::MAP_FAILED {
                unavailable
            } else if libc::madvise(page, len, libc::MADV_WIPEONFORK) == 0 {
                // A new anonymous page is all zeros.
                page.cast()
            } else {
                libc::munmap(page, len);
                unavailable
            };
            cell = match CELL.compare_exchange(
                std::ptr::null_mut(),
                ours,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => ours,
                Err(winner) => {
                    if ours != unavailable {
                        libc::munmap(ours.cast(), len);
                    }
                    winner
                }
            };
        }
    }
    // SAFETY: a published page is never unmapped.
    (cell != unavailable).then(|| unsafe { &*cell })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::RdmaFabric;
    use crate::config::{FabricConfig, Provider};
    use crate::error::RdmaError;
    use crate::progress::ProgressDriver;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    thread_local! {
        static AFTER_GROUP_UNLOCK: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn after_group_unlock() {
        if let Some(callback) = AFTER_GROUP_UNLOCK.take() {
            callback();
        }
    }

    impl RdmaFabric {
        /// How many distinct peer addresses the address vector currently holds.
        fn peer_count(&self) -> usize {
            self.peers().len()
        }

        /// How many buffers' memory is parked until this fabric closes.
        pub(crate) fn parked(&self) -> usize {
            self.inner
                .parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len()
        }

        /// How many handles hold this fabric open, this one included.
        pub(crate) fn holders(&self) -> usize {
            std::sync::Arc::strong_count(&self.inner)
        }

        /// How many transfers are keeping the progress thread polling.
        pub(crate) fn transfers_in_flight(&self) -> usize {
            self.inner
                .progress
                .as_ref()
                .map_or(0, ProgressDriver::active)
        }

        /// Make the next `count` calls to [`RdmaFabric::fi_close`] on this fabric fail.
        pub(crate) fn fail_next_closes(&self, count: u32) {
            self.inner.hooks.failures.store(count, Ordering::SeqCst);
        }

        /// How many times [`RdmaFabric::fi_close`] has been called on this fabric.
        pub(crate) fn close_calls(&self) -> u32 {
            self.inner.hooks.calls.load(Ordering::SeqCst)
        }

        /// Hold every [`RdmaFabric::fi_close`] on this fabric until the guard drops,
        /// standing in for a close that takes a long time.
        pub(crate) fn hold_closes(&self) -> MutexGuard<'_, ()> {
            self.inner
                .hooks
                .gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }
    }

    /// Per fabric, because closes run on the fabric's closing thread, not the test's.
    #[derive(Debug, Default)]
    pub(super) struct CloseHooks {
        /// How many of the next `fi_close` calls fail without closing.
        failures: AtomicU32,
        /// Calls to `fi_close`, failed or not.
        calls: AtomicU32,
        /// Held by a test to keep `fi_close` from returning.
        gate: Mutex<()>,
    }

    impl CloseHooks {
        /// Count this `fi_close`; whether it should fail, using up one failure if so.
        pub(super) fn record_close(&self) -> bool {
            drop(self.gate.lock().unwrap_or_else(PoisonError::into_inner));
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut left = self.failures.load(Ordering::SeqCst);
            while left > 0 {
                match self.failures.compare_exchange(
                    left,
                    left - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return true,
                    Err(actual) => left = actual,
                }
            }
            false
        }
    }

    fn fabric() -> RdmaFabric {
        RdmaFabric::open(&FabricConfig::new(Provider::Tcp)).expect("tcp should open")
    }

    /// A tcp fabric that treats a successful region close the way efa-direct's is
    /// treated, for testing that path on a host without efa.
    pub(crate) fn fabric_whose_close_stops_writes() -> RdmaFabric {
        let mut fabric = fabric();
        std::sync::Arc::get_mut(&mut fabric.inner)
            .expect("nothing else holds a fresh fabric")
            .close_stops_writes = true;
        fabric
    }

    fn handshake_of(fabric: &RdmaFabric) -> crate::session::Handshake {
        crate::session::Handshake {
            peers: vec![fabric.local_address().to_vec()],
        }
    }

    #[test]
    fn a_session_holds_its_addresses_and_gives_them_back_on_drop() {
        let fabric = fabric();
        assert_eq!(fabric.peer_count(), 0);

        let session = fabric
            .open_session(&handshake_of(&fabric))
            .expect("the fabric accepts its own address");
        assert_eq!(fabric.peer_count(), 1);

        drop(session);
        assert_eq!(fabric.peer_count(), 0, "the entry left with the session");
    }

    #[test]
    fn sessions_sharing_an_address_share_one_entry() {
        let fabric = fabric();
        let handshake = handshake_of(&fabric);

        let first = fabric.open_session(&handshake).expect("opens");
        let second = fabric.open_session(&handshake).expect("opens");
        let third = fabric.open_session(&handshake).expect("opens");
        assert_eq!(fabric.peer_count(), 1, "one address, three sessions");

        drop(second);
        assert_eq!(
            fabric.peer_count(),
            1,
            "still held by the other two, so the entry stays"
        );
        drop(first);
        drop(third);
        assert_eq!(fabric.peer_count(), 0, "the last holder released it");
    }

    #[test]
    fn a_session_naming_several_addresses_holds_each_one() {
        let other = fabric();
        let fabric = fabric();

        let session = fabric
            .open_session(&crate::session::Handshake {
                peers: vec![
                    fabric.local_address().to_vec(),
                    other.local_address().to_vec(),
                ],
            })
            .expect("both are real endpoints");
        assert_eq!(fabric.peer_count(), 2);

        drop(session);
        assert_eq!(fabric.peer_count(), 0);
    }

    /// A handshake naming the same address twice must not leave a reference
    /// behind when its session drops.
    #[test]
    fn a_repeated_address_in_one_handshake_balances_out() {
        let fabric = fabric();
        let address = fabric.local_address().to_vec();

        let session = fabric
            .open_session(&crate::session::Handshake {
                peers: vec![address.clone(), address],
            })
            .expect("opens");
        assert_eq!(fabric.peer_count(), 1);

        drop(session);
        assert_eq!(fabric.peer_count(), 0, "both references were given back");
    }

    #[test]
    fn a_peer_address_of_the_wrong_length_is_refused() {
        let fabric = fabric();
        let length = fabric.local_address().len();
        for wrong in [0, 1, length - 1, length + 1] {
            let result = fabric.open_session(&crate::session::Handshake {
                peers: vec![fabric.local_address().to_vec(), vec![0u8; wrong]],
            });
            assert!(
                matches!(result, Err(RdmaError::Protocol(_))),
                "a {wrong}-byte address should be refused, got {result:?}"
            );
            assert_eq!(
                fabric.peer_count(),
                0,
                "the good address before it was given back"
            );
        }
    }

    #[test]
    fn a_group_is_one_fabric_until_its_last_holder_drops() {
        let loopback = || FabricConfig::new(Provider::Tcp).with_bind("127.0.0.1");
        // Unique to this test, as groups are process-wide.
        let (a, b) = ("fabric-test-group-a", "fabric-test-group-b");

        let first = RdmaFabric::open_in_group(a, &loopback()).expect("opens");
        let second = RdmaFabric::open_in_group(a, &loopback()).expect("opens");
        assert!(first.is(&second), "one fabric for the group");
        assert!(!first.is(&fabric()), "no group opens its own");
        let other = RdmaFabric::open_in_group(b, &loopback()).expect("opens");
        assert!(!first.is(&other), "another group is not shared");

        let error = RdmaFabric::open_in_group(a, &FabricConfig::new(Provider::Tcp)).unwrap_err();
        assert!(
            matches!(&error, RdmaError::Configuration(message)
                if message.contains("fabric group \"fabric-test-group-a\" is open with Tcp, bind: 127.0.0.1")),
            "{error:?}"
        );

        let error = RdmaFabric::open_in_group("", &loopback()).unwrap_err();
        assert!(matches!(error, RdmaError::Configuration(_)), "{error:?}");

        drop((first, second));
        // Held weakly, so the group opens afresh, even with another configuration.
        RdmaFabric::open_in_group(a, &FabricConfig::new(Provider::Tcp)).expect("opens");
    }

    #[test]
    fn opening_one_group_does_not_keep_another_groups_fabric_alive() {
        let loopback = FabricConfig::new(Provider::Tcp).with_bind("127.0.0.1");
        let (group, other) = ("fabric-test-reopen", "fabric-test-reopen-other");
        let original = RdmaFabric::open_in_group(group, &loopback).expect("opens");

        // Run after `other` releases the registry lock, while any temporary
        // holders from that lookup would still be alive.
        AFTER_GROUP_UNLOCK.set(Some(Box::new(move || {
            drop(original);
            RdmaFabric::open_in_group(group, &FabricConfig::new(Provider::Tcp))
                .expect("reopens with a different configuration");
        })));
        RdmaFabric::open_in_group(other, &loopback).expect("opens the other group");
        assert!(AFTER_GROUP_UNLOCK.take().is_none(), "checked the reopen");
    }

    #[test]
    fn cancelling_before_the_pin_releases_the_raw_owner_immediately() {
        let fabric = fabric();
        let pending = fabric.pending_registration();
        pending.revoker().revoke().unwrap();

        let mut bytes = vec![0u8; 64];
        let memory = std::ptr::NonNull::from(bytes.as_mut_slice());
        let alive = std::sync::Arc::new(());
        let owner = (bytes, alive.clone());
        // SAFETY: the owner holds the allocation and no transfer uses it.
        let error = unsafe { pending.register_raw(memory, owner) }.unwrap_err();
        assert_eq!(error, RdmaError::Revoked);
        assert_eq!(std::sync::Arc::strong_count(&alive), 1);
        assert_eq!(fabric.close_calls(), 0);
    }

    /// A failed close keeps the fabric open for good, so the group must not hand it
    /// to new clients, even before the leak is counted when the buffer drops.
    #[test]
    fn a_group_opens_a_new_fabric_once_a_region_fails_to_close() {
        let loopback = || FabricConfig::new(Provider::Tcp).with_bind("127.0.0.1");
        // Unique to this test, as groups are process-wide.
        let group = "fabric-test-group-abandoned";

        let stuck = RdmaFabric::open_in_group(group, &loopback()).expect("opens");
        let pending = stuck.pending_registration();
        let revoker = pending.revoker();
        let buffer = pending.register(vec![0u8; 64]).expect("registers");
        stuck.fail_next_closes(1);
        let error = revoker.revoke().expect_err("the close fails");
        assert_eq!(buffer.revoke().unwrap_err(), error);
        assert_eq!(stuck.close_calls(), 1);
        assert_eq!(
            stuck.leaked_bytes(),
            0,
            "counted only once the buffer drops"
        );

        let next = RdmaFabric::open_in_group(group, &loopback()).expect("opens");
        assert!(!next.is(&stuck), "the group left the stuck fabric");
        let again = RdmaFabric::open_in_group(group, &loopback()).expect("opens");
        assert!(again.is(&next), "and shares the new one");
        assert!(
            !buffer.is_registered_on(&next),
            "memory on the stuck fabric does not serve the new one"
        );
    }

    /// Whether to run the calling test's body: false in the suite, after running the
    /// test `name` alone in a fresh copy of this binary, so that no other test's
    /// thread holds a lock inside libfabric when it forks.
    #[cfg(unix)]
    pub(crate) fn run_alone(name: &str) -> bool {
        const ALONE: &str = "GLIDE_RDMA_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(ALONE, "1")
            .output()
            .expect("runs the test binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name} alone: {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// The child is killed after 10 s, so a hang fails the test instead of the suite.
    #[cfg(unix)]
    pub(crate) fn passes_in_forked_child(child: impl FnOnce() -> bool) -> bool {
        // SAFETY: the child runs only `child`, then exits without unwinding.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe { libc::alarm(10) };
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(child));
            unsafe { libc::_exit(if matches!(ok, Ok(true)) { 0 } else { 1 }) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    /// The parent's fabric has no closing or progress thread in a child.
    #[cfg(unix)]
    #[test]
    fn a_forked_child_opens_its_own_fabric_for_a_group() {
        if !run_alone("fabric::tests::a_forked_child_opens_its_own_fabric_for_a_group") {
            return;
        }
        let loopback = || FabricConfig::new(Provider::Tcp).with_bind("127.0.0.1");
        let group = "fabric-test-group-fork";
        let parent = RdmaFabric::open_in_group(group, &loopback()).expect("opens");

        assert!(
            passes_in_forked_child(|| {
                let child = match RdmaFabric::open_in_group(group, &loopback()) {
                    Ok(child) => child,
                    Err(error) => {
                        eprintln!("the child could not open a fabric: {error:?}");
                        return false;
                    }
                };
                let again = RdmaFabric::open_in_group(group, &loopback()).expect("opens");
                !child.is(&parent)
                    && child.local_address() != parent.local_address()
                    && again.is(&child)
            }),
            "the child opens one fabric of its own for the group"
        );
        let again = RdmaFabric::open_in_group(group, &loopback()).expect("opens");
        assert!(again.is(&parent), "the parent keeps its own");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_forked_while_the_group_lock_is_held_does_not_hang() {
        if !run_alone("fabric::tests::a_child_forked_while_the_group_lock_is_held_does_not_hang") {
            return;
        }
        crate::libfabric_dl::ensure_loaded().expect("loads libfabric in the parent before forking");
        let held = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let holder = std::thread::spawn({
            let (held, release) = (held.clone(), release.clone());
            move || {
                let _groups = super::groups()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                held.wait();
                release.wait();
            }
        });
        held.wait();

        let opened = passes_in_forked_child(|| {
            RdmaFabric::open_in_group(
                "fabric-test-group-fork-locked",
                &FabricConfig::new(Provider::Tcp).with_bind("127.0.0.1"),
            )
            .is_ok()
        });
        release.wait();
        holder.join().unwrap();
        assert!(
            opened,
            "the child opens the group without the parent's lock"
        );
    }

    #[test]
    fn a_buffer_belongs_to_the_fabric_that_registered_it() {
        let fabric = fabric();
        let buffer = fabric
            .register(vec![0u8; 4096])
            .expect("registration failed");
        assert_eq!(buffer.capacity(), 4096);
        assert!(buffer.is_registered_on(&fabric));
        assert!(
            buffer.is_registered_on(&fabric.clone()),
            "a clone is the same fabric"
        );
        assert!(
            !buffer.is_registered_on(&self::fabric()),
            "a fabric opened separately is a different one"
        );
    }

    /// tcp addresses by offset, so the region starts at 0 rather than at its virtual
    /// address. Getting this backwards is the silent-corruption case.
    #[test]
    fn offset_addressing_advertises_zero_for_the_region_start() {
        let fabric = fabric();
        let buffer = fabric.register(vec![0u8; 4096]).unwrap();
        if fabric.inner.uses_virtual_addressing {
            assert_ne!(buffer.region_ref().remote_address, 0);
        } else {
            assert_eq!(buffer.region_ref().remote_address, 0);
        }
    }
}
