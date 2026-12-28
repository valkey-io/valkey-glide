// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Client-Instance Pool (RFC #5815)
//!
//! A shared, cross-language connection pool that manages `GlideClient` instances.
//! Callers borrow a client via `try_acquire`, use it for commands, and return it
//! via `release`. The pool handles LIFO reuse and bounded size; background creation
//! is implemented by the embedding FFI/JNI layer. Idle eviction and health checks
//! are deferred to follow-up work.
//!
//! This module lives in `glide-core` so all language bindings (Java JNI, Python CFFI,
//! Ruby FFI, Go CGO, Node N-API) share the same Rust implementation.
//!
//! # Architecture
//!
//! ```text
//! Language Binding (Java/Python/Ruby/Go/Node)
//!     │
//!     ▼ FFI calls (glide_pool_create, try_acquire, release, destroy)
//! ┌─────────────────────────────────────┐
//! │  glide-core::pool                   │
//! │  ┌─────────────────────────────┐    │
//! │  │ Pool Registry (DashMap)     │    │
//! │  │  pool_id → Arc<Mutex<Pool>> │    │
//! │  └─────────────────────────────┘    │
//! │  ┌─────────────────────────────┐    │
//! │  │ ClientPool                  │    │
//! │  │  idle: VecDeque (LIFO)      │    │
//! │  │  in_use: HashMap            │    │
//! │  │  config: PoolConfig         │    │
//! │  └─────────────────────────────┘    │
//! └─────────────────────────────────────┘
//! ```

use crate::client::AuthGeneration;
use crate::client::Client as GlideClient;
use crate::fork_slot::ForkSlot;
use dashmap::DashMap;
use redis::aio::ConnectionLike as _;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::Notify;

// ═══════════════════════════════════════════════════════════════════════════════
// POOL STATES
// ═══════════════════════════════════════════════════════════════════════════════

/// Lifecycle of a [`ClientPool`] or [`ScopePool`]; only read and written under
/// the pool's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolState {
    Running,
    Closed,
}

// ═══════════════════════════════════════════════════════════════════════════════
// CONFIGURATION
// ═══════════════════════════════════════════════════════════════════════════════

/// Configuration for a client-instance pool.
pub struct PoolConfig {
    /// Maximum number of clients. Must be >= 1.
    pub max_size: u32,
    /// Minimum idle clients to pre-warm at creation. Must be <= max_size.
    pub min_idle: u32,
    /// Evict idle clients after this duration.
    pub idle_timeout: Duration,
    /// Request timeout (used for cleanup: 2×).
    pub request_timeout: Duration,
    /// Send PING on borrow to verify connection health. Default: false.
    pub test_on_borrow: bool,
    /// Serialized protobuf ConnectionRequest for background client creation.
    pub connection_request: Vec<u8>,
    /// Client type tag: 0 = SyncClient, 1 = AsyncClient.
    /// Stored as u8 to avoid storing function pointers in the config.
    /// The actual ClientType (with callbacks) is passed at pool creation time
    /// and stored separately in the pool registry for background creation.
    pub is_async: bool,
    /// The database_id from the connection config (for reset on release).
    /// Defaults to 0 if not specified in the connection request.
    pub configured_database_id: u32,
    /// Maximum inactivity time for a borrowed client. The timer resets on every
    /// command sent. When a borrowed client has no command activity for this duration,
    /// the monitor logs a warning and discards the connection (the pool creates a
    /// fresh one on the next acquire). Set to Duration::ZERO to disable abandon detection.
    /// Default: 300 seconds (5 minutes).
    pub abandon_timeout: Duration,
}

// ═══════════════════════════════════════════════════════════════════════════════
// POOLED CLIENT ENTRY
// ═══════════════════════════════════════════════════════════════════════════════

/// Lifecycle state of a pooled client.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClientState {
    Idle,
    InUse,
}

/// A client managed by the pool.
pub struct PooledClient {
    /// Unique ID for this client (used as the handle returned to language bindings).
    pub client_id: u64,
    /// The actual Valkey connection.
    pub client: GlideClient,
    /// When this client was created.
    pub created_at: Instant,
    /// When last returned to idle.
    pub last_idle_at: Instant,
    /// When borrowed (for leak detection).
    pub borrowed_at: Option<Instant>,
    /// Current state.
    pub state: ClientState,
    /// True while the client is executing a blocking command (BLPOP, XREAD BLOCK, etc.).
    /// The abandon monitor skips clients with this flag set.
    pub is_blocking: Arc<AtomicU32>,
}

// ═══════════════════════════════════════════════════════════════════════════════
// CLIENT POOL
// ═══════════════════════════════════════════════════════════════════════════════

/// The lock every holder of a registered [`ClientPool`] goes through.
///
/// Holders do in-memory work under the guard and release it without awaiting,
/// so a `std::sync::Mutex` is enough: `lock()` waits only for in-memory
/// critical sections, from any thread, runtime or not. The guard is `!Send`, so holding
/// it across an `.await` in a spawned task does not compile.
///
/// A holder that panics mid-section poisons the mutex. `lock()` recovers the
/// guard rather than propagating, so one panic does not turn every later pool
/// call into another, which through `extern "C"` would abort the process.
pub struct PoolMutex(std::sync::Mutex<ClientPool>);

pub type PoolGuard<'a> = std::sync::MutexGuard<'a, ClientPool>;

impl PoolMutex {
    pub fn new(pool: ClientPool) -> Self {
        Self(std::sync::Mutex::new(pool))
    }

    pub fn lock(&self) -> PoolGuard<'_> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The client-instance pool. The registry shares it behind a [`PoolMutex`].
pub struct ClientPool {
    pub config: PoolConfig,
    /// LIFO idle stack — most recently returned client is at the back, so the
    /// warmest connection is reused first and long-idle ones age out.
    pub idle: VecDeque<PooledClient>,
    /// Currently borrowed clients (client_id → PooledClient).
    pub in_use: HashMap<u64, PooledClient>,
    /// Current total count (idle + in_use + creating).
    pub total_count: u32,
    pub state: PoolState,
    /// Condvar notified when a client is returned to idle (for blocking acquire).
    pub release_notify: Arc<(std::sync::Mutex<()>, std::sync::Condvar)>,
    /// Only `discard_client` pushes here; bindings read it via `drain_discarded_ids`.
    discarded_ids: Vec<u64>,
    /// Current borrow of each in-use client: lease_id → client_id, and back.
    /// Each acquire gets a fresh lease id, so a handle that outlived its borrow
    /// names no lease and cannot release or reach the client's next borrow.
    leases: HashMap<u64, u64>,
    client_leases: HashMap<u64, u64>,
}

/// Whether the serialized `ConnectionRequest` asks for RDMA. Bytes that do not
/// parse are left for client creation to reject.
#[cfg(feature = "proto")]
fn requests_rdma(connection_request: &[u8]) -> bool {
    use protobuf::Message as _;
    crate::connection_request::ConnectionRequest::parse_from_bytes(connection_request)
        .is_ok_and(|request| request.rdma_config.is_some())
}

impl ClientPool {
    /// Create a new pool with validated config.
    pub fn new(config: PoolConfig) -> Result<Self, PoolError> {
        if config.max_size < 1 {
            return Err(PoolError::InvalidConfig("max_size must be >= 1".into()));
        }
        if config.min_idle > config.max_size {
            return Err(PoolError::InvalidConfig(
                "min_idle must be <= max_size".into(),
            ));
        }
        if config.idle_timeout.is_zero() {
            return Err(PoolError::InvalidConfig("idle_timeout must be > 0".into()));
        }
        #[cfg(feature = "proto")]
        if requests_rdma(&config.connection_request) {
            let message = crate::rdma::RdmaUnavailable::IncompatibleSetting(
                crate::rdma::IncompatibleSetting::ConnectionPool,
            )
            .to_string();
            // The FFI and JNI bindings return only an error code, so log the reason.
            glide_logger::log_error("pool", message.as_str());
            return Err(PoolError::InvalidConfig(message));
        }

        Ok(Self {
            config,
            idle: VecDeque::new(),
            in_use: HashMap::new(),
            total_count: 0,
            state: PoolState::Running,
            release_notify: Arc::new((std::sync::Mutex::new(()), std::sync::Condvar::new())),
            discarded_ids: Vec::new(),
            leases: HashMap::new(),
            client_leases: HashMap::new(),
        })
    }

    /// Generate a globally unique client_id (unique across all pools).
    pub fn next_id(&self) -> u64 {
        NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Non-blocking acquire. Returns `client_id` on success (>= 0).
    /// Returns `-1` if the pool is closed, `-3` if no idle client is available.
    /// Evicts idle connections past idle_timeout internally.
    ///
    /// The `is_blocking` flag for the acquired client is accessible lock-free via
    /// `glide_core::pool::get_blocking_flag(client_id)`, populated at client-creation
    /// time in the global `BLOCKING_FLAG_REGISTRY`.
    pub fn try_acquire(&mut self) -> i64 {
        if self.state != PoolState::Running {
            return -1;
        }

        while let Some(mut entry) = self.idle.pop_back() {
            let idle_duration = Instant::now().duration_since(entry.last_idle_at);
            if idle_duration > self.config.idle_timeout {
                let client_id = entry.client_id;
                self.discard_entry(entry);
                glide_logger::log_debug(
                    "pool",
                    format!(
                        "Evicted idle client {} (idle {:?}, threshold {:?})",
                        client_id, idle_duration, self.config.idle_timeout
                    ),
                );
                continue;
            }
            let client_id = entry.client_id;
            entry.state = ClientState::InUse;
            entry.borrowed_at = Some(Instant::now());
            self.in_use.insert(client_id, entry);
            let lease_id = self.next_id();
            self.leases.insert(lease_id, client_id);
            self.client_leases.insert(client_id, lease_id);
            return client_id as i64;
        }

        -3
    }

    /// [`try_acquire`](Self::try_acquire), returning the borrow's lease id
    /// instead of the client id. Bindings hand the lease id to callers.
    pub fn try_acquire_lease(&mut self) -> i64 {
        let client_id = self.try_acquire();
        if client_id < 0 {
            return client_id;
        }
        self.client_leases[&(client_id as u64)] as i64
    }

    /// The client a current lease borrows, or `None` once the borrow ended.
    pub fn client_for_lease(&self, lease_id: u64) -> Option<u64> {
        self.leases.get(&lease_id).copied()
    }

    fn remove_in_use(&mut self, client_id: u64) -> Option<PooledClient> {
        let entry = self.in_use.remove(&client_id)?;
        if let Some(lease_id) = self.client_leases.remove(&client_id) {
            self.leases.remove(&lease_id);
        }
        Some(entry)
    }

    /// Whether background creation should be triggered (room below max_size).
    pub fn should_create(&self) -> bool {
        self.state == PoolState::Running && self.total_count < self.config.max_size
    }

    /// Add a newly created client to the idle pool. Returns the assigned client_id.
    /// Increments total_count. Use `add_client_reserved` if the slot was pre-reserved.
    pub fn add_client(&mut self, client: GlideClient) -> u64 {
        // Enable the borrow-time IAM reconcile for every pooled client, regardless
        // of which binding created it (Java/Node call this directly). Marking at the
        // pool's ownership boundary means no binding can forget to mark.
        client.mark_pool_managed();
        let client_id = self.next_id();
        let flag = Arc::new(AtomicU32::new(0));
        let entry = PooledClient {
            client_id,
            client,
            created_at: Instant::now(),
            last_idle_at: Instant::now(),
            borrowed_at: None,
            state: ClientState::Idle,
            is_blocking: flag.clone(),
        };
        self.idle.push_back(entry);
        self.total_count += 1;
        get_blocking_flag_registry().insert(client_id, flag);
        client_id
    }

    /// Add a newly created client to the idle pool when the caller already
    /// pre-incremented total_count (e.g., background creation after should_create check).
    /// Returns the assigned client_id.
    pub fn add_client_reserved(&mut self, client: GlideClient) -> u64 {
        // See `add_client`: mark at the pool ownership boundary so every binding is covered.
        client.mark_pool_managed();
        let client_id = self.next_id();
        let flag = Arc::new(AtomicU32::new(0));
        let entry = PooledClient {
            client_id,
            client,
            created_at: Instant::now(),
            last_idle_at: Instant::now(),
            borrowed_at: None,
            state: ClientState::Idle,
            is_blocking: flag.clone(),
        };
        self.idle.push_back(entry);
        get_blocking_flag_registry().insert(client_id, flag);
        client_id
    }

    /// Reserve `n` slots against `max_size` up front, before any warmup connection
    /// is attempted. Returns the number actually reserved (capped so `total_count`
    /// never exceeds `max_size`).
    ///
    /// Warmup connects asynchronously; without reserving, an acquirer racing the
    /// warmup window sees `total_count` still low, `should_create()` returns true, and
    /// it spawns an on-demand client redundant with the warmup client already in
    /// flight. Each warmup task consumes its reservation via `add_client_reserved` on
    /// success or returns it via `release_reservation` on failure.
    pub fn reserve_warmup_slots(&mut self, n: u32) -> u32 {
        let reserved = self.config.max_size.saturating_sub(self.total_count).min(n);
        self.total_count += reserved;
        reserved
    }

    /// Release a client back to the idle pool by client_id.
    ///
    /// Removes the client from `in_use` and returns it as `Some(entry)` for the
    /// caller to perform async state reset before returning to idle.
    /// Returns `None` if client_id was not found in `in_use`.
    ///
    /// The caller is responsible for:
    /// 1. Calling `client.reset_connection_state(configured_db)` on the entry
    /// 2. Calling `return_to_idle(entry)` to put it back in the idle pool
    ///    Or on failure, calling `discard_entry(entry)` to remove it for good.
    pub fn take_for_release(&mut self, client_id: u64) -> Option<PooledClient> {
        self.remove_in_use(client_id)
    }

    /// [`take_for_release`](Self::take_for_release) by lease. `None` for a
    /// lease that already ended, so a repeated release is a no-op.
    pub fn take_lease_for_release(&mut self, lease_id: u64) -> Option<PooledClient> {
        let client_id = self.client_for_lease(lease_id)?;
        self.remove_in_use(client_id)
    }

    /// Return a client to the idle pool after successful state reset.
    pub fn return_to_idle(&mut self, mut entry: PooledClient) {
        if self.state != PoolState::Running {
            self.discard_entry(entry);
            return;
        }
        entry.state = ClientState::Idle;
        entry.last_idle_at = Instant::now();
        entry.borrowed_at = None;
        entry.is_blocking.store(0, Ordering::Release);
        self.idle.push_back(entry);

        // Notify any threads waiting in blocking acquire
        let (_, condvar) = &*self.release_notify;
        condvar.notify_one();
    }

    /// Permanently remove `client_id` from the pool and report it through
    /// `drain_discarded_ids` so every binding reclaims the adapter / handle it
    /// holds for that id. Also clears both core registries, so callers need not.
    pub fn discard_client(&mut self, client_id: u64) {
        self.total_count = self.total_count.saturating_sub(1);
        self.discarded_ids.push(client_id);
        unregister_pool_client(client_id);
        unregister_blocking_flag(client_id);
        let (_, condvar) = &*self.release_notify;
        condvar.notify_one();
    }

    /// [`discard_client`](Self::discard_client) for a client the pool still
    /// holds: also fails every clone of it, so a borrower's handle cannot keep
    /// using a connection the pool no longer counts.
    pub fn discard_entry(&mut self, entry: PooledClient) {
        entry.client.mark_pool_discarded();
        self.discard_client(entry.client_id);
    }

    /// Give back a slot reserved by a binding that never became a client.
    /// No id exists, so there is nothing for a binding to reclaim.
    pub fn release_reservation(&mut self) {
        self.total_count = self.total_count.saturating_sub(1);
        let (_, condvar) = &*self.release_notify;
        condvar.notify_one();
    }

    /// Destroy the pool — drop all clients.
    ///
    /// Takes the lock guard so the lock is released before the destruction logs
    /// are written; a metrics read waiting for the lock must not wait on the log sink.
    pub fn destroy(mut pool: PoolGuard<'_>) {
        let borrowed = pool.in_use.len();

        // Defensive fallback: every permanent drop should go through
        // discard_client(), which unregisters both registries. If a path forgets,
        // clean up here rather than leak; DashMap::remove is idempotent.
        for entry in pool.idle.iter() {
            unregister_blocking_flag(entry.client_id);
            unregister_pool_client(entry.client_id);
        }
        for &client_id in pool.in_use.keys() {
            unregister_blocking_flag(client_id);
            unregister_pool_client(client_id);
        }

        pool.state = PoolState::Closed;

        // Invalidate scopes owned by this pool's clients before dropping them, so a
        // scope cannot outlive the client it borrowed from.
        for client_id in pool
            .idle
            .iter()
            .map(|c| c.client_id)
            .chain(pool.in_use.keys().copied())
            .collect::<Vec<_>>()
        {
            destroy_client_scope_pool(client_id);
        }

        for entry in pool.idle.iter().chain(pool.in_use.values()) {
            entry.client.mark_pool_discarded();
        }
        pool.idle.clear();
        pool.in_use.clear();
        pool.leases.clear();
        pool.client_leases.clear();
        pool.total_count = 0;
        drop(pool);

        if borrowed > 0 {
            glide_logger::log_warn(
                "pool",
                format!(
                    "Pool destroyed with {} client(s) still borrowed — possible connection leak. \
                     Ensure all acquired clients are released before closing the pool.",
                    borrowed
                ),
            );
        }
        glide_logger::log_info("pool", "Pool destroyed");
    }

    /// Get idle count.
    pub fn idle_count(&self) -> u32 {
        self.idle.len() as u32
    }

    /// Drain the ids of clients permanently discarded since the last drain.
    /// Bindings call this to release the adapter / handle they hold per id.
    pub fn drain_discarded_ids(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.discarded_ids)
    }

    /// Get active (in-use) count.
    pub fn active_count(&self) -> u32 {
        self.in_use.len() as u32
    }

    pub fn counts(&self) -> PoolCounts {
        PoolCounts {
            idle: self.idle_count(),
            active: self.active_count(),
            total: self.total_count,
        }
    }
}

/// The three counts every binding reports, read together under one lock so
/// they describe the same instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolCounts {
    pub idle: u32,
    pub active: u32,
    pub total: u32,
}

/// `None` when no pool has this id.
pub fn pool_counts(pool_id: u64) -> Option<PoolCounts> {
    Some(get_pool(pool_id)?.lock().counts())
}

/// Async release of a pooled client with state reset and leak protection.
///
/// This is the shared implementation used by all language bindings (FFI, JNI).
/// It performs:
/// 1. Takes the client out of `in_use`, discarding it at once (no reset) if a
///    blocking command is in flight
/// 2. Resets dirtied connection state (`reset_connection_state`) with a timeout
///    of 2× request_timeout
/// 3. Returns the client to idle on success, or discards it on failure
/// 4. A `LeakGuard` ensures `discard_client(client_id)` is called if the future is cancelled
///
/// Call this from a spawned task. The pool_arc should already be cloned for the task.
pub async fn release_client_async(pool_arc: Arc<PoolMutex>, client_id: u64) {
    if let Some(release) = release_taken(pool_arc, move |pool| pool.take_for_release(client_id)) {
        release.await;
    }
}

/// Release by lease. Ends the lease before returning, so a later lookup or
/// release of it finds nothing; the reset runs in the returned future.
/// `None` for a lease whose borrow already ended, or whose client was discarded
/// because a blocking command was in flight.
pub fn release_lease(
    pool_arc: Arc<PoolMutex>,
    lease_id: u64,
) -> Option<impl Future<Output = ()> + Send + 'static> {
    release_taken(pool_arc, move |pool| pool.take_lease_for_release(lease_id))
}

/// Discards a taken client unless disarmed, so a release dropped before it
/// records its outcome loses neither the slot nor the id.
struct LeakGuard {
    pool: Option<Arc<PoolMutex>>,
    client_id: u64,
    client: GlideClient,
}

impl Drop for LeakGuard {
    fn drop(&mut self) {
        if let Some(pool_arc) = self.pool.take() {
            self.client.mark_pool_discarded();
            pool_arc.lock().discard_client(self.client_id);
        }
    }
}

fn release_taken(
    pool_arc: Arc<PoolMutex>,
    take: impl FnOnce(&mut ClientPool) -> Option<PooledClient>,
) -> Option<impl Future<Output = ()> + Send + 'static> {
    let (entry, configured_db, timeout_duration) = {
        let mut pool = pool_arc.lock();
        let configured_db = pool.config.configured_database_id;
        let timeout = pool.config.request_timeout * 2;
        let entry = take(&mut pool)?;
        // A blocking command still in flight (the caller gave up waiting) holds the
        // node's connection; nothing a reset sends can cancel it. Discard here, not
        // in the returned future, so its socket closes before release returns and
        // the server drops the command before it can take later data.
        if entry.is_blocking.load(Ordering::Acquire) > 0 {
            pool.discard_entry(entry);
            drop(pool);
            glide_logger::log_warn_rate_limited!(
                "pool",
                10,
                "Pooled client released with a blocking command in flight — discarding connection"
            );
            return None;
        }
        (entry, configured_db, timeout)
    };

    // Remove client→pool mapping so refresh_activity_by_client no-ops from here on.
    unregister_pool_client(entry.client_id);

    let guard = LeakGuard {
        pool: Some(pool_arc.clone()),
        client_id: entry.client_id,
        client: entry.client.clone(),
    };
    Some(finish_release(
        pool_arc,
        entry,
        configured_db,
        timeout_duration,
        guard,
    ))
}

async fn finish_release(
    pool_arc: Arc<PoolMutex>,
    mut entry: PooledClient,
    configured_db: u32,
    timeout_duration: Duration,
    mut guard: LeakGuard,
) {
    // Undo the borrow's state (see `reset_connection_state`); failure discards.
    let reset_result = tokio::time::timeout(
        timeout_duration,
        entry.client.reset_connection_state(configured_db),
    )
    .await;

    match &reset_result {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => glide_logger::log_warn_rate_limited!(
            "pool",
            10,
            format!("Client reset failed on release — discarding connection: {e}")
        ),
        Err(_) => glide_logger::log_warn_rate_limited!(
            "pool",
            10,
            "Client reset timed out on release — discarding connection"
        ),
    }

    let mut pool = pool_arc.lock();
    guard.pool = None;
    match reset_result {
        Ok(Ok(_)) => pool.return_to_idle(entry),
        _ => pool.discard_entry(entry),
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// GLOBAL REGISTRY
// ═══════════════════════════════════════════════════════════════════════════════

/// Global pool registry: pool_id → Pool instance.
static POOL_REGISTRY: ForkSlot<DashMap<u64, Arc<PoolMutex>>> = ForkSlot::new();
static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);
/// Abandon monitor task handles, keyed by pool_id. Stored outside the pool
/// mutex to allow abort on destroy without locking.
static MONITOR_HANDLES: ForkSlot<DashMap<u64, tokio::task::JoinHandle<()>>> = ForkSlot::new();

fn get_monitor_handles() -> &'static DashMap<u64, tokio::task::JoinHandle<()>> {
    MONITOR_HANDLES.get_or_init(DashMap::new)
}

/// Process-global lockless map: client_id → is_blocking flag.
/// Populated when a client enters the pool (add_client / add_client_reserved)
/// and removed when discarded. Any binding can set the flag lock-free
/// via `get_blocking_flag(client_id)` without acquiring the pool mutex.
///
/// Uses an `AtomicU32` counter: increment before each blocking dispatch,
/// decrement when it completes. The abandon monitor skips the client while
/// the counter is > 0, allowing multiple concurrent blocking dispatches
/// on the same client to be tracked correctly.
///
/// **Exclusive-borrow invariant (pool path):** The pool ensures at most one
/// caller holds a given pooled client at a time via `try_acquire`/
/// `release_client_async`, so in practice the counter is ≤ 1 for pool clients.
/// The `AtomicU32` is future-proof and handles direct-client concurrent usage.
static BLOCKING_FLAG_REGISTRY: ForkSlot<DashMap<u64, Arc<AtomicU32>>> = ForkSlot::new();

fn get_blocking_flag_registry() -> &'static DashMap<u64, Arc<AtomicU32>> {
    BLOCKING_FLAG_REGISTRY.get_or_init(DashMap::new)
}

/// Get the `is_blocking` flag Arc for a pool client.
/// Returns `None` if the client is not currently registered in any pool.
/// The caller increments the counter before spawning a blocking command
/// (`.fetch_add(1, Ordering::Release)`) and decrements it on completion via
/// `fetch_update` (atomic CAS: decrement if > 0, no-op if already 0).
///
/// Uses an `AtomicU32` counter: increment before each blocking dispatch,
/// decrement when it completes. The abandon monitor skips the client while
/// the counter is > 0, allowing multiple concurrent blocking dispatches
/// on the same client to be tracked correctly.
///
/// **Exclusive-borrow invariant (pool path):** The pool ensures at most one
/// caller holds a given pooled client at a time via `try_acquire`/
/// `release_client_async`, so in practice the counter is ≤ 1 for pool clients.
/// The `AtomicU32` is future-proof and handles direct-client concurrent usage.
pub fn get_blocking_flag(client_id: u64) -> Option<Arc<AtomicU32>> {
    get_blocking_flag_registry()
        .get(&client_id)
        .map(|e| e.value().clone())
}

// ─────────────────────────────────────────────────────────────────────────────
// CLIENT → POOL MAPPING
//
// A lightweight process-global map: client_id → pool_id.
// Populated when a client is acquired from a pool and removed when it is
// returned or discarded. Allows any binding to call
// `refresh_activity_by_client(client_id)` without needing to track pool_id
// separately — useful for bindings (e.g. Node N-API) where the dispatch path
// only has the client_id readily available.
// ─────────────────────────────────────────────────────────────────────────────

static CLIENT_TO_POOL: ForkSlot<DashMap<u64, u64>> = ForkSlot::new();

fn get_client_to_pool() -> &'static DashMap<u64, u64> {
    CLIENT_TO_POOL.get_or_init(DashMap::new)
}

/// Record that `client_id` was borrowed from `pool_id`.
/// Called by language bindings immediately after a successful `try_acquire`.
pub fn register_pool_client(pool_id: u64, client_id: u64) {
    get_client_to_pool().insert(client_id, pool_id);
}

/// Remove the `client_id → pool_id` mapping.
/// Called when a client is returned to the pool or discarded.
pub fn unregister_pool_client(client_id: u64) {
    get_client_to_pool().remove(&client_id);
}

/// Returns `true` if `client_id` is currently registered as a pool-borrowed client.
pub fn is_pool_client(client_id: u64) -> bool {
    get_client_to_pool().contains_key(&client_id)
}

/// Returns the pool_id for the given `client_id`, or `None` if not registered.
/// Convenience helper for bindings that need to look up pool configuration by client.
pub fn get_pool_id_for_client(client_id: u64) -> Option<u64> {
    get_client_to_pool().get(&client_id).map(|e| *e.value())
}

/// Refresh the inactivity timer for a pool-borrowed client, looked up by
/// client_id alone. No-op if the client is not currently pool-registered.
/// Convenience wrapper used by bindings where pool_id is not on the hot path.
/// For glide-core-managed pools this updates `borrowed_at` in `ClientPool.in_use`.
/// For TS-managed pools (not in POOL_REGISTRY) this is a no-op at the pool level;
/// language bindings should maintain their own activity timestamps for those.
pub fn refresh_activity_by_client(client_id: u64) {
    if let Some(pool_id) = get_client_to_pool().get(&client_id).map(|e| *e.value()) {
        refresh_client_activity(pool_id, client_id);
    }
}

/// Register a blocking flag for a client that was manually added to the pool
/// (i.e. without going through `add_client`/`add_client_reserved`).
/// The provided Arc must be the same one stored in the `PooledClient.is_blocking` field
/// so that the abandon monitor and the binding share the same atomic.
pub fn register_blocking_flag(client_id: u64, flag: Arc<AtomicU32>) {
    get_blocking_flag_registry().insert(client_id, flag);
}

/// Remove a client's blocking flag from the registry.
/// Call this when a client is permanently discarded (not just returned to idle).
pub fn unregister_blocking_flag(client_id: u64) {
    get_blocking_flag_registry().remove(&client_id);
}

/// Abandon-monitor bookkeeping for a scope command whose parent is a
/// pool-borrowed client, as the parent's own dispatch does: refresh its activity,
/// and for a blocking command mark it blocking until the returned guard drops, so
/// the monitor does not reclaim the parent while a scope blocks on its behalf.
pub fn track_scope_command(
    pool_id: u64,
    client_id: u64,
    cmd_name: &str,
    args: &[Vec<u8>],
) -> Option<BlockingGuard> {
    refresh_client_activity(pool_id, client_id);
    if !crate::client::is_blocking_command_name(cmd_name.as_bytes(), args) {
        return None;
    }
    let flag = get_blocking_flag(client_id)?;
    flag.fetch_add(1, Ordering::Release);
    Some(BlockingGuard {
        pool_id,
        client_id,
        flag,
    })
}

/// [`track_scope_command`] for bindings whose scope parent id is the pooled
/// `client_id` itself; a no-op unless that client is currently borrowed.
pub fn track_scope_command_by_client(
    client_id: u64,
    cmd_name: &str,
    args: &[Vec<u8>],
) -> Option<BlockingGuard> {
    let pool_id = get_pool_id_for_client(client_id)?;
    track_scope_command(pool_id, client_id, cmd_name, args)
}

/// Clears a [`track_scope_command`] blocking mark on every exit path, including
/// task abort. Refreshes activity first, so the monitor does not see the mark
/// cleared with a stale timer.
#[must_use = "dropping the guard clears the mark immediately"]
pub struct BlockingGuard {
    pool_id: u64,
    client_id: u64,
    flag: Arc<AtomicU32>,
}

impl Drop for BlockingGuard {
    fn drop(&mut self) {
        refresh_client_activity(self.pool_id, self.client_id);
        saturating_dec(&self.flag);
    }
}

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a client_id unique across every id-keyed registry in the process:
/// pooled clients (`ClientPool::next_id`) and the bindings' ordinary clients
/// (Java handle table, Node/core scope registry) must all draw from this one
/// sequence. A binding-local counter would reissue ids live in those registries.
/// Callable without holding a pool lock.
pub fn allocate_client_id() -> u64 {
    NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn get_pool_registry() -> &'static DashMap<u64, Arc<PoolMutex>> {
    POOL_REGISTRY.get_or_init(DashMap::new)
}

/// Register a pool. Returns assigned pool_id.
pub fn register_pool(pool: ClientPool) -> u64 {
    let pool_id = NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed);
    glide_logger::log_info(
        "pool",
        format!(
            "Pool {} created (max_size={}, min_idle={}, abandon_timeout={:?})",
            pool_id, pool.config.max_size, pool.config.min_idle, pool.config.abandon_timeout
        ),
    );
    get_pool_registry().insert(pool_id, Arc::new(PoolMutex::new(pool)));
    pool_id
}

/// Start the abandon monitor for a registered pool.
/// Must be called from within a tokio runtime context.
/// No-op if `abandon_timeout` is zero (disabled).
pub fn start_abandon_monitor(pool_id: u64, runtime_handle: &tokio::runtime::Handle) {
    let pool_arc = match get_pool(pool_id) {
        Some(arc) => arc,
        None => {
            glide_logger::log_debug(
                "pool",
                format!(
                    "start_abandon_monitor: pool {} not found (already destroyed?)",
                    pool_id
                ),
            );
            return;
        }
    };

    let abandon_timeout = pool_arc.lock().config.abandon_timeout;

    if abandon_timeout.is_zero() {
        glide_logger::log_debug("pool", "Abandon monitor disabled (timeout=0)");
        return;
    }

    // Wake at half the abandon timeout for timely detection
    let scan_interval = abandon_timeout / 2;
    glide_logger::log_debug(
        "pool",
        format!(
            "Abandon monitor started for pool {} (timeout={:?}, scan_interval={:?})",
            pool_id, abandon_timeout, scan_interval
        ),
    );
    let pool_arc_monitor = pool_arc.clone();

    let handle = runtime_handle.spawn(async move {
        loop {
            tokio::time::sleep(scan_interval).await;

            let abandoned_ids: Vec<u64> = {
                let pool = pool_arc_monitor.lock();
                if pool.state != PoolState::Running {
                    break;
                }
                let now = Instant::now();
                pool.in_use
                    .iter()
                    .filter_map(|(&client_id, entry)| {
                        // Skip clients currently executing blocking commands
                        if entry.is_blocking.load(Ordering::Acquire) > 0 {
                            return None;
                        }
                        let borrowed_at = entry.borrowed_at?;
                        if now.duration_since(borrowed_at) > abandon_timeout {
                            Some(client_id)
                        } else {
                            None
                        }
                    })
                    .collect()
            };

            for client_id in abandoned_ids {
                glide_logger::log_warn(
                    "pool",
                    format!(
                        "Abandon detection: client {} exceeded inactivity timeout ({:?}) — \
                         discarding connection (stale release safety)",
                        client_id, abandon_timeout
                    ),
                );
                // Discard rather than return-to-idle: a force-released client may still
                // have a stale release pending from the original borrower. Discarding
                // guarantees two borrowers never share a connection.
                let mut pool = pool_arc_monitor.lock();
                // Revalidate under lock: activity may have been refreshed or blocking
                // flag set between the scan and this removal.
                if let Some(entry) = pool.in_use.get(&client_id) {
                    if entry.is_blocking.load(Ordering::Acquire) > 0 {
                        continue;
                    }
                    if entry.borrowed_at.is_some_and(|borrowed_at| {
                        Instant::now().duration_since(borrowed_at) <= abandon_timeout
                    }) {
                        continue;
                    }
                }
                if let Some(entry) = pool.remove_in_use(client_id) {
                    pool.discard_entry(entry);
                }
            }
        }
    });

    // Store handle outside the pool mutex so destroy() can abort without locking.
    get_monitor_handles().insert(pool_id, handle);
}

/// Refresh a borrowed client's `borrowed_at` timestamp to the current instant.
/// Called on every command dispatch for pool-borrowed clients so the abandon
/// monitor measures inactivity (time since last command) rather than total
/// borrow duration. No-op if the pool or client is not found.
pub fn refresh_client_activity(pool_id: u64, client_id: u64) {
    if let Some(pool_arc) = get_pool(pool_id)
        && let Some(entry) = pool_arc.lock().in_use.get_mut(&client_id)
    {
        entry.borrowed_at = Some(Instant::now());
    }
}

/// Get a pool by ID (cheap Arc clone).
pub fn get_pool(pool_id: u64) -> Option<Arc<PoolMutex>> {
    get_pool_registry().get(&pool_id).map(|e| e.value().clone())
}

/// Remove a pool from the registry.
pub fn unregister_pool(pool_id: u64) -> Option<Arc<PoolMutex>> {
    // Abort the abandon monitor before removing the pool
    if let Some((_, handle)) = get_monitor_handles().remove(&pool_id) {
        handle.abort();
    }
    get_pool_registry().remove(&pool_id).map(|(_, v)| v)
}

// ═══════════════════════════════════════════════════════════════════════════════
// ERRORS
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Debug)]
pub enum PoolError {
    InvalidConfig(String),
    PoolClosed,
    ClientCreationFailed(String),
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolError::InvalidConfig(msg) => write!(f, "Invalid pool config: {}", msg),
            PoolError::PoolClosed => write!(f, "Pool is closed"),
            PoolError::ClientCreationFailed(msg) => write!(f, "Client creation failed: {}", msg),
        }
    }
}

impl std::error::Error for PoolError {}

// ═══════════════════════════════════════════════════════════════════════════════
// FEATURE 2: ISOLATED EXECUTION (SCOPE POOL)
//
// Per-client pool of dedicated connections for operations requiring
// per-connection server state (WATCH, CLIENT TRACKING, BLPOP, pub/sub).
// ═══════════════════════════════════════════════════════════════════════════════

/// Tracks per-connection state mutations during a scope borrow.
/// Used for conditional cleanup on release (zero-cost if clean).
#[derive(Default)]
pub struct ConnectionState {
    pub watch_active: bool,
    pub multi_active: bool,
    pub tracking_enabled: bool,
    /// The database the connection is actually on. Survives borrows (never reset to 0
    /// on acquire/release); updated as `SELECT` runs and after release cleanup.
    pub selected_db: u32,
    /// The database this borrow must end on: the parent's runtime database captured at
    /// acquire. Release restores to this, not the pool's static config.
    pub parent_db: u32,
    pub client_name_changed: bool,
    pub subscriptions: Vec<ScopeSubscription>,
    /// Set while a blocking command is in flight; kept set only when it ends in a
    /// timeout or IO error (or is cancelled mid-flight), the cases that can leave a
    /// server-side waiter armed. A still-set connection is discarded on release;
    /// clean protocol errors clear it so the connection is reused.
    pub blocking_in_flight: bool,
    /// Set when a rotation re-AUTH (IAM or password) failed. The generation bookmark
    /// advances only on success, so reusing this connection would retry the same
    /// failing AUTH.
    pub must_discard: bool,
}

impl ConnectionState {
    /// State for a freshly opened connection on database `db` (`selected_db` and `parent_db` both `db`).
    pub fn with_configured_db(db: u32) -> Self {
        Self {
            selected_db: db,
            parent_db: db,
            ..Default::default()
        }
    }

    /// Reset the borrow-scoped mutation flags for a new borrow while preserving the
    /// connection's actual current database (`selected_db`); set this borrow's `parent_db`.
    /// Used instead of `= ConnectionState::default()`, which discarded `selected_db`.
    pub fn begin_borrow(&mut self, parent_db: u32) {
        let selected_db = self.selected_db;
        *self = Self {
            selected_db,
            parent_db,
            ..Default::default()
        };
    }

    /// Clean relative to `parent_db` — the database this borrow should end on. A clean
    /// connection needs no cleanup round-trip on release.
    pub fn is_clean_for(&self, parent_db: u32) -> bool {
        !self.watch_active
            && !self.multi_active
            && !self.tracking_enabled
            && self.selected_db == parent_db
            && !self.client_name_changed
            && self.subscriptions.is_empty()
            && !self.blocking_in_flight
            && !self.must_discard
    }

    pub fn has_subscriptions(&self) -> bool {
        !self.subscriptions.is_empty()
    }
}

/// Whether a direct `send_packed_commands` round-trip fully succeeded.
///
/// These sends use `offset = 0`, so a command the server rejects (e.g. `SELECT`
/// with a bad DB index) surfaces as a `ServerError` *inside* the reply, not an
/// outer `Err`. Success therefore requires both no transport error and no reply
/// being a server error — otherwise a rejected `SELECT` would leave a connection
/// recorded on the wrong database. Used by the scope init, cleanup, and resync `SELECT`s.
pub(crate) fn pipeline_replies_ok(
    result: &Result<redis::RedisResult<Vec<redis::Value>>, tokio::time::error::Elapsed>,
) -> bool {
    matches!(result, Ok(Ok(replies))
        if !replies.iter().any(|v| matches!(v, redis::Value::ServerError(_))))
}

pub enum ScopeSubscription {
    Channel(Vec<u8>),
    Pattern(Vec<u8>),
    ShardedChannel(Vec<u8>),
}

/// Update ConnectionState based on a command about to execute.
#[allow(clippy::collapsible_if)]
pub fn update_state_for_command(state: &mut ConnectionState, cmd: &str, args: &[&[u8]]) {
    match cmd.to_uppercase().as_str() {
        // Recorded before the command is sent, so release cleans up after one that
        // got no reply too. A WATCH the server refused costs a harmless UNWATCH, and
        // a refused MULTI is undone from its reply. What ends a WATCH or MULTI
        // (UNWATCH, DISCARD, EXEC) is settled from the reply (`update_state_for_reply`).
        "WATCH" => state.watch_active = true,
        "MULTI" => state.multi_active = true,
        "SELECT" => {
            if let Some(b) = args.first() {
                if let Ok(s) = std::str::from_utf8(b) {
                    if let Ok(db) = s.parse::<u32>() {
                        state.selected_db = db;
                    }
                }
            }
        }
        "CLIENT" if args.len() >= 2 => {
            let sub = std::str::from_utf8(args[0]).unwrap_or("").to_uppercase();
            if sub == "TRACKING" {
                let v = std::str::from_utf8(args[1]).unwrap_or("").to_uppercase();
                state.tracking_enabled = v == "ON";
            } else if sub == "SETNAME" {
                state.client_name_changed = true;
            }
        }
        "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" => {
            for arg in args {
                let s = match cmd.to_uppercase().as_str() {
                    "PSUBSCRIBE" => ScopeSubscription::Pattern(arg.to_vec()),
                    "SSUBSCRIBE" => ScopeSubscription::ShardedChannel(arg.to_vec()),
                    _ => ScopeSubscription::Channel(arg.to_vec()),
                };
                state.subscriptions.push(s);
            }
        }
        _ => {}
    }
}

/// Update ConnectionState from the reply to a command already passed to
/// [`update_state_for_command`], recording only what the server did.
/// `multi_was_active` is `multi_active` from before that call.
/// - MULTI the server refused opened nothing, so `multi_active` goes back to
///   `multi_was_active`: a nested MULTI is refused and the outer one stays open.
/// - UNWATCH answered `+OK` ends the WATCH.
/// - DISCARD answered `+OK` ends the MULTI and the WATCH.
/// - DISCARD or EXEC answered "without MULTI" shows no MULTI is open; the WATCH
///   stays.
/// - EXEC with any other answer from the server ends both: inside a MULTI the
///   server ends the transaction on every EXEC it receives. That covers a reply
///   (also one holding a queued command's error), EXECABORT and a cluster redirect.
///   The exception is an EXEC the server does not know (renamed or disabled): it
///   answers "unknown command 'EXEC'" and leaves the MULTI open. A queued
///   script can return an "unknown command" error inside the reply too: one
///   naming another command ends both, and one naming EXEC keeps both, which
///   costs the connection on release.
///
/// Any other refusal of UNWATCH or DISCARD (an argument, an ACL denial), or no
/// reply at all (a timeout, or a command dropped before it was sent), keeps the
/// state recorded, so release still sends DISCARD or UNWATCH.
pub fn update_state_for_reply(
    state: &mut ConnectionState,
    cmd: &str,
    reply: &redis::RedisResult<redis::Value>,
    multi_was_active: bool,
) {
    let is = |name: &str| cmd.eq_ignore_ascii_case(name);
    match reply {
        Err(e) if is("MULTI") && e.is_server_reply() => state.multi_active = multi_was_active,
        Ok(redis::Value::Okay) if is("UNWATCH") => state.watch_active = false,
        Ok(redis::Value::Okay) if is("DISCARD") => {
            state.watch_active = false;
            state.multi_active = false;
        }
        Err(e) if (is("EXEC") || is("DISCARD")) && crate::client::Client::is_without_multi(e) => {
            state.multi_active = false;
        }
        Ok(_) if is("EXEC") => {
            state.watch_active = false;
            state.multi_active = false;
        }
        Err(e)
            if is("EXEC")
                && e.is_server_reply()
                && !e.detail().is_some_and(|d| {
                    // Skip the quote: ' on Valkey and Redis 7+, a backtick before.
                    d.strip_prefix("unknown command ")
                        .and_then(|name| name.get(1..5))
                        .is_some_and(|name| name.eq_ignore_ascii_case("EXEC"))
                }) =>
        {
            state.watch_active = false;
            state.multi_active = false;
        }
        _ => {}
    }
}

/// Configuration for per-client scope pool.
pub struct ScopePoolConfig {
    pub max_total: u32,
    pub idle_timeout: Duration,
    pub request_timeout: Duration,
    /// If true, send PING on borrow to verify connection health.
    /// Adds one round-trip per acquire but catches stale connections early.
    pub test_on_borrow: bool,
}

impl Default for ScopePoolConfig {
    fn default() -> Self {
        Self {
            max_total: 64,
            idle_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(5),
            test_on_borrow: false,
        }
    }
}

/// Topology-aware destination for a scoped connection.
///
/// Cluster targets are keyed on the primary's canonical `host:port` (the same key
/// redis-rs uses for its connection map), not on the hash slot. Every slot owned by
/// one primary therefore shares idle connections, and a slot whose owner changed
/// (failover, migration) stops matching sockets to the former owner once the parent
/// client's slot map reflects the change, because the address is re-resolved
/// against that map on each acquire. The map refreshes on the parent's own MOVED
/// handling and its periodic topology check, not on a MOVED seen by a scoped
/// connection, so a scope-only workload can keep matching the former owner until
/// the next refresh.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum ScopeTarget {
    /// The configured server for a standalone client.
    Standalone,
    /// The cluster primary at this canonical `host:port`.
    ClusterPrimary(Arc<String>),
}

impl ScopeTarget {
    /// Build a cluster target from a resolved primary address.
    pub fn cluster_primary(address: impl Into<String>) -> Self {
        ScopeTarget::ClusterPrimary(Arc::new(address.into()))
    }
}

/// Why a routing slot could not be turned into a [`ScopeTarget`].
///
/// The variants differ in whether retrying can help, which is what the acquire
/// path needs to decide how loudly to report them. Holding a value proves only
/// that resolution failed for that reason at that instant; the slot map and the
/// registry can change before the next attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeTargetUnresolved {
    /// No `Client` is registered under the pool's `parent_client_id`. Not
    /// transient: the binding never registered it, or has already closed it.
    ParentUnregistered,
    /// Cluster parent whose slot map has no primary for this slot (initial
    /// topology not yet fetched, or mid-resharding). Transient.
    SlotUnmapped(u16),
    /// Cluster parent whose wrapper lock (e.g. mid-reconnect) or slot-map lock
    /// (mid topology refresh) was held when the non-blocking lookup ran.
    /// Transient on the order of the lock hold.
    TopologyLocked,
}

impl ScopeTargetUnresolved {
    /// Whether two causes call for the same remedy, ignoring the slot carried by
    /// `SlotUnmapped`. Every unmapped slot is fixed by the same topology refresh,
    /// so interleaved acquires for different unmapped slots are one episode, not
    /// a fresh cause on every flip.
    pub fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

impl std::fmt::Display for ScopeTargetUnresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParentUnregistered => f.write_str("parent client is not registered"),
            Self::SlotUnmapped(slot) => write!(f, "no primary mapped for slot {slot}"),
            Self::TopologyLocked => f.write_str("cluster topology lock is held"),
        }
    }
}

/// A dedicated connection for isolated execution.
///
/// Cluster mode support:
/// - `pinned_slot`: set after first command with keys (from key hash slot)
/// - Subsequent commands must target the same slot or have no keys
/// - MOVED errors surface to caller (WATCH state can't survive migration)
///
/// Never auto-reconnects. A dropped connection loses its WATCH keys, queued MULTI
/// commands, CLIENT TRACKING registrations and slot affinity, so reconnecting
/// transparently would hand back a connection that looks healthy but holds none of
/// the state the caller depends on — an EXEC could commit where it should have
/// aborted. The command fails and the scope becomes unusable instead.
pub struct ScopedConnection {
    pub scope_id: u64,
    pub connection: redis::aio::MultiplexedConnection,
    pub created_at: Instant,
    pub last_idle_at: Instant,
    pub borrowed_at: Option<Instant>,
    pub state: ConnectionState,
    /// In cluster mode: the slot this scope is pinned to after first keyed command.
    /// None means not yet pinned (no keyed command issued).
    pub pinned_slot: Option<u16>,
    /// The cluster routing slot this borrow was acquired for; seeds `pinned_slot`
    /// so the first keyed command must hash to it. `None` in standalone and idle.
    pub acquisition_slot: Option<u16>,
    /// The topology-aware destination this connection was created for.
    pub target: ScopeTarget,
    /// Generation of the client's credentials this connection's AUTH was applied
    /// at: the IAM token generation (see `IAMTokenManager::token_generation`) for
    /// an IAM client, otherwise `CredentialsHandle::generation`. Per-connection
    /// rather than on the shared `Client` since scoped connections are reused
    /// independently.
    pub last_auth_generation: AuthGeneration,
}

impl ScopedConnection {
    /// The error a failed command on this connection reports.
    ///
    /// A scoped connection is never reconnected, so a disconnect on a closed
    /// connection ends the scope for good. `ClientClosed` says so in both things
    /// a binding reads off the error: [`crate::errors::error_type`] reports
    /// `Closing`, and [`crate::errors::error_message`] adds no reconnect notice.
    /// Every other error is returned unchanged. That includes a disconnect on a
    /// connection that is still open: a failed re-authentication is one, and it
    /// must stay distinguishable from a dropped connection.
    pub(crate) fn command_error(&self, error: redis::RedisError) -> redis::RedisError {
        let dropped = self.connection.is_closed()
            && crate::errors::error_type(&error) == crate::errors::RequestErrorType::Disconnect;
        if !dropped {
            return error;
        }
        redis::RedisError::from((
            redis::ErrorKind::ClientClosed,
            "Scope connection closed",
            format!(
                "`{}`. Release the scope and acquire a new one",
                crate::errors::error_text(&error)
            ),
        ))
    }
}

/// Per-client scope pool.
pub struct ScopePool {
    pub config: ScopePoolConfig,
    pub idle: VecDeque<ScopedConnection>,
    pub in_use: HashSet<u64>,
    /// Reservation count. `Arc` so a [`ScopeReservation`] can decrement it
    /// without the pool lock from its `Drop`, which may run with the lock held.
    pub total_count: Arc<AtomicU32>,
    pub state: PoolState,
    pub connection_request_bytes: Vec<u8>,
    /// The parent client_id that owns this scope pool (for accessing client config).
    pub parent_client_id: u64,
    /// The `database_id` from the connection config. Fallback db for a freshly opened
    /// scoped connection when no parent client is resolvable; release resets to the
    /// per-borrow baseline, not this static value.
    pub configured_database_id: u32,
    /// The client_name from the connection config (for reset on release), empty
    /// if unconfigured.
    pub configured_client_name: String,
    /// The most recent reason an acquire could not resolve its target, or `None`
    /// once resolution succeeds again. A waiting acquire re-attempts every few
    /// milliseconds, so the acquire path warns only when the kind of cause
    /// changes (see [`ScopeTargetUnresolved::same_kind`]) rather than on every
    /// attempt. The value is still the latest one, so the slot in the message is
    /// current.
    pub last_unresolved_target: Option<ScopeTargetUnresolved>,
    /// The kind of the most recent scoped-connection creation failure the pool
    /// warned about, or `None` once a creation succeeds. The creation-side twin
    /// of [`Self::last_unresolved_target`]: an acquire that keeps dialing a
    /// persistent transient cause (an unreachable shard) would otherwise warn on
    /// every dial, so the cause is warned once and then logged at debug until it
    /// clears. Logging only; the acquire decision reads the creation result directly.
    #[cfg(feature = "proto")]
    pub last_create_warn: Option<crate::scope::ScopeCreateErrorKind>,
    /// Signalled whenever a waiting acquire might now succeed: a slot or an idle
    /// connection became available, a creation or resync finished, or the pool
    /// closed. The same `Notify` as [`ScopePoolHandle::wakeup`]; the pool holds a
    /// clone so code already under the lock, and a [`ScopeReservation`] in its
    /// `Drop`, can signal without reaching back to the handle. Carries no
    /// payload; the woken acquire re-runs the classifier to learn what changed.
    pub wakeup: Arc<Notify>,
}

/// Saturating give-back for the sites the guard doesn't own (idle eviction,
/// release paths). A wrap below zero pins `total_count >= max_total` forever,
/// reporting the pool permanently exhausted.
#[inline]
fn saturating_dec(total_count: &AtomicU32) {
    //TODO: (#7175) `fetch_update` is deprecated for `try_update` since Rust 1.99, but `try_update`
    // needs 1.95 and the MSRV is 1.94.1.
    #[allow(deprecated)]
    let _ = total_count.fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
        Some(c.saturating_sub(1))
    });
}

/// RAII guard owning one `ScopePool` reservation. Gives the slot back on `Drop`
/// (saturating, lock-free) unless [`ScopeReservation::commit`] is called once the
/// connection is seated, so the give-back is automatic across every early return,
/// cancellation, or panic in the detached creation task.
#[must_use = "dropping uncommitted gives the reserved slot back"]
#[derive(Debug)]
pub struct ScopeReservation {
    total_count: Arc<AtomicU32>,
    committed: bool,
    /// Signalled on `Drop`, committed or not: either way the pool changed in a
    /// way a waiting acquire must re-examine. `None` only for test guards.
    wakeup: Option<Arc<Notify>>,
}

impl ScopeReservation {
    /// Keep the reservation (connection seated).
    pub fn commit(mut self) {
        self.committed = true;
    }

    /// Guard an already-incremented slot that tracks no in-flight creation, so a
    /// cancel/panic across an `await` still gives the slot back on `Drop`. Used by
    /// the resync path, which pops a counted idle connection and re-`SELECT`s it
    /// off-lock: `commit()` on success (the connection returns to idle, slot kept),
    /// `Drop` otherwise (the connection is discarded, slot reclaimed).
    #[cfg(feature = "proto")]
    pub(crate) fn for_slot(total_count: Arc<AtomicU32>, wakeup: Arc<Notify>) -> Self {
        Self {
            total_count,
            committed: false,
            wakeup: Some(wakeup),
        }
    }

    /// Test-only: mint a guard for an already-incremented counter.
    #[cfg(test)]
    pub(crate) fn for_test(total_count: Arc<AtomicU32>) -> Self {
        Self {
            total_count,
            committed: false,
            wakeup: None,
        }
    }
}

impl Drop for ScopeReservation {
    fn drop(&mut self) {
        if !self.committed {
            saturating_dec(&self.total_count);
        }
        // After the slot is settled, so a woken acquire sees the final count.
        if let Some(wakeup) = &self.wakeup {
            wakeup.notify_waiters();
        }
    }
}

/// An idle connection [`ScopePool::try_acquire`] dropped to make room for a
/// connection to another target.
#[derive(Debug)]
pub struct EvictedScope {
    pub scope_id: u64,
    pub target: ScopeTarget,
}

/// Outcome of [`ScopePool::try_acquire`], which owns the `max_total` reservation
/// for the acquire path. The prewarm path reserves through the same guard.
#[derive(Debug)]
pub enum ScopeAcquire {
    /// An idle connection was reused; carries its scope id.
    Reused(u64),
    /// A slot was reserved against `max_total`; the caller fills it. The
    /// [`ScopeReservation`] gives the slot back unless the creator commits it.
    /// `evicted` names the idle connection dropped to free the slot, if any, so
    /// the caller can log it once the pool lock is released.
    Reserved {
        reservation: ScopeReservation,
        evicted: Option<EvictedScope>,
    },
    /// The only reusable idle connection is on a database other than the parent's runtime
    /// database. Left in the idle queue; the caller must re-`SELECT` it onto the runtime
    /// database and retry, so the borrower never observes a connection on the wrong database.
    NeedsResync,
    /// Nothing idle at all and the pool is at `max_total` (an idle connection to a
    /// different target is evicted to make room, so it never causes exhaustion).
    Exhausted,
}

impl ScopePool {
    pub fn new(
        config: ScopePoolConfig,
        connection_request_bytes: Vec<u8>,
        parent_client_id: u64,
    ) -> Self {
        // Parse configured_database_id and configured_client_name from the
        // connection request in a single parse; database_id is only
        // a reset baseline on release, so an unparseable request falling back to 0
        // costs a redundant SELECT rather than misrouting anything. Topology is not
        // read here: scope targets come from the parent `Client` at acquire time
        // (see `scope::try_resolve_scope_target`), keeping one source of truth.
        #[cfg(feature = "proto")]
        let (configured_database_id, configured_client_name) = {
            use protobuf::Message as _;
            crate::connection_request::ConnectionRequest::parse_from_bytes(
                &connection_request_bytes,
            )
            .ok()
            .map(|req| (req.database_id, req.client_name.to_string()))
            .unwrap_or((0, String::new()))
        };
        #[cfg(not(feature = "proto"))]
        let (configured_database_id, configured_client_name) = (0u32, String::new());

        Self {
            config,
            idle: VecDeque::new(),
            in_use: HashSet::new(),
            total_count: Arc::new(AtomicU32::new(0)),
            state: PoolState::Running,
            connection_request_bytes,
            parent_client_id,
            configured_database_id,
            configured_client_name,
            last_unresolved_target: None,
            #[cfg(feature = "proto")]
            last_create_warn: None,
            wakeup: Arc::new(Notify::new()),
        }
    }

    pub fn next_id(&self) -> u64 {
        allocate_scope_id()
    }

    /// Non-blocking acquire. See [`ScopeAcquire`].
    ///
    /// `target` is the physical node the scope is pinned to (resolved from the parent
    /// client). `runtime_db` is the baseline the borrowed connection must be on. An idle
    /// connection matching `target` and already on `runtime_db` is preferred (no
    /// round-trip); if the only reusable one is on another database,
    /// [`ScopeAcquire::NeedsResync`] is returned so the caller re-`SELECT`s it before a
    /// borrower can see it.
    ///
    /// `acquisition_slot` is recorded on the borrowed connection so command
    /// validation can require the first keyed command to hash to it (`None` in
    /// standalone).
    pub fn try_acquire(
        &mut self,
        registry: &DashMap<u64, ScopeEntry>,
        target: ScopeTarget,
        runtime_db: u32,
        acquisition_slot: Option<u16>,
    ) -> ScopeAcquire {
        if self.state != PoolState::Running {
            return ScopeAcquire::Exhausted;
        }

        // Prefer an idle connection matching the requested target AND already on the
        // runtime database. A target match on the wrong database is remembered so we can
        // signal a re-SELECT rather than open a new connection; target mismatches are kept
        // aside and pushed back.
        let mut mismatched: Vec<ScopedConnection> = Vec::new();
        let mut found: Option<ScopedConnection> = None;
        let mut target_match_wrong_db = false;

        while let Some(conn) = self.idle.pop_back() {
            if conn.connection.is_closed() {
                saturating_dec(&self.total_count);
                continue;
            }
            // Evict if idle too long
            let idle_duration = Instant::now().duration_since(conn.last_idle_at);
            if idle_duration > self.config.idle_timeout {
                saturating_dec(&self.total_count);
                continue;
            }
            // Scoped connections are reusable only for the same physical target.
            if conn.target == target {
                if conn.state.selected_db == runtime_db {
                    found = Some(conn);
                    break;
                }
                target_match_wrong_db = true;
            }
            mismatched.push(conn);
        }

        // Push back the connections we did not take (preserve them for future acquires).
        for conn in mismatched.into_iter().rev() {
            self.idle.push_back(conn);
        }

        if let Some(mut conn) = found {
            // Fresh id per borrow: a command a prior borrower sends after release
            // must fail closed, not run on this borrow.
            let scope_id = self.next_id();
            conn.scope_id = scope_id;
            conn.borrowed_at = Some(Instant::now());
            // Idle connections are rebuilt with `acquisition_slot: None`, so this
            // cannot outlive the borrow.
            conn.acquisition_slot = acquisition_slot;
            // Preserve the connection's actual db; reset only borrow-scoped flags.
            conn.state.begin_borrow(runtime_db);
            registry.insert(scope_id, ScopeEntry::new(conn, self.parent_client_id));
            self.in_use.insert(scope_id);
            return ScopeAcquire::Reused(scope_id);
        }

        // A reusable target-matching connection exists but is on the wrong database. Ask
        // the caller to re-SELECT it and retry rather than racing a borrower's first
        // command.
        if target_match_wrong_db {
            return ScopeAcquire::NeedsResync;
        }

        let mut evicted = None;
        if self.total_count.load(Ordering::Acquire) >= self.config.max_total {
            // Full, and every idle connection points at a different target. Evict
            // the oldest idle one (front of the LIFO deque) to make room rather
            // than reporting exhaustion while capacity sits idle on other primaries.
            // Only when nothing is idle at all is the pool truly exhausted.
            let Some(conn) = self.idle.pop_front() else {
                return ScopeAcquire::Exhausted;
            };
            saturating_dec(&self.total_count);
            evicted = Some(EvictedScope {
                scope_id: conn.scope_id,
                target: conn.target,
            });
        }

        match self.reserve_slot_inner() {
            Some(reservation) => ScopeAcquire::Reserved {
                reservation,
                evicted,
            },
            None => ScopeAcquire::Exhausted,
        }
    }

    /// Reserve one slot against `max_total` without consulting idle connections.
    /// Returns `None` if closed or at capacity.
    pub fn reserve_slot(&mut self) -> Option<ScopeReservation> {
        self.reserve_slot_inner()
    }

    fn reserve_slot_inner(&self) -> Option<ScopeReservation> {
        if self.state != PoolState::Running {
            return None;
        }
        if self.total_count.load(Ordering::Acquire) < self.config.max_total {
            self.total_count.fetch_add(1, Ordering::AcqRel);
            Some(ScopeReservation {
                total_count: self.total_count.clone(),
                committed: false,
                wakeup: Some(self.wakeup.clone()),
            })
        } else {
            None
        }
    }

    /// Pop a target-matching idle connection that is on a database other than `runtime_db`,
    /// for the caller to re-`SELECT` before re-idling via [`ScopePool::reidle_after_resync`].
    /// `None` if none remains (another acquire took or fixed it).
    pub fn take_idle_for_resync(
        &mut self,
        target: ScopeTarget,
        runtime_db: u32,
    ) -> Option<ScopedConnection> {
        if self.state != PoolState::Running {
            return None;
        }
        let mut mismatched: Vec<ScopedConnection> = Vec::new();
        let mut taken: Option<ScopedConnection> = None;
        while let Some(conn) = self.idle.pop_back() {
            if conn.target == target && conn.state.selected_db != runtime_db {
                taken = Some(conn);
                break;
            }
            mismatched.push(conn);
        }
        for conn in mismatched.into_iter().rev() {
            self.idle.push_back(conn);
        }
        taken
    }

    /// Return a connection taken by [`ScopePool::take_idle_for_resync`] to the idle queue
    /// after its database was corrected, or drop it (decrementing the slot) if the pool is
    /// no longer running.
    pub fn reidle_after_resync(&mut self, conn: ScopedConnection) {
        if self.state == PoolState::Running {
            self.idle.push_back(conn);
        } else {
            saturating_dec(&self.total_count);
        }
    }

    /// Release a scope. Zero-cost if state is clean.
    ///
    /// Returns `false` without side effects if `scope_id` is unknown or was
    /// already released. Otherwise, in order of precedence: a connection a
    /// command still holds, or any connection of a closed pool, is discarded; a
    /// clean, open connection goes straight back to idle with no round-trip; a
    /// closed socket, an armed blocking waiter or a failed re-auth discards,
    /// because no cleanup command can undo any of them; anything else dirty runs
    /// the cleanup pipeline and discards if it fails. Every discard kills the
    /// socket.
    pub fn release(&mut self, scope_id: u64, registry: &DashMap<u64, ScopeEntry>) -> bool {
        let released = self.release_inner(scope_id, registry);
        if released {
            self.wakeup.notify_waiters();
        }
        released
    }

    #[allow(clippy::needless_borrow)]
    fn release_inner(&mut self, scope_id: u64, registry: &DashMap<u64, ScopeEntry>) -> bool {
        if !self.in_use.remove(&scope_id) {
            return false;
        }
        let entry = registry.remove(&scope_id);
        let Some((_, entry)) = entry else {
            return false;
        };

        if self.state != PoolState::Running {
            entry.discard();
            saturating_dec(&self.total_count);
            return true;
        }
        // A command still holding the connection (in flight, or queued on its lock)
        // was abandoned by this release: discard rather than hand it to a new borrower.
        let Some(conn) = entry.reclaim() else {
            saturating_dec(&self.total_count);
            return true;
        };

        if !conn.connection.is_closed() && conn.state.is_clean_for(conn.state.parent_db) {
            let idle_conn = ScopedConnection {
                scope_id: conn.scope_id,
                connection: conn.connection,
                created_at: conn.created_at,
                last_idle_at: Instant::now(),
                borrowed_at: None,
                // Clean: already on the baseline. Carry the actual db forward rather
                // than discarding it to 0.
                state: ConnectionState::with_configured_db(conn.state.selected_db),
                pinned_slot: None,
                // Idle: not borrowed, so no acquisition slot. Set per borrow.
                acquisition_slot: None,
                target: conn.target,
                last_auth_generation: conn.last_auth_generation,
            };
            self.idle.push_back(idle_conn);
        } else {
            // A closed socket, an armed waiter or a failed re-auth is unrecoverable
            // by any cleanup command, so discard rather than return to idle.
            if conn.connection.is_closed()
                || conn.state.blocking_in_flight
                || conn.state.must_discard
            {
                conn.connection.kill();
                saturating_dec(&self.total_count);
                return true;
            }
            // Dirty state — pipeline all cleanup commands in a single round-trip.
            // If any command fails or the pipeline times out, discard the connection.
            let request_timeout = self.config.request_timeout;
            // Reset to this borrow's baseline (the parent's runtime db), not the
            // pool's static config.
            let self_parent_db = conn.state.parent_db;
            let self_configured_client_name = self.configured_client_name.clone();

            let client_id = self.parent_client_id;
            let pools = get_client_scope_pools();
            let pool_arc = pools.get(&client_id).map(|p| p.value().pool.clone());

            tokio::spawn(async move {
                let mut guard = conn;
                let timeout = request_timeout * 2;

                // Build a single pipeline with all cleanup commands
                let mut pipe = redis::Pipeline::new();
                let mut cmd_count = 0;

                // DISCARD (implicitly unwatches) or UNWATCH
                if guard.state.multi_active {
                    pipe.cmd("DISCARD");
                    cmd_count += 1;
                } else if guard.state.watch_active {
                    pipe.cmd("UNWATCH");
                    cmd_count += 1;
                }

                // Subscription cleanup
                if guard.state.has_subscriptions() {
                    let mut channels = Vec::new();
                    let mut patterns = Vec::new();
                    let mut sharded = Vec::new();
                    for sub in &guard.state.subscriptions {
                        match sub {
                            ScopeSubscription::Channel(c) => channels.push(c.clone()),
                            ScopeSubscription::Pattern(p) => patterns.push(p.clone()),
                            ScopeSubscription::ShardedChannel(s) => sharded.push(s.clone()),
                        }
                    }
                    if !channels.is_empty() {
                        let mut cmd = redis::Cmd::new();
                        cmd.arg("UNSUBSCRIBE");
                        for c in &channels {
                            cmd.arg(c.as_slice());
                        }
                        pipe.add_command(cmd);
                        cmd_count += 1;
                    }
                    if !patterns.is_empty() {
                        let mut cmd = redis::Cmd::new();
                        cmd.arg("PUNSUBSCRIBE");
                        for p in &patterns {
                            cmd.arg(p.as_slice());
                        }
                        pipe.add_command(cmd);
                        cmd_count += 1;
                    }
                    if !sharded.is_empty() {
                        let mut cmd = redis::Cmd::new();
                        cmd.arg("SUNSUBSCRIBE");
                        for s in &sharded {
                            cmd.arg(s.as_slice());
                        }
                        pipe.add_command(cmd);
                        cmd_count += 1;
                    }
                }

                // CLIENT TRACKING OFF
                if guard.state.tracking_enabled {
                    pipe.cmd("CLIENT").arg("TRACKING").arg("OFF");
                    cmd_count += 1;
                }

                // SELECT <parent_db> — restore this borrow's database baseline
                // (the parent's runtime database at acquire), not the static config.
                if guard.state.selected_db != self_parent_db {
                    pipe.cmd("SELECT").arg(self_parent_db.to_string());
                    cmd_count += 1;
                }

                // CLIENT SETNAME <configured_client_name> (reset connection
                // name back to the configured baseline, empty if none).
                if guard.state.client_name_changed {
                    pipe.cmd("CLIENT")
                        .arg("SETNAME")
                        .arg(self_configured_client_name.as_str());
                    cmd_count += 1;
                }

                // Send the entire pipeline as one round-trip with timeout
                let cleanup_result = if cmd_count > 0 {
                    tokio::time::timeout(
                        timeout,
                        guard.connection.send_packed_commands(&pipe, 0, cmd_count),
                    )
                    .await
                } else {
                    // No cleanup needed (shouldn't reach here, but handle gracefully)
                    Ok(Ok(vec![]))
                };

                // Succeeded → re-idle; any error, including a rejected SELECT
                // (see pipeline_replies_ok) → discard rather than re-idle on the wrong db.
                let success = pipeline_replies_ok(&cleanup_result);

                if success {
                    if let Some(pool_arc) = pool_arc {
                        let idle_conn = ScopedConnection {
                            scope_id: guard.scope_id,
                            connection: guard.connection.clone(),
                            created_at: guard.created_at,
                            last_idle_at: Instant::now(),
                            borrowed_at: None,
                            // After cleanup the connection is on the baseline db,
                            // so record that as its actual db, not a default.
                            state: ConnectionState::with_configured_db(self_parent_db),
                            pinned_slot: None,
                            // Idle: not borrowed, so no acquisition slot. Set per borrow.
                            acquisition_slot: None,
                            target: guard.target.clone(),
                            last_auth_generation: guard.last_auth_generation,
                        };
                        drop(guard);

                        let mut pool = pool_arc.lock();
                        if pool.state == PoolState::Running {
                            pool.idle.push_back(idle_conn);
                        } else {
                            saturating_dec(&pool.total_count);
                        }
                        pool.wakeup.notify_waiters();
                    } else {
                        drop(guard);
                    }
                } else {
                    // Cleanup failed — discard the connection entirely
                    glide_logger::log_warn_rate_limited!(
                        "pool",
                        10,
                        "Scope connection cleanup failed — discarding connection"
                    );
                    guard.connection.kill();
                    drop(guard);
                    if let Some(pool_arc) = pool_arc {
                        let pool = pool_arc.lock();
                        saturating_dec(&pool.total_count);
                        pool.wakeup.notify_waiters();
                    }
                }
            });
        }
        true
    }

    /// Close this pool and drop its scopes, with the pool lock held.
    ///
    /// Not the parent-close path — that is [`destroy_client_scope_pool`], which
    /// works without the lock. Currently unused; kept for a graceful shutdown
    /// that needs to drain in-use scopes rather than abandon them.
    pub fn destroy(&mut self, registry: &DashMap<u64, ScopeEntry>) {
        self.state = PoolState::Closed;
        self.idle.clear();
        for key in self.in_use.drain() {
            if let Some((_, entry)) = registry.remove(&key) {
                entry.discard();
            }
        }
        self.total_count.store(0, Ordering::Release);
        self.wakeup.notify_waiters();
    }
}

/// Entry in the global scope registry for command routing.
pub struct ScopeEntry {
    pub connection: Arc<TokioMutex<ScopedConnection>>,
    /// The client whose scope pool owns this scope, recorded at acquire time.
    ///
    /// Resolving the parent by scanning the scope pools instead means a contended
    /// pool lock reads as "no parent", which silently drops the request timeout,
    /// circuit breaker, inflight limit, IAM re-authentication and compression.
    ///
    /// Kept here rather than on `ScopedConnection` so there is one source of
    /// truth: a connection outlives any single scope, so an id on both could
    /// disagree about which client currently owns the scope.
    pub(crate) parent_client_id: u64,
    /// A clone of the connection, used only to `kill()` its socket without the
    /// lock an abandoned command may still hold.
    kill_handle: redis::aio::MultiplexedConnection,
}

impl ScopeEntry {
    pub(crate) fn new(conn: ScopedConnection, parent_client_id: u64) -> Self {
        Self {
            kill_handle: conn.connection.clone(),
            connection: Arc::new(TokioMutex::new(conn)),
            parent_client_id,
        }
    }

    /// Close the socket. The only exit for an entry whose connection a command
    /// may still hold: dropping alone waits for every reply, so a blocking
    /// command's server-side waiter would outlive the discard.
    pub(crate) fn discard(self) {
        self.kill_handle.kill();
    }

    /// Sole ownership of the connection, or `None` after discarding it if a
    /// command still holds it (in flight or queued on its lock).
    fn reclaim(self) -> Option<ScopedConnection> {
        match Arc::try_unwrap(self.connection) {
            Ok(conn) => Some(conn.into_inner()),
            Err(_) => {
                self.kill_handle.kill();
                None
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// SCOPE REGISTRIES
// ═══════════════════════════════════════════════════════════════════════════════

/// Global scope_id allocator — ensures uniqueness across all scope pools.
///
/// IDs are allocated sequentially from a single atomic counter shared by all pools.
/// This means IDs are not sequential per-client — if client A gets scope 1 and client B
/// gets scope 2, client A's next scope will be 3, not 2. This is intentional: it prevents
/// ID collisions when multiple pool clients each have their own scope pool, and simplifies
/// the global SCOPE_REGISTRY lookup (every ID is unique regardless of origin).
static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a globally unique scope_id.
pub fn allocate_scope_id() -> u64 {
    NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Global scope registry: scope_id → ScopeEntry (for command dispatch).
static SCOPE_REGISTRY: ForkSlot<DashMap<u64, ScopeEntry>> = ForkSlot::new();

/// Per-client scope pools: client_id → ScopePool.
static CLIENT_SCOPE_POOLS: ForkSlot<DashMap<u64, ScopePoolHandle>> = ForkSlot::new();

pub fn get_scope_registry() -> &'static DashMap<u64, ScopeEntry> {
    SCOPE_REGISTRY.get_or_init(DashMap::new)
}

pub fn get_client_scope_pools() -> &'static DashMap<u64, ScopePoolHandle> {
    CLIENT_SCOPE_POOLS.get_or_init(DashMap::new)
}

/// The lock every holder of a [`ScopePool`] goes through; the scope-pool
/// counterpart of [`PoolMutex`], with the same poisoning policy.
///
/// Holders do in-memory work under the guard and release it before awaiting,
/// so a `std::sync::Mutex` is enough: `lock()` waits only for in-memory
/// critical sections, from any thread, runtime or not. The guard is `!Send`, so
/// holding it across an `.await` in a spawned task does not compile.
pub struct ScopeMutex(std::sync::Mutex<ScopePool>);

pub type ScopeGuard<'a> = std::sync::MutexGuard<'a, ScopePool>;

impl ScopeMutex {
    pub fn new(pool: ScopePool) -> Self {
        Self(std::sync::Mutex::new(pool))
    }

    pub fn lock(&self) -> ScopeGuard<'_> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A scope pool and its wake signal, side by side. The signal sits outside the
/// mutex so a path that cannot take the pool lock -- parent close, which runs
/// synchronously and possibly off any runtime -- can still wake a waiting
/// acquire, and so a waiter can arm it without locking.
#[derive(Clone)]
pub struct ScopePoolHandle {
    pub pool: Arc<ScopeMutex>,
    pub wakeup: Arc<Notify>,
}

impl ScopePoolHandle {
    pub fn new(pool: ScopePool) -> Self {
        Self {
            wakeup: pool.wakeup.clone(),
            pool: Arc::new(ScopeMutex::new(pool)),
        }
    }

    /// Test-only: wrap an already shared pool.
    #[cfg(test)]
    pub(crate) fn for_test(pool: &Arc<ScopeMutex>) -> Self {
        let wakeup = pool.lock().wakeup.clone();
        Self {
            pool: pool.clone(),
            wakeup,
        }
    }
}

/// Invalidate every scope owned by `client_id` and drop its scope pool.
///
/// Called when the parent client goes away. Removing the pool stops new acquires
/// and removing the registry entries stops dispatch on outstanding scopes, which
/// then fail as invalid rather than executing against a connection whose owner is
/// gone. Idle connections drop with the pool once in-flight commands release it.
///
/// Deliberately takes no pool lock: teardown must not be skippable, and a
/// `try_lock` here would silently leave scopes live under contention. The owning
/// id on each [`ScopeEntry`] is what makes that possible.
///
/// The pool is unregistered before the sweep, so an acquire racing teardown sees
/// it gone after registering its entry and removes and kills that entry itself.
pub fn destroy_client_scope_pool(client_id: u64) {
    if let Some((_, handle)) = get_client_scope_pools().remove(&client_id) {
        handle.wakeup.notify_waiters();
    }

    let registry = get_scope_registry();
    // Collect before removing: mutating a DashMap while holding an iterator can deadlock.
    let owned: Vec<u64> = registry
        .iter()
        .filter(|entry| entry.value().parent_client_id == client_id)
        .map(|entry| *entry.key())
        .collect();
    for scope_id in owned {
        if let Some((_, entry)) = registry.remove(&scope_id) {
            entry.discard();
        }
    }
}

/// Get or create a scope pool for a client (atomic via DashMap entry API).
/// Connections are dialed on demand by acquire.
pub fn get_or_create_scope_pool(
    client_id: u64,
    connection_request_bytes: Vec<u8>,
) -> ScopePoolHandle {
    let pools = get_client_scope_pools();
    // Fast path: pool already exists
    if let Some(existing) = pools.get(&client_id) {
        return existing.value().clone();
    }

    // Slow path: create pool
    let config = ScopePoolConfig::default();
    let handle = ScopePoolHandle::new(ScopePool::new(
        config,
        connection_request_bytes.clone(),
        client_id,
    ));

    let inserted = pools.entry(client_id).or_insert_with(|| handle.clone());
    inserted.value().clone()
}

// ═══════════════════════════════════════════════════════════════════════════════
// CLUSTER SLOT VALIDATION
// ═══════════════════════════════════════════════════════════════════════════════

/// Compute the hash slot for a key (CRC16 mod 16384).
/// Re-exports redis-rs's slot computation for use by binding layers.
pub fn slot_for_key(key: &[u8]) -> u16 {
    redis::cluster_topology::get_slot(key)
}

#[cfg(test)]
mod connection_state_tests {
    use super::ConnectionState;

    const CONFIGURED_DB: u32 = 0;

    #[test]
    fn default_state_is_clean() {
        let state = ConnectionState::default();
        assert!(state.is_clean_for(CONFIGURED_DB));
    }

    #[test]
    fn blocking_in_flight_marks_state_not_clean() {
        // A connection whose blocking command has not cleanly completed must never
        // be classified clean, so release discards it instead of returning it to
        // idle with a possibly-armed server-side waiter.
        let state = ConnectionState {
            blocking_in_flight: true,
            ..Default::default()
        };
        assert!(!state.is_clean_for(CONFIGURED_DB));
    }

    #[test]
    fn client_name_changed_marks_state_not_clean() {
        // A connection whose name was changed via CLIENT SETNAME must be treated
        // as dirty so release resets the name before the connection is reused,
        // otherwise the name leaks to the next scope borrower.
        let state = ConnectionState {
            client_name_changed: true,
            ..Default::default()
        };
        assert!(!state.is_clean_for(CONFIGURED_DB));
    }

    #[test]
    fn blocking_in_flight_is_independent_of_other_dirty_flags() {
        // The blocking flag taints on its own, and the other tracked mutations
        // taint on their own — neither masks the other. A connection dirty only
        // via selected_db (blocking flag clear) is not-clean, and a connection
        // dirty only via the blocking flag (db at baseline) is not-clean too.
        let db_only = ConnectionState {
            selected_db: CONFIGURED_DB + 1,
            blocking_in_flight: false,
            ..Default::default()
        };
        assert!(!db_only.is_clean_for(CONFIGURED_DB));

        let blocking_only = ConnectionState {
            blocking_in_flight: true,
            ..Default::default()
        };
        assert!(!blocking_only.is_clean_for(CONFIGURED_DB));
    }

    #[test]
    fn cleanliness_is_relative_to_the_borrow_baseline_not_db_zero() {
        // A connection is clean when it sits on the borrow's baseline database,
        // even a non-zero one — and dirty when it sits on any other database. The
        // baseline is the parent's runtime database at acquire, not a static db 0,
        // so a connection on db 3 is clean for a db-3 borrow but not for a db-2 one.
        let on_db_3 = ConnectionState {
            selected_db: 3,
            ..Default::default()
        };
        assert!(on_db_3.is_clean_for(3));
        assert!(!on_db_3.is_clean_for(2));
    }

    #[test]
    fn database_ids_above_the_u8_boundary_are_not_truncated() {
        // selected_db/parent_db are the wire db id the release SELECT restores, so a
        // db id > 255 must round-trip intact — a u8 field would fold db 300 to 44 and
        // send SELECT 44 on cleanup. Covers both paths that write the id:
        // begin_borrow (the acquire baseline) and update_state_for_command (SELECT).
        let mut borrowed = ConnectionState::default();
        borrowed.begin_borrow(300);
        assert_eq!(borrowed.parent_db, 300, "begin_borrow must not truncate");

        let mut selected = ConnectionState::default();
        super::update_state_for_command(&mut selected, "SELECT", &[b"300"]);
        assert_eq!(
            selected.selected_db, 300,
            "SELECT tracking must not truncate"
        );
    }

    /// The transaction flags end only where the server ended the transaction or
    /// WATCH, as its reply to UNWATCH, DISCARD or EXEC shows.
    #[test]
    fn transaction_flags_follow_what_the_server_accepted() {
        let reply = |wire: &str| {
            redis::parse_redis_value(wire.as_bytes()).and_then(redis::Value::extract_error)
        };
        let timed_out = || Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
        let arity = |cmd: &str| {
            reply(&format!(
                "-ERR wrong number of arguments for '{cmd}' command\r\n"
            ))
        };
        // (command, reply, (watch, multi) before, (watch, multi) after)
        let cases: [(&str, redis::RedisResult<redis::Value>, _, _); 26] = [
            ("UNWATCH", reply("+OK\r\n"), (true, false), (false, false)),
            ("UNWATCH", arity("unwatch"), (true, false), (true, false)),
            ("UNWATCH", timed_out(), (true, false), (true, false)),
            ("DISCARD", reply("+OK\r\n"), (true, true), (false, false)),
            ("discard", reply("+OK\r\n"), (true, true), (false, false)),
            ("DISCARD", arity("discard"), (true, true), (true, true)),
            (
                "DISCARD",
                reply("-NOPERM User u has no permissions to run the 'discard' command\r\n"),
                (false, true),
                (false, true),
            ),
            (
                "DISCARD",
                reply("-ERR DISCARD without MULTI\r\n"),
                (true, true),
                (true, false),
            ),
            ("DISCARD", timed_out(), (true, true), (true, true)),
            ("EXEC", reply("*1\r\n+OK\r\n"), (true, true), (false, false)),
            ("exec", reply("*-1\r\n"), (true, true), (false, false)),
            (
                "EXEC",
                reply("-EXECABORT Transaction discarded because of previous errors.\r\n"),
                (true, true),
                (false, false),
            ),
            (
                "EXEC",
                reply("-ERR EXEC without MULTI\r\n"),
                (true, true),
                (true, false),
            ),
            (
                "EXEC",
                reply("-ERR EXEC without MULTI\r\n"),
                (true, false),
                (true, false),
            ),
            (
                "EXEC",
                reply(
                    "*2\r\n+OK\r\n-WRONGTYPE Operation against a key holding the wrong kind of value\r\n",
                ),
                (true, true),
                (false, false),
            ),
            (
                "EXEC",
                reply("-CROSSSLOT Keys in request don't hash to the same slot\r\n"),
                (true, true),
                (false, false),
            ),
            (
                "EXEC",
                reply("-ERR unknown command 'EXEC', with args beginning with: \r\n"),
                (true, true),
                (true, true),
            ),
            (
                "exec",
                reply("-ERR unknown command `exec`, with args beginning with: \r\n"),
                (true, true),
                (true, true),
            ),
            (
                "EXEC",
                reply("*1\r\n-ERR unknown command 'FOO', with args beginning with: \r\n"),
                (true, true),
                (false, false),
            ),
            ("EXEC", timed_out(), (true, true), (true, true)),
            (
                "EXEC",
                Err((redis::ErrorKind::ResponseError, "refused locally").into()),
                (true, true),
                (true, true),
            ),
            ("MULTI", reply("+OK\r\n"), (true, false), (true, true)),
            ("MULTI", arity("multi"), (true, false), (true, false)),
            (
                "MULTI",
                reply("-ERR MULTI calls can not be nested\r\n"),
                (true, true),
                (true, true),
            ),
            ("MULTI", timed_out(), (true, false), (true, true)),
            ("PING", reply("+OK\r\n"), (true, true), (true, true)),
        ];
        for (cmd, result, (watch, multi), after) in cases {
            let mut state = ConnectionState {
                watch_active: watch,
                multi_active: multi,
                ..Default::default()
            };
            super::update_state_for_command(&mut state, cmd, &[]);
            super::update_state_for_reply(&mut state, cmd, &result, multi);
            assert_eq!(
                (state.watch_active, state.multi_active),
                after,
                "{cmd} answered {result:?}"
            );
        }
    }
}

#[cfg(test)]
mod closed_scope_connection_tests {
    use super::{
        AuthGeneration, ConnectionState, ScopeAcquire, ScopeEntry, ScopePool, ScopePoolConfig,
        ScopeTarget, ScopedConnection,
    };
    use dashmap::DashMap;
    use redis::aio::ConnectionLike as _;
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// A scoped connection over an in-memory stream, with the peer end returned so
    /// a test can hang up on it. RESP2 with no credentials limits the connection
    /// setup to the two CLIENT SETINFO commands answered below.
    async fn fake_scoped_connection(state: ConnectionState) -> (ScopedConnection, DuplexStream) {
        let (ours, peer) = tokio::io::duplex(1024);
        let mut info: redis::ConnectionInfo =
            "redis://127.0.0.1:1".parse().expect("connection info");
        info.redis.protocol = redis::ProtocolVersion::RESP2;
        let opts = redis::GlideConnectionOptions::default();
        let answer_setup = async {
            let mut peer = peer;
            let mut request = [0u8; 256];
            let _ = peer.read(&mut request).await;
            peer.write_all(b"+OK\r\n+OK\r\n")
                .await
                .expect("answer connection setup");
            peer
        };
        // The peer answers two commands, so a handshake that sends a third never
        // completes.
        let (setup, peer) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                redis::aio::MultiplexedConnection::new(&info, ours, opts),
                answer_setup
            )
        })
        .await
        .expect("connection setup must complete on the two SETINFO replies");
        let (connection, driver) = setup.expect("connection over a duplex stream");
        tokio::spawn(driver);
        let conn = ScopedConnection {
            scope_id: 0,
            connection,
            created_at: Instant::now(),
            last_idle_at: Instant::now(),
            borrowed_at: Some(Instant::now()),
            state,
            pinned_slot: None,
            acquisition_slot: None,
            target: ScopeTarget::Standalone,
            last_auth_generation: AuthGeneration::NEVER,
        };
        (conn, peer)
    }

    /// Hang up on `peer`. The driver observes the EOF on a later poll, so the
    /// flag is awaited rather than asserted.
    async fn hang_up(conn: &ScopedConnection, peer: DuplexStream) {
        drop(peer);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !conn.connection.is_closed() {
            assert!(
                Instant::now() < deadline,
                "driver did not observe the closed stream"
            );
            tokio::task::yield_now().await;
        }
    }

    fn register_borrow(
        pool: &mut ScopePool,
        registry: &DashMap<u64, ScopeEntry>,
        conn: ScopedConnection,
    ) -> u64 {
        let scope_id = conn.scope_id;
        pool.in_use.insert(scope_id);
        pool.total_count.store(1, Ordering::Release);
        registry.insert(scope_id, ScopeEntry::new(conn, 7_680));
        scope_id
    }

    #[tokio::test]
    async fn release_discards_a_closed_clean_connection() {
        let mut pool = ScopePool::new(ScopePoolConfig::default(), Vec::new(), 7_680);
        let registry = DashMap::new();
        let (conn, peer) = fake_scoped_connection(ConnectionState::default()).await;
        hang_up(&conn, peer).await;
        let scope_id = register_borrow(&mut pool, &registry, conn);

        assert!(pool.release(scope_id, &registry));

        assert!(
            pool.idle.is_empty(),
            "a closed connection must not be re-idled"
        );
        assert_eq!(pool.total_count.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn release_discards_a_closed_dirty_connection_without_cleanup() {
        let mut pool = ScopePool::new(ScopePoolConfig::default(), Vec::new(), 7_680);
        let registry = DashMap::new();
        let state = ConnectionState {
            watch_active: true,
            ..Default::default()
        };
        let (conn, peer) = fake_scoped_connection(state).await;
        hang_up(&conn, peer).await;
        let scope_id = register_borrow(&mut pool, &registry, conn);

        assert!(pool.release(scope_id, &registry));

        assert!(pool.idle.is_empty());
        assert_eq!(
            pool.total_count.load(Ordering::Acquire),
            0,
            "the slot is freed by the release itself, not by a cleanup task"
        );
    }

    #[tokio::test]
    async fn acquire_evicts_a_closed_idle_connection() {
        let mut pool = ScopePool::new(ScopePoolConfig::default(), Vec::new(), 7_680);
        let registry = DashMap::new();
        let (mut conn, peer) = fake_scoped_connection(ConnectionState::default()).await;
        conn.borrowed_at = None;
        hang_up(&conn, peer).await;
        pool.idle.push_back(conn);
        pool.total_count.store(1, Ordering::Release);

        let acquired = pool.try_acquire(&registry, ScopeTarget::Standalone, 0, None);

        assert!(
            matches!(acquired, ScopeAcquire::Reserved { evicted: None, .. }),
            "a closed idle connection must not be reused: {acquired:?}"
        );
        assert!(pool.idle.is_empty());
        assert!(registry.is_empty());
        assert_eq!(
            pool.total_count.load(Ordering::Acquire),
            1,
            "the evicted slot is freed; only the new reservation is counted"
        );
    }

    #[tokio::test]
    async fn disconnect_on_a_closed_connection_reports_closing_and_says_to_release() {
        use crate::errors::{RequestErrorType, error_message, error_type};

        let (conn, peer) = fake_scoped_connection(ConnectionState::default()).await;
        hang_up(&conn, peer).await;
        let reset =
            redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        let reset_text = reset.to_string();
        assert_eq!(error_type(&reset), RequestErrorType::Disconnect);

        let reported = conn.command_error(reset);

        assert_eq!(error_type(&reported), RequestErrorType::Closing);
        assert_eq!(
            error_message(&reported),
            format!(
                "Scope connection closed - ClientClosed: `{reset_text}`. \
                 Release the scope and acquire a new one"
            )
        );
    }

    #[tokio::test]
    async fn disconnect_on_an_open_connection_keeps_its_kind() {
        use crate::errors::{RequestErrorType, error_type};

        let (conn, _peer) = fake_scoped_connection(ConnectionState::default()).await;
        let failed_reauth = redis::RedisError::from((
            redis::ErrorKind::AuthenticationFailed,
            "re-authentication failed",
        ));
        assert_eq!(error_type(&failed_reauth), RequestErrorType::Disconnect);

        let reported = conn.command_error(failed_reauth);

        assert_eq!(reported.kind(), redis::ErrorKind::AuthenticationFailed);
    }

    #[tokio::test]
    async fn other_errors_on_a_closed_connection_are_unchanged() {
        let (conn, peer) = fake_scoped_connection(ConnectionState::default()).await;
        hang_up(&conn, peer).await;
        let timeout = redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
        let wrong_type = redis::RedisError::from((redis::ErrorKind::TypeError, "WRONGTYPE"));

        for error in [timeout, wrong_type] {
            let kind = error.kind();
            let text = error.to_string();
            let reported = conn.command_error(error);
            assert_eq!(reported.kind(), kind);
            assert_eq!(reported.to_string(), text);
        }
    }
}

#[cfg(test)]
mod client_pool_marking_tests {
    use super::{ClientPool, PoolConfig};
    use crate::client::Client as GlideClient;
    use std::time::Duration;

    /// A lazy (no-network) client for pool intake tests. `lazy_connect: true` means
    /// construction never touches the network.
    async fn lazy_client() -> GlideClient {
        use crate::client::{ConnectionRequest, NodeAddress};
        let request = ConnectionRequest {
            addresses: vec![NodeAddress {
                host: "127.0.0.1".to_string(),
                port: 1,
                unix_socket_path: None,
            }],
            cluster_mode_enabled: false,
            lazy_connect: true,
            ..Default::default()
        };
        GlideClient::new(request, None)
            .await
            .expect("lazy client construction does not touch the network")
    }

    fn test_pool() -> ClientPool {
        ClientPool::new(PoolConfig {
            max_size: 4,
            min_idle: 0,
            idle_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(1),
            test_on_borrow: false,
            connection_request: Vec::new(),
            is_async: true,
            configured_database_id: 0,
            abandon_timeout: Duration::from_secs(300),
        })
        .expect("valid pool config")
    }

    /// After the borrow sent MULTI, a DISCARD failure other than "DISCARD without
    /// MULTI" must fail the reset; a clean borrow sends nothing and succeeds. A lazy
    /// client to a dead port makes DISCARD fail to connect.
    #[tokio::test]
    async fn reset_fails_when_discard_fails() {
        for multi_sent in [false, true] {
            let mut client = lazy_client().await;
            client.set_multi_sent_for_test(multi_sent);
            assert_eq!(
                client.reset_connection_state(0).await.is_err(),
                multi_sent,
                "multi_sent={multi_sent}: only a sent DISCARD can fail the reset"
            );
        }
    }

    /// A client is not pool-managed until it enters the pool, and `add_client` must
    /// mark it at the ownership boundary — this pins the marking that Java and Node's
    /// Rust pool depend on (both reach the pool through `add_client`).
    #[tokio::test]
    async fn add_client_marks_pool_managed() {
        let client = lazy_client().await;
        assert!(
            !client.is_pool_managed(),
            "a fresh client must not be pool-managed before intake"
        );
        let mut pool = test_pool();
        let id = pool.add_client(client);
        let entry = pool
            .idle
            .iter()
            .find(|e| e.client_id == id)
            .expect("added client is in the idle pool");
        assert!(
            entry.client.is_pool_managed(),
            "add_client must mark the client pool-managed"
        );
    }

    /// The reserved-slot intake path (`add_client_reserved`) must mark too — Java's
    /// second path reaches the pool this way.
    #[tokio::test]
    async fn add_client_reserved_marks_pool_managed() {
        let client = lazy_client().await;
        let mut pool = test_pool();
        pool.total_count += 1;
        let id = pool.add_client_reserved(client);
        let entry = pool
            .idle
            .iter()
            .find(|e| e.client_id == id)
            .expect("added client is in the idle pool");
        assert!(
            entry.client.is_pool_managed(),
            "add_client_reserved must mark the client pool-managed"
        );
    }

    /// Proves the invariant documented on `allocate_client_id`: interleaving the
    /// pooled (`ClientPool::next_id`) and ordinary (`allocate_client_id`) allocators
    /// yields all-distinct ids. A-B: fails if either draws from a separate counter.
    #[test]
    fn ordinary_and_pooled_ids_share_one_sequence() {
        use std::collections::HashSet;
        let pool = test_pool();
        let mut seen = HashSet::new();
        for _ in 0..1000 {
            assert!(
                seen.insert(pool.next_id()),
                "ClientPool::next_id produced a duplicate id"
            );
            assert!(
                seen.insert(super::allocate_client_id()),
                "allocate_client_id collided with a pooled id"
            );
        }
    }

    /// A pool configured for the warmup-reservation tests: short timeouts, no
    /// live connections (warmup is simulated by the test, not dialed).
    fn warmup_pool(max_size: u32, min_idle: u32) -> ClientPool {
        ClientPool::new(PoolConfig {
            max_size,
            min_idle,
            idle_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(1),
            test_on_borrow: false,
            connection_request: Vec::new(),
            is_async: true,
            configured_database_id: 0,
            abandon_timeout: Duration::from_secs(300),
        })
        .expect("valid pool config")
    }

    /// `reserve_warmup_slots` counts the warmed connections against `max_size` the
    /// instant warmup is decided, never over-reserving past the bound.
    #[test]
    fn warmup_reservation_counts_against_max_size() {
        let mut pool = warmup_pool(4, 4);
        assert_eq!(pool.reserve_warmup_slots(4), 4, "all 4 warmup slots fit");
        assert_eq!(
            pool.total_count, 4,
            "total_count reflects the reservation immediately"
        );
        // A second request has no room — the bound is never exceeded.
        assert_eq!(pool.reserve_warmup_slots(4), 0, "pool already at max_size");
        assert_eq!(pool.total_count, 4);
    }

    /// An acquirer racing the warmup window must not spawn an on-demand client
    /// redundant with a warmup connection still in flight.
    ///
    /// The defect is purely in the accounting `should_create()` reads, so this models
    /// it without the network. `run(reserve)` counts how many on-demand spawns
    /// `should_create()` authorises during warmup: with `reserve=true` (the fix) the
    /// pool reads as full and authorises none; with `reserve=false` (pre-fix) it keeps
    /// returning true and authorises `max_size` surplus spawns. Both arms run here, so
    /// the A-B lives in the test itself rather than depending on hand-editing the fix.
    #[tokio::test]
    async fn warmup_window_does_not_authorise_surplus_on_demand() {
        let max_size = 4u32;

        /// Returns how many on-demand spawns `should_create()` authorises during
        /// warmup. With `reserve=true` the slots are reserved up front (fixed path)
        /// so it authorises none; with `reserve=false` (pre-fix) it over-authorises.
        // Mirrors the binding's fetch_add so a wrong spawn over-shoots.
        async fn surplus_spawns_during_warmup(max_size: u32, reserve: bool) -> u32 {
            let mut pool = warmup_pool(max_size, max_size);
            if reserve {
                assert_eq!(pool.reserve_warmup_slots(max_size), max_size);
            }
            let mut surplus = 0;
            for _ in 0..16 {
                if pool.try_acquire() < 0 && pool.should_create() {
                    pool.total_count += 1;
                    surplus += 1;
                }
            }
            surplus
        }

        // A: pre-fix — warmup slots uncounted, so every racing acquirer over-creates.
        assert_eq!(
            surplus_spawns_during_warmup(max_size, false).await,
            max_size,
            "pre-fix: unreserved warmup window authorises max_size surplus spawns"
        );

        // B: fixed — reserved slots make the pool read as full, authorising none.
        assert_eq!(
            surplus_spawns_during_warmup(max_size, true).await,
            0,
            "no on-demand spawn may be authorised while warmup fills the pool"
        );

        // Warmup connections then land on the reserved slots and settle at max_size.
        let mut pool = warmup_pool(max_size, max_size);
        assert_eq!(pool.reserve_warmup_slots(max_size), max_size);
        for _ in 0..max_size {
            let client = lazy_client().await;
            pool.add_client_reserved(client);
        }
        assert_eq!(
            pool.total_count, max_size,
            "after quiescing, total_count must settle at exactly max_size"
        );
        assert_eq!(pool.idle.len() as u32, max_size);
    }
}

#[cfg(test)]
pub(crate) mod scope_pool_tests {
    use super::{
        Arc, AtomicU32, DashMap, Ordering, ScopeAcquire, ScopeEntry, ScopePool, ScopePoolConfig,
        ScopeReservation, ScopeTarget, saturating_dec,
    };
    use super::{ScopeMutex, ScopePoolHandle};
    use redis::aio::ConnectionLike as _;
    use std::net::SocketAddr;
    use std::process::{Child, Command, Stdio};

    /// `max_total = N` must grant exactly N reservations before reporting
    /// exhaustion. The slot is counted as the reservation is granted, so the Nth is
    /// the one an off-by-one drops.
    #[test]
    fn reserves_exactly_max_total_slots() {
        for max_total in [1_u32, 2, 64] {
            let config = ScopePoolConfig {
                max_total,
                ..ScopePoolConfig::default()
            };
            let mut pool = ScopePool::new(config, Vec::new(), 1);
            let registry: DashMap<u64, ScopeEntry> = DashMap::new();

            // Hold each guard: dropping one gives its slot straight back. Each
            // acquire uses a distinct routing slot so per-target dedupe doesn't
            // collapse them — the point here is max_total capacity.
            let mut guards = Vec::new();
            for slot in 0..max_total {
                match pool.try_acquire(
                    &registry,
                    ScopeTarget::cluster_primary(format!("10.0.0.1:{slot}")),
                    0,
                    None,
                ) {
                    ScopeAcquire::Reserved { reservation, .. } => guards.push(reservation),
                    other => panic!(
                        "max_total={max_total}: reservation {slot} must be granted, got {other:?}"
                    ),
                }
            }
            assert!(
                matches!(
                    pool.try_acquire(
                        &registry,
                        ScopeTarget::cluster_primary(format!("10.0.0.1:{max_total}")),
                        0,
                        None,
                    ),
                    ScopeAcquire::Exhausted
                ),
                "max_total={max_total}: only N reservations fit"
            );
            assert_eq!(
                pool.total_count.load(Ordering::Acquire),
                max_total,
                "max_total={max_total}: a rejected acquire must not reserve"
            );

            // Dropping the guards frees every slot.
            drop(guards);
            assert_eq!(
                pool.total_count.load(Ordering::Acquire),
                0,
                "max_total={max_total}: dropping every reservation guard frees all slots"
            );
        }
    }

    /// A real Valkey server child process bound to an ephemeral port, killed on drop.
    pub(crate) struct TestServer {
        child: Child,
        pub(crate) port: u16,
        log: tempfile::NamedTempFile,
    }

    impl TestServer {
        pub(crate) async fn start() -> Self {
            Self::start_on(std::net::Ipv4Addr::LOCALHOST.into(), None).await
        }

        async fn start_replica_of(primary_port: u16) -> Self {
            Self::start_on(std::net::Ipv4Addr::LOCALHOST.into(), Some(primary_port)).await
        }

        async fn start_ipv6() -> Self {
            Self::start_on(std::net::Ipv6Addr::LOCALHOST.into(), None).await
        }

        async fn start_on(host: std::net::IpAddr, primary_port: Option<u16>) -> Self {
            Self::start_with(host, || {
                let addr = SocketAddr::new(host, get_available_port());
                let mut cmd = Command::new("redis-server");
                if let Some(port) = primary_port {
                    cmd.args(["--replicaof", "127.0.0.1", &port.to_string()]);
                }
                Self::spawn(addr, &mut cmd)
            })
            .await
            .unwrap_or_else(|message| panic!("{message}"))
        }

        fn spawn(addr: SocketAddr, cmd: &mut Command) -> Self {
            let log = tempfile::NamedTempFile::new().expect("create Redis startup log");
            cmd.args([
                "--port",
                &addr.port().to_string(),
                "--daemonize",
                "no",
                "--save",
                "",
                "--appendonly",
                "no",
                "--bind",
                &addr.ip().to_string(),
            ])
            .arg("--logfile")
            .arg(log.path());
            let child = cmd
                .stdout(Stdio::from(log.reopen().unwrap()))
                .stderr(Stdio::from(log.reopen().unwrap()))
                .spawn()
                .expect("spawn redis-server for pool test");
            Self {
                child,
                port: addr.port(),
                log,
            }
        }

        async fn start_with(
            host: std::net::IpAddr,
            mut spawn: impl FnMut() -> Self,
        ) -> Result<Self, String> {
            const ATTEMPTS: usize = 5;
            for attempt in 1..=ATTEMPTS {
                let mut server = spawn();
                let addr = SocketAddr::new(host, server.port);
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                match server.wait_for_owner(addr, deadline).await {
                    Ok(()) => return Ok(server),
                    Err(problem) => {
                        let log = server.failure_log(&problem, deadline).await;
                        let collision = matches!(problem, StartupFailure::WrongOwner(_))
                            || log.contains("Address already in use");
                        if !collision || attempt == ATTEMPTS {
                            return Err(format!(
                                "Redis startup at {addr}, attempt {attempt}: {problem}\n{log}"
                            ));
                        }
                        eprintln!(
                            "Retrying Redis startup at {addr} after collision on attempt {attempt}: {problem}\n{log}"
                        );
                    }
                }
            }
            unreachable!("the last failed startup attempt returns an error")
        }

        async fn failure_log(
            &mut self,
            problem: &StartupFailure,
            deadline: tokio::time::Instant,
        ) -> String {
            use tokio::time::{Duration, Instant, sleep_until};

            // A foreign server can reject the probe before our child reports its bind failure.
            if matches!(problem, StartupFailure::Probe(_)) {
                while Instant::now() < deadline
                    && self
                        .child
                        .try_wait()
                        .expect("check Redis child status")
                        .is_none()
                {
                    sleep_until(deadline.min(Instant::now() + Duration::from_millis(50))).await;
                }
            }
            std::fs::read_to_string(self.log.path()).expect("read Redis startup log")
        }

        async fn wait_for_owner(
            &mut self,
            addr: SocketAddr,
            deadline: tokio::time::Instant,
        ) -> Result<(), StartupFailure> {
            use tokio::time::{Duration, Instant, sleep, timeout_at};
            let client = redis::Client::open(format!("redis://{addr}")).unwrap();
            loop {
                if let Some(status) = self.child.try_wait().expect("check Redis child status") {
                    return Err(StartupFailure::Exited(status));
                }
                let probe = async {
                    let mut connection = client
                        .get_multiplexed_async_connection_with_timeouts(
                            Duration::from_millis(200),
                            Duration::from_millis(200),
                            Default::default(),
                        )
                        .await?;
                    redis::cmd("INFO")
                        .arg("SERVER")
                        .query_async::<_, redis::InfoDict>(&mut connection)
                        .await
                };
                match timeout_at(deadline, probe).await {
                    Ok(Ok(info)) => {
                        let pid = info
                            .get::<u32>("process_id")
                            .expect("INFO SERVER has a process_id");
                        if pid == self.child.id() {
                            return Ok(());
                        }
                        return Err(StartupFailure::WrongOwner(pid));
                    }
                    Ok(Err(err)) if transient_probe_error(&err) && Instant::now() < deadline => {
                        sleep(Duration::from_millis(50)).await;
                    }
                    Ok(Err(err)) => return Err(StartupFailure::Probe(err)),
                    Err(_) => return Err(StartupFailure::Timeout),
                }
            }
        }
    }

    fn transient_probe_error(err: &redis::RedisError) -> bool {
        err.is_io_error()
            || err.is_connection_dropped()
            || err.kind() == redis::ErrorKind::BusyLoadingError
    }

    mod startup_tests {
        use super::*;
        use socket2::{Domain, Socket, Type};
        use std::net::Ipv4Addr;

        fn occupy_port() -> (Socket, u16) {
            // Reserve the port without listening so a readiness probe gets an immediate refusal.
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            socket
                .bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
                .unwrap();
            let port = socket.local_addr().unwrap().as_socket().unwrap().port();
            (socket, port)
        }

        fn spawn(port: u16) -> TestServer {
            TestServer::spawn(
                (Ipv4Addr::LOCALHOST, port).into(),
                &mut Command::new("redis-server"),
            )
        }

        #[test]
        fn retries_only_transient_probe_errors() {
            use redis::ErrorKind::{
                BusyLoadingError, FatalReceiveError, FatalSendError, ResponseError,
            };
            for kind in [BusyLoadingError, FatalReceiveError, FatalSendError] {
                assert!(transient_probe_error(&(kind, "probe").into()));
            }
            assert!(transient_probe_error(
                &std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into()
            ));
            assert!(!transient_probe_error(&(ResponseError, "probe").into()));
        }

        #[tokio::test]
        async fn retries_an_occupied_port() {
            let (_occupied, first) = occupy_port();
            let mut ports = [first, get_available_port()].into_iter();
            let server =
                TestServer::start_with(Ipv4Addr::LOCALHOST.into(), || spawn(ports.next().unwrap()))
                    .await
                    .unwrap();
            assert_ne!(server.port, first);
        }

        #[tokio::test]
        async fn rejects_a_foreign_owner() {
            let owner = TestServer::start().await;
            let mut child = Some(TestServer::start().await);
            let mut attempts = 0;
            let server = TestServer::start_with(Ipv4Addr::LOCALHOST.into(), || {
                attempts += 1;
                if let Some(mut child) = child.take() {
                    // Probe the foreign server while the spawned child is still alive.
                    child.port = owner.port;
                    child
                } else {
                    spawn(get_available_port())
                }
            })
            .await
            .unwrap();
            assert_eq!(attempts, 2);
            assert_ne!(server.port, owner.port);
        }

        #[tokio::test]
        async fn noauth_before_child_bind_preserves_collision_diagnostic() {
            use tokio::time::{Duration, Instant};

            let owner = TestServer::start().await;
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, owner.port));
            let mut connection = redis::Client::open(format!("redis://{addr}"))
                .unwrap()
                .get_multiplexed_async_connection(Default::default())
                .await
                .unwrap();
            redis::cmd("CONFIG")
                .arg("SET")
                .arg("requirepass")
                .arg("fixture-password")
                .query_async::<_, ()>(&mut connection)
                .await
                .unwrap();

            // Redis reads its configuration from stdin before attempting to bind.
            // Holding the pipe open forces the foreign server to answer the probe first.
            let mut child = TestServer::spawn(
                addr,
                Command::new("redis-server").arg("-").stdin(Stdio::piped()),
            );
            let config = child.child.stdin.take().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let failure = child.wait_for_owner(addr, deadline).await.unwrap_err();
            assert!(
                matches!(&failure, StartupFailure::Probe(err) if err.code() == Some("NOAUTH")),
                "{failure}"
            );
            assert!(child.child.try_wait().unwrap().is_none());

            let (log, ()) = tokio::join!(biased;
                child.failure_log(&failure, deadline),
                async { drop(config) },
            );
            assert!(log.contains("Address already in use"), "{failure}\n{log}");
        }

        #[tokio::test]
        async fn stops_after_five_collisions() {
            let (_occupied, port) = occupy_port();
            let mut attempts = 0;
            let result = TestServer::start_with(Ipv4Addr::LOCALHOST.into(), || {
                attempts += 1;
                spawn(port)
            })
            .await;
            assert_eq!(attempts, 5);
            assert!(result.err().unwrap().contains("Address already in use"));
        }

        #[tokio::test]
        async fn invalid_configuration_fails_on_first_attempt() {
            let mut attempts = 0;
            let result = TestServer::start_with(Ipv4Addr::LOCALHOST.into(), || {
                attempts += 1;
                TestServer::spawn(
                    (Ipv4Addr::LOCALHOST, get_available_port()).into(),
                    Command::new("redis-server").args(["--invalid-pool-test-option", "yes"]),
                )
            })
            .await;
            assert_eq!(attempts, 1);
            assert!(result.err().unwrap().contains("invalid-pool-test-option"));
        }
    }

    #[derive(Debug, thiserror::Error)]
    enum StartupFailure {
        #[error("child exited with {0}")]
        Exited(std::process::ExitStatus),
        #[error("another Redis process ({0}) owns the address")]
        WrongOwner(u32),
        #[error("readiness probe failed: {0}")]
        Probe(redis::RedisError),
        #[error("timed out waiting for Redis")]
        Timeout,
    }

    /// Pick a port that is currently free on both IPv4 and IPv6, mirroring the
    /// integration harness's `get_available_port`. A PID- or counter-derived port
    /// collides when glide-core's tests run multi-threaded (CI runs `cargo test`
    /// without `--test-threads=1`); bind-checking avoids that and cross-process
    /// collisions on a shared runner. `valkey-server`'s `--port` needs a concrete
    /// port, so binding to port 0 and reading it back is not an option here.
    /// Ports are drawn below Linux's ephemeral range (32768-60999), and each port is handed out
    /// at most once per process, because the servers are spawned without waiting for them to bind.
    fn get_available_port() -> u16 {
        use once_cell::sync::Lazy;
        use rand::Rng;
        use socket2::{Domain, Socket, Type};
        use std::collections::HashSet;
        use std::sync::Mutex;
        static HANDED_OUT: Lazy<Mutex<HashSet<u16>>> = Lazy::new(Default::default);
        let mut handed_out = HANDED_OUT.lock().unwrap();
        for _ in 0..100 {
            let port = rand::thread_rng().gen_range(10000..32768);
            if handed_out.contains(&port) {
                continue;
            }
            let sock4 = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            if sock4
                .bind(
                    &format!("127.0.0.1:{port}")
                        .parse::<SocketAddr>()
                        .unwrap()
                        .into(),
                )
                .is_err()
            {
                continue;
            }
            let sock6 = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
            sock6.set_only_v6(true).unwrap();
            if sock6
                .bind(
                    &format!("[::1]:{port}")
                        .parse::<SocketAddr>()
                        .unwrap()
                        .into(),
                )
                .is_err()
            {
                continue;
            }
            handed_out.insert(port);
            return port;
        }
        panic!("failed to find an available port for the test server");
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// End-to-end regression test for the #6898 fix: releasing a scope whose
    /// connection had `CLIENT SETNAME` applied must clear the name before the
    /// connection is handed back out, otherwise the name leaks to the next
    /// borrower. This drives the real `release()` cleanup pipeline against a live
    /// server (not just the `ConnectionState::is_clean_for` classification, which
    /// was already correct before this fix — the bug was the missing cleanup
    /// command, not misclassification).
    #[tokio::test]
    async fn release_clears_client_name_set_during_the_scope() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 6_898_000_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        // Reserve a slot and create the real connection, mirroring the
        // production `ScopeAcquire::Reserved` path.
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("fresh pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        // Pull the freshly-created connection out of idle and into in_use, the
        // same way `try_acquire` would for a real borrower.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected the freshly created connection to be idle: {other:?}"),
            }
        };

        // Set a connection name on the borrowed scope, then release it dirty.
        crate::scope::execute_scope_command(
            scope_id,
            "CLIENT",
            &[b"SETNAME".to_vec(), b"leaked-name".to_vec()],
            None,
        )
        .await
        .expect("CLIENT SETNAME must succeed");

        {
            let mut pool = pool_arc.lock();
            assert!(
                pool.release(scope_id, registry),
                "release must succeed for an in-use scope"
            );
        }

        // release() spawns the dirty-state cleanup pipeline; wait for it to land
        // the connection back in idle.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if pool_arc.lock().idle.len() == 1 {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("cleanup pipeline did not return the connection to idle in time");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // Re-acquire the same physical connection and confirm the name was
        // cleared by the release cleanup pipeline, not merely reclassified.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected the cleaned-up connection to be reused: {other:?}"),
            }
        };
        let name =
            crate::scope::execute_scope_command(scope_id, "CLIENT", &[b"GETNAME".to_vec()], None)
                .await
                .expect("CLIENT GETNAME must succeed");
        let name_bytes: Vec<u8> = match name {
            redis::Value::BulkString(b) => b.to_vec(),
            redis::Value::Nil => Vec::new(),
            other => panic!("unexpected CLIENT GETNAME reply: {other:?}"),
        };
        assert!(
            name_bytes.is_empty(),
            "CLIENT SETNAME from the released scope leaked into the reused connection: {:?}",
            String::from_utf8_lossy(&name_bytes)
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// A scope whose connection the server killed mid-borrow is not handed to the
    /// next borrower: release discards it and the next acquire opens a fresh slot.
    /// Drives the real `release()` and `try_acquire()` against a live server so
    /// the path from `CLIENT KILL` to `MultiplexedConnection::is_closed` is the
    /// production one.
    #[tokio::test]
    async fn killed_scope_connection_is_not_reused_after_release() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_680_000_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("fresh pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected the freshly created connection to be idle: {other:?}"),
            }
        };

        // Kill the borrowed scope's connection from a second connection.
        let scope_client_id =
            crate::scope::execute_scope_command(scope_id, "CLIENT", &[b"ID".to_vec()], None)
                .await
                .expect("CLIENT ID must succeed");
        let redis::Value::Int(scope_client_id) = scope_client_id else {
            panic!("unexpected CLIENT ID reply: {scope_client_id:?}");
        };
        let killer = redis::Client::open(format!("redis://127.0.0.1:{}", server.port))
            .expect("killer client");
        let mut killer = killer
            .get_multiplexed_async_connection(redis::GlideConnectionOptions::default())
            .await
            .expect("killer connection");
        let killed: i64 = redis::cmd("CLIENT")
            .arg("KILL")
            .arg("ID")
            .arg(scope_client_id)
            .query_async(&mut killer)
            .await
            .expect("CLIENT KILL must succeed");
        assert_eq!(killed, 1, "exactly the scope's connection is killed");

        // The issue's repro: one failing non-blocking command, then release.
        let ping_error = crate::scope::execute_scope_command(scope_id, "PING", &[], None)
            .await
            .expect_err("PING on a killed connection must fail");
        assert_eq!(
            crate::errors::error_type(&ping_error),
            crate::errors::RequestErrorType::Closing,
            "a scope whose connection dropped will not serve again: {ping_error}"
        );
        assert!(
            registry
                .get(&scope_id)
                .is_some_and(|entry| entry.kill_handle.is_closed()),
            "the connection must read closed by the time its failure is reported"
        );
        {
            let mut pool = pool_arc.lock();
            assert!(
                pool.release(scope_id, registry),
                "release must succeed for an in-use scope"
            );
            // Asserted here, before the next acquire can evict it, so this proves the
            // release path discarded the connection rather than the acquire path.
            assert!(
                pool.idle.is_empty(),
                "release must discard the killed connection, not re-idle it"
            );
            assert_eq!(pool.total_count.load(Ordering::Acquire), 0);
        }

        let acquired = pool_arc
            .lock()
            .try_acquire(registry, ScopeTarget::Standalone, 0, None);
        assert!(
            matches!(acquired, ScopeAcquire::Reserved { .. }),
            "the killed connection must not be handed to the next borrower: {acquired:?}"
        );
        assert!(pool_arc.lock().idle.is_empty());

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// End-to-end regression test for the configured-name branch of the #6898
    /// fix. Where `release_clears_client_name_set_during_the_scope` covers a
    /// client with NO configured name (reset-to-empty), this covers a client
    /// WITH a configured `client_name`: a borrower overrides the name inside the
    /// scope, and on release the cleanup pipeline must reset it back to the
    /// client's *configured* name — not blindly clear it to empty. This matches
    /// the issue's expected behavior: the name goes "back to the client's
    /// configured name, empty if none".
    #[tokio::test]
    async fn release_resets_client_name_to_configured_name() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.client_name = "configured-name".into();
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 6_898_001_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        // Reserve a slot and create the real connection, mirroring the
        // production `ScopeAcquire::Reserved` path.
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("fresh pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        // Pull the freshly-created connection out of idle and into in_use, the
        // same way `try_acquire` would for a real borrower.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected the freshly created connection to be idle: {other:?}"),
            }
        };

        // Baseline: the init pipeline in scope.rs applies the configured name on
        // creation, so a fresh connection should already carry it.
        let baseline =
            crate::scope::execute_scope_command(scope_id, "CLIENT", &[b"GETNAME".to_vec()], None)
                .await
                .expect("CLIENT GETNAME must succeed");
        let baseline_bytes: Vec<u8> = match baseline {
            redis::Value::BulkString(b) => b.to_vec(),
            redis::Value::Nil => Vec::new(),
            other => panic!("unexpected CLIENT GETNAME reply: {other:?}"),
        };
        assert_eq!(
            baseline_bytes,
            b"configured-name",
            "fresh connection should already carry the configured name, got {:?}",
            String::from_utf8_lossy(&baseline_bytes)
        );

        // Borrower overrides the configured name, then releases dirty.
        crate::scope::execute_scope_command(
            scope_id,
            "CLIENT",
            &[b"SETNAME".to_vec(), b"borrower-override".to_vec()],
            None,
        )
        .await
        .expect("CLIENT SETNAME must succeed");

        {
            let mut pool = pool_arc.lock();
            assert!(
                pool.release(scope_id, registry),
                "release must succeed for an in-use scope"
            );
        }

        // release() spawns the dirty-state cleanup pipeline; wait for it to land
        // the connection back in idle.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if pool_arc.lock().idle.len() == 1 {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("cleanup pipeline did not return the connection to idle in time");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // Re-acquire the same physical connection and confirm the release cleanup
        // pipeline reset the name back to the CONFIGURED baseline — not the
        // borrower's override, and not empty.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected the cleaned-up connection to be reused: {other:?}"),
            }
        };
        let name =
            crate::scope::execute_scope_command(scope_id, "CLIENT", &[b"GETNAME".to_vec()], None)
                .await
                .expect("CLIENT GETNAME must succeed");
        let name_bytes: Vec<u8> = match name {
            redis::Value::BulkString(b) => b.to_vec(),
            redis::Value::Nil => Vec::new(),
            other => panic!("unexpected CLIENT GETNAME reply: {other:?}"),
        };
        assert_eq!(
            name_bytes,
            b"configured-name",
            "release must reset the name back to the configured name, got {:?}",
            String::from_utf8_lossy(&name_bytes)
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// A reused scoped connection must expose the parent's *runtime* database, not the
    /// pool's original static configuration.
    ///
    /// Configure database 2, but drive the pool as if the parent is on runtime database
    /// 3 (a `SELECT 3` the parent issued). Write a key on database 3 through the pool's
    /// connection, borrow + release it, then re-acquire the SAME physical connection and
    /// confirm the key is still visible — i.e. the reused connection stayed on database 3.
    ///
    /// A-B: on pre-fix code `try_acquire` reset the reused connection's tracked db to 0
    /// and `release` reset the underlying connection to the static configured db (2), so
    /// the second borrow read from database 2 and the key was invisible. This test fails
    /// there and passes with the fix.
    #[tokio::test]
    async fn reused_connection_keeps_parent_runtime_database() {
        let server = TestServer::start().await;

        // Configured database is 2; the "parent runtime database" we drive acquire with is 3.
        let configured_db: u32 = 2;
        let runtime_db: u32 = 3;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = configured_db;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_000_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        // Create the connection with no parent: it opens on the configured db (2).
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        // First acquire at runtime_db 3: the only idle connection is on db 2, so the pool
        // signals NeedsResync. Fix it onto db 3 (mirrors acquire_scope_outcome's retry path),
        // then acquire — now it's a clean db match.
        let first_acquire = {
            let mut pool = pool_arc.lock();
            pool.try_acquire(registry, ScopeTarget::Standalone, runtime_db, None)
        };
        assert!(
            matches!(first_acquire, ScopeAcquire::NeedsResync),
            "a connection on the configured db must need a resync to the runtime db"
        );
        crate::scope::resync_idle_connection_database(
            pool_arc.clone(),
            ScopeTarget::Standalone,
            runtime_db,
        )
        .await;

        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, runtime_db, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected the resynced connection to be reused: {other:?}"),
            }
        };

        // Write a key through the scope while it is on the runtime database (3).
        crate::scope::execute_scope_command(
            scope_id,
            "SET",
            &[b"scope-db-key".to_vec(), b"on-db3".to_vec()],
            None,
        )
        .await
        .expect("SET must succeed");

        // Release the scope WITHOUT changing its database (clean path).
        {
            let mut pool = pool_arc.lock();
            assert!(
                pool.release(scope_id, registry),
                "release must succeed for an in-use scope"
            );
        }

        // Clean release is synchronous; the connection should be back in idle immediately.
        assert_eq!(
            pool_arc.lock().idle.len(),
            1,
            "a clean release must return the connection to idle with no round-trip"
        );

        // Re-acquire the SAME connection at runtime_db 3 — must be a direct db match now,
        // no resync needed.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, runtime_db, None) {
                ScopeAcquire::Reused(id) => id,
                other => {
                    panic!("expected the idle connection to be reused on the runtime db: {other:?}")
                }
            }
        };

        // The key written on db 3 must still be visible: the reused connection stayed on
        // database 3 rather than being reset to the configured database 2.
        let value =
            crate::scope::execute_scope_command(scope_id, "GET", &[b"scope-db-key".to_vec()], None)
                .await
                .expect("GET must succeed");
        let value_bytes: Vec<u8> = match value {
            redis::Value::BulkString(b) => b.to_vec(),
            redis::Value::Nil => Vec::new(),
            other => panic!("unexpected GET reply: {other:?}"),
        };
        assert_eq!(
            value_bytes,
            b"on-db3",
            "reused scope must read from the parent's runtime database (3), got {:?}",
            String::from_utf8_lossy(&value_bytes)
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// If a borrower issues `SELECT` inside the scope, release must restore the borrow's
    /// captured baseline (the parent's runtime database), not the pool's static config.
    ///
    /// Configure database 1; drive acquire at runtime database 3; the borrower then
    /// `SELECT 5`s. On release the cleanup pipeline must reset the connection back to 3
    /// (the baseline), so the next borrow on database 3 sees the key written there.
    ///
    /// A-B: pre-fix release reset to the configured db (1), so the reused connection
    /// landed on database 1 and the key on database 3 was invisible.
    #[tokio::test]
    async fn release_restores_runtime_baseline_after_scope_select() {
        let server = TestServer::start().await;

        let configured_db: u32 = 1;
        let runtime_db: u32 = 3;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = configured_db;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_001_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        // Bring the connection onto the runtime database (3), mirroring the acquire path.
        assert!(matches!(
            {
                pool_arc
                    .lock()
                    .try_acquire(registry, ScopeTarget::Standalone, runtime_db, None)
            },
            ScopeAcquire::NeedsResync
        ));
        crate::scope::resync_idle_connection_database(
            pool_arc.clone(),
            ScopeTarget::Standalone,
            runtime_db,
        )
        .await;

        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, runtime_db, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected reuse on the runtime db: {other:?}"),
            }
        };

        // Write the key on the runtime database (3), then SELECT away to database 5.
        crate::scope::execute_scope_command(
            scope_id,
            "SET",
            &[b"baseline-key".to_vec(), b"on-db3".to_vec()],
            None,
        )
        .await
        .expect("SET must succeed");
        crate::scope::execute_scope_command(scope_id, "SELECT", &[b"5".to_vec()], None)
            .await
            .expect("SELECT 5 must succeed");

        // Release dirty: the cleanup pipeline must SELECT back to the baseline (3).
        {
            let mut pool = pool_arc.lock();
            assert!(pool.release(scope_id, registry));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if pool_arc.lock().idle.len() == 1 {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("cleanup pipeline did not return the connection to idle in time");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // Re-acquire on the runtime db — must be a clean match (release restored db 3),
        // and the key written on db 3 must be visible.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, runtime_db, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!(
                    "release must restore the runtime baseline so reuse is a clean db match: {other:?}"
                ),
            }
        };
        let value =
            crate::scope::execute_scope_command(scope_id, "GET", &[b"baseline-key".to_vec()], None)
                .await
                .expect("GET must succeed");
        let value_bytes: Vec<u8> = match value {
            redis::Value::BulkString(b) => b.to_vec(),
            redis::Value::Nil => Vec::new(),
            other => panic!("unexpected GET reply: {other:?}"),
        };
        assert_eq!(
            value_bytes, b"on-db3",
            "release must restore the borrow's runtime baseline (db 3), not the configured db"
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// The parent changes its runtime database while a scoped connection sits idle:
    /// the next acquisition must observe the new parent database, not the one the
    /// idle connection was left on.
    ///
    /// Borrow+release on db 3 (the connection idles on db 3), then acquire at the
    /// parent's new runtime db 5. The idle connection is on the wrong db, so the pool
    /// signals `NeedsResync`; after the resync it reads from db 5.
    ///
    /// A-B: without the db-preferring scan the idle db-3 connection is reused as-is,
    /// so a key written on db 5 lands on a connection still pointing at db 3.
    #[tokio::test]
    async fn idle_connection_follows_parent_database_change() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 0;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_002_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        // Borrow at runtime db 3 (connection opens on db 0, so it needs a resync first),
        // then release cleanly so it idles on db 3.
        assert!(matches!(
            {
                pool_arc
                    .lock()
                    .try_acquire(registry, ScopeTarget::Standalone, 3, None)
            },
            ScopeAcquire::NeedsResync
        ));
        crate::scope::resync_idle_connection_database(pool_arc.clone(), ScopeTarget::Standalone, 3)
            .await;
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 3, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected reuse on db 3: {other:?}"),
            }
        };
        {
            let mut pool = pool_arc.lock();
            assert!(pool.release(scope_id, registry));
        }
        assert_eq!(
            pool_arc.lock().idle.len(),
            1,
            "clean release must idle the connection with no round-trip"
        );

        // Parent has since moved to db 5. Acquiring at the new runtime db must not reuse
        // the idle db-3 connection as-is — it needs a resync onto db 5.
        assert!(
            matches!(
                {
                    pool_arc
                        .lock()
                        .try_acquire(registry, ScopeTarget::Standalone, 5, None)
                },
                ScopeAcquire::NeedsResync
            ),
            "an idle connection on the old db must be resynced to the new parent db"
        );
        crate::scope::resync_idle_connection_database(pool_arc.clone(), ScopeTarget::Standalone, 5)
            .await;
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 5, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected reuse on db 5 after resync: {other:?}"),
            }
        };

        // Prove the reused connection is really on db 5: a key set here must be absent on
        // db 3 (where it idled) and present after re-selecting db 5.
        crate::scope::execute_scope_command(
            scope_id,
            "SET",
            &[b"db5-key".to_vec(), b"here".to_vec()],
            None,
        )
        .await
        .expect("SET must succeed");
        crate::scope::execute_scope_command(scope_id, "SELECT", &[b"3".to_vec()], None)
            .await
            .expect("SELECT 3 must succeed");
        let on_db3 =
            crate::scope::execute_scope_command(scope_id, "GET", &[b"db5-key".to_vec()], None)
                .await
                .expect("GET must succeed");
        assert!(
            matches!(on_db3, redis::Value::Nil),
            "the key must NOT exist on db 3 — the connection wrote it on the new parent db 5"
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// Connections opened on different databases must never be handed out on the wrong
    /// one: with two idle connections at db 3 and db 5, acquiring at runtime db 5 must
    /// reuse the db-5 connection directly (a clean match, no resync), leaving the db-3
    /// connection untouched — the pool never exposes a mixed-database connection.
    ///
    /// A-B: without the db-preferring idle scan `try_acquire` reuses whichever connection
    /// pops first, so an acquire at db 5 could hand out the db-3 connection.
    #[tokio::test]
    async fn pool_prefers_a_matching_database_connection_over_a_mixed_one() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 0;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_003_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        // Seat two connections on distinct databases (3 and 5). Because
        // take_idle_for_resync pops LIFO and skips connections already on the target, the
        // db-3 connection must be held OUT of idle while the second is moved to db 5 —
        // otherwise the second resync would just move the db-3 connection to db 5.
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;
        crate::scope::resync_idle_connection_database(pool_arc.clone(), ScopeTarget::Standalone, 3)
            .await;
        // Hold the db-3 connection by acquiring it, so the next resync can't touch it.
        let held_db3 = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 3, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected to hold the db-3 connection: {other:?}"),
            }
        };
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;
        crate::scope::resync_idle_connection_database(pool_arc.clone(), ScopeTarget::Standalone, 5)
            .await;
        // Return the db-3 connection to idle: now idle holds one db-3 and one db-5 conn.
        {
            let mut pool = pool_arc.lock();
            assert!(pool.release(held_db3, registry));
        }
        {
            let pool = pool_arc.lock();
            let mut dbs: Vec<u32> = pool.idle.iter().map(|c| c.state.selected_db).collect();
            dbs.sort_unstable();
            assert_eq!(
                dbs,
                vec![3, 5],
                "the two idle connections must be seated on db 3 and db 5"
            );
        }

        // Acquire at runtime db 5: must be a clean reuse of the db-5 connection, no resync.
        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 5, None) {
                ScopeAcquire::Reused(id) => id,
                other => {
                    panic!("acquire at db 5 must directly reuse the db-5 connection, not {other:?}")
                }
            }
        };
        // Exactly one connection left idle, and it is the db-3 one (the db-5 one was reused,
        // the db-3 one left untouched — the pool never resynced or exposed it).
        {
            let pool = pool_arc.lock();
            assert_eq!(pool.idle.len(), 1, "one connection must remain idle");
            assert_eq!(
                pool.idle.back().unwrap().state.selected_db,
                3,
                "the untouched idle connection must be the db-3 one"
            );
        }

        // The acquired connection is genuinely on db 5: writing a key and reading it back
        // on db 3 must miss.
        crate::scope::execute_scope_command(
            scope_id,
            "SET",
            &[b"mixed-db-key".to_vec(), b"v".to_vec()],
            None,
        )
        .await
        .expect("SET must succeed");
        crate::scope::execute_scope_command(scope_id, "SELECT", &[b"3".to_vec()], None)
            .await
            .expect("SELECT 3 must succeed");
        let on_db3 =
            crate::scope::execute_scope_command(scope_id, "GET", &[b"mixed-db-key".to_vec()], None)
                .await
                .expect("GET must succeed");
        assert!(
            matches!(on_db3, redis::Value::Nil),
            "the acquired connection wrote on db 5, so the key must be absent on db 3"
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// Core tracker assertion: `ConnectionState.selected_db` must match the underlying
    /// connection's actual database at initialization, after an acquire+resync, and after
    /// release — i.e. the tracker is never out of step with the real connection state.
    ///
    /// This asserts on the tracked `selected_db` directly (peeking the idle connection),
    /// rather than only inferring it from key visibility as the e2e tests do.
    ///
    /// A-B: pre-fix `try_acquire`/`release` wrote `ConnectionState::default()` (selected_db
    /// = 0) on reuse/idle, so the tracker read 0 regardless of the connection's real db.
    #[tokio::test]
    async fn tracked_selected_db_matches_the_connection_across_acquire_and_release() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 4;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_004_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        // Initialization: the connection opens on the configured db (4); the tracker must
        // record 4, not 0.
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;
        assert_eq!(
            pool_arc.lock().idle.back().unwrap().state.selected_db,
            4,
            "a freshly created connection's tracker must match its init database (4)"
        );

        // Acquire at runtime db 6 → resync → the idle connection is now tracked on db 6.
        assert!(matches!(
            {
                pool_arc
                    .lock()
                    .try_acquire(registry, ScopeTarget::Standalone, 6, None)
            },
            ScopeAcquire::NeedsResync
        ));
        crate::scope::resync_idle_connection_database(pool_arc.clone(), ScopeTarget::Standalone, 6)
            .await;
        assert_eq!(
            pool_arc.lock().idle.back().unwrap().state.selected_db,
            6,
            "after resync the tracker must match the new database (6)"
        );

        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 6, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected reuse on db 6: {other:?}"),
            }
        };

        // Release cleanly: the connection idles back, and its tracker must still read 6
        // (the borrow baseline), not be reset to 0 or to the configured db 4.
        {
            let mut pool = pool_arc.lock();
            assert!(pool.release(scope_id, registry));
        }
        assert_eq!(
            pool_arc.lock().idle.back().unwrap().state.selected_db,
            6,
            "after a clean release the tracker must preserve the connection's real db (6)"
        );

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// A failed resync `SELECT` must discard the connection and reclaim its slot, not
    /// re-idle it — otherwise the `NeedsResync` retry loop could spin forever on a
    /// connection that can never reach the target database.
    ///
    /// Force the failure by resyncing to an out-of-range database (the server has 16 by
    /// default, so `SELECT 200` errors). After the failed resync, idle must be empty and
    /// `total_count` back to 0, so the next acquire opens a fresh connection instead of
    /// looping on the broken one.
    #[tokio::test]
    async fn failed_resync_discards_the_connection_and_reclaims_the_slot() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 0;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_005_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));

        // Seat one connection on db 0.
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;
        assert_eq!(pool_arc.lock().idle.len(), 1);
        assert_eq!(pool_arc.lock().total_count.load(Ordering::Acquire), 1);

        // Resync to an out-of-range database → the SELECT fails.
        crate::scope::resync_idle_connection_database(
            pool_arc.clone(),
            ScopeTarget::Standalone,
            200,
        )
        .await;

        // The connection must be gone and its slot reclaimed — not re-idled on a bad db.
        {
            let pool = pool_arc.lock();
            assert_eq!(
                pool.idle.len(),
                0,
                "a failed resync must not return the connection to idle"
            );
            assert_eq!(
                pool.total_count.load(Ordering::Acquire),
                0,
                "a failed resync must reclaim the connection's slot"
            );
        }

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// A rejected init `SELECT` (embedded `ServerError`, not an outer `Err`) must fail the
    /// create — releasing the reservation and seating nothing — not seat a connection
    /// recorded on a database it never selected.
    ///
    /// A-B: the pre-fix `Ok(Ok(_)) => {}` arm swallowed the error and seated it (idle == 1).
    #[tokio::test]
    async fn failed_initialization_select_seats_no_connection_and_reclaims_the_slot() {
        let server = TestServer::start().await;

        // database_id 200 is out of range on a default-16-db server, so the init SELECT
        // is rejected by the server.
        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 200;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_006_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));

        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        {
            let pool = pool_arc.lock();
            assert_eq!(
                pool.idle.len(),
                0,
                "a rejected init SELECT must not seat a connection in idle"
            );
            assert_eq!(
                pool.total_count.load(Ordering::Acquire),
                0,
                "a failed init must release the reservation, not leak the slot"
            );
        }

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// A rejected cleanup `SELECT` (embedded `ServerError`) must discard the connection, not
    /// record `parent_db` and re-idle one sitting on the wrong database. The borrow baseline
    /// is forced out of range (200) so the cleanup `SELECT 200` fails.
    ///
    /// A-B: the pre-fix `matches!(cleanup_result, Ok(Ok(_)))` check re-idled it (idle == 1).
    #[tokio::test]
    async fn failed_cleanup_select_discards_the_connection_and_reclaims_the_slot() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 0;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        let client_id = 7_064_007_u64;
        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
        let registry = crate::pool::get_scope_registry();

        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        let scope_id = {
            let mut pool = pool_arc.lock();
            match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                ScopeAcquire::Reused(id) => id,
                other => panic!("expected a clean reuse on db 0: {other:?}"),
            }
        };

        // Dirty the connection (forces the cleanup pipeline, not the clean path) and force
        // the baseline out of range so the cleanup SELECT 200 is rejected.
        crate::scope::execute_scope_command(scope_id, "SELECT", &[b"1".to_vec()], None)
            .await
            .expect("SELECT 1 must succeed");
        {
            let entry = registry.get(&scope_id).expect("scope entry present");
            let mut conn = entry.connection.lock().await;
            conn.state.parent_db = 200;
        }

        {
            let mut pool = pool_arc.lock();
            assert!(pool.release(scope_id, registry));
        }

        // Cleanup runs in a spawned task — wait for it, then assert discard + slot reclaim.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let idle_after_reclaim = {
                let pool = pool_arc.lock();
                (pool.total_count.load(Ordering::Acquire) == 0).then(|| pool.idle.len())
            };
            if let Some(idle) = idle_after_reclaim {
                assert_eq!(
                    idle, 0,
                    "a failed cleanup SELECT must not re-idle the connection"
                );
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("cleanup did not discard the connection and reclaim the slot in time");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    /// A batch `SELECT` must move `current_database()` when the server applies it,
    /// and must NOT move it when the server rejects it — the pool-release drift
    /// check reads `current_database`, and scope connections handshake into it, so a
    /// poisoned value breaks later acquires. Pins both the store-on-applied wiring in
    /// `send_pipeline` and the reply check (`apply_batch_connection_state_changes`)
    /// that rejects an out-of-range SELECT returned inside an Ok array. Uses a real
    /// standalone server (db 4 valid, db 99 out of range); the companion unit test
    /// covers the dispatch-failure direction.
    #[tokio::test]
    async fn batch_select_moves_current_database_after_successful_dispatch() {
        let server = TestServer::start().await;

        let mut client = {
            let mut request = crate::client::ConnectionRequest::default();
            request.addresses.push(crate::client::NodeAddress {
                host: "127.0.0.1".into(),
                port: server.port,
                unix_socket_path: None,
            });
            crate::client::Client::new(request, None)
                .await
                .expect("client connects to the test server")
        };
        assert_eq!(client.current_database(), 0, "starts on db 0");

        // Drift via a pipeline (non-atomic batch) rather than a bare SELECT.
        let mut pipe = redis::pipe();
        pipe.cmd("SELECT").arg(4).cmd("PING");
        client
            .send_pipeline(&pipe, None, false, None, Default::default())
            .await
            .expect("pipeline with SELECT 4 dispatches on a standalone server");
        assert_eq!(
            client.current_database(),
            4,
            "a successful batch SELECT must move current_database so release sees the drift"
        );

        // Drift back to db 0 via a second pipeline, confirming the tracking follows
        // the last SELECT rather than latching the first.
        let mut back = redis::pipe();
        back.cmd("SELECT").arg(0).cmd("PING");
        client
            .send_pipeline(&back, None, false, None, Default::default())
            .await
            .expect("pipeline with SELECT 0 dispatches");
        assert_eq!(client.current_database(), 0, "the last batch SELECT wins");

        // A rejected SELECT must NOT move current_database: with raise_on_error=false
        // an out-of-range `SELECT 99` comes back as a ServerError *inside* an Ok array,
        // so the outer Result is Ok but the db was never applied. Storing it would
        // poison every later scope acquire (they handshake SELECT <current_database>).
        let mut bad = redis::pipe();
        bad.cmd("SELECT").arg(99).cmd("PING");
        let _ = client
            .send_pipeline(&bad, None, false, None, Default::default())
            .await;
        assert_eq!(
            client.current_database(),
            0,
            "a rejected SELECT reply must not move current_database"
        );

        // A SELECT merely *queued* inside a raw MULTI (no EXEC) replies QUEUED, not
        // OK — the db never changed, so it must not move current_database either.
        let mut queued = redis::pipe();
        queued.cmd("MULTI").cmd("SELECT").arg(5);
        let _ = client
            .send_pipeline(&queued, None, false, None, Default::default())
            .await;
        assert_eq!(
            client.current_database(),
            0,
            "a QUEUED (un-executed) SELECT must not move current_database"
        );
        // Close the dangling transaction so the connection is clean for drop.
        let _ = client.send_command(&mut redis::cmd("DISCARD"), None).await;
    }

    /// `reset_connection_state` must restore the configured db when a SELECT may
    /// have landed untracked. With a raw MULTI/EXEC batch, the SELECT reply is
    /// QUEUED and its success is inside the EXEC reply. The connection moves to
    /// the new db while `current_database` still reads the configured value; the
    /// `db_maybe_dirty` flag is what makes release fail safe here. A-B: without the
    /// flag (drift-only check) this leaks the wrong db.
    #[tokio::test]
    async fn release_restores_db_when_current_database_underreports() {
        use redis::FromRedisValue as _;
        let server = TestServer::start().await;

        let mut client = {
            let mut request = crate::client::ConnectionRequest::default();
            request.addresses.push(crate::client::NodeAddress {
                host: "127.0.0.1".into(),
                port: server.port,
                unix_socket_path: None,
            });
            crate::client::Client::new(request, None)
                .await
                .expect("client connects to the test server")
        };

        // A raw MULTI queues the SELECT. EXEC applies it, but the QUEUED reply
        // alone cannot update current_database.
        let mut pipe = redis::pipe();
        pipe.cmd("MULTI").cmd("SELECT").arg(3).cmd("EXEC");
        client
            .send_pipeline(&pipe, None, true, None, Default::default())
            .await
            .expect("raw MULTI/SELECT/EXEC succeeds");
        assert_eq!(
            client.current_database(),
            0,
            "current_database under-reports: it still reads the configured db"
        );

        // Confirm the connection really drifted to db 3.
        let info_before = client
            .send_command(redis::cmd("CLIENT").arg("INFO"), None)
            .await
            .expect("CLIENT INFO");
        let info_before = String::from_redis_value(&info_before).unwrap_or_default();
        assert!(
            info_before.contains(" db=3"),
            "connection should be on db 3 after the applied SELECT, got: {info_before}"
        );

        // Release reset must restore db 0 despite no tracked drift, driven by the
        // db_maybe_dirty flag.
        client
            .reset_connection_state(0)
            .await
            .expect("reset restores the configured db");
        let info_after = client
            .send_command(redis::cmd("CLIENT").arg("INFO"), None)
            .await
            .expect("CLIENT INFO");
        let info_after = String::from_redis_value(&info_after).unwrap_or_default();
        assert!(
            info_after.contains(" db=0"),
            "reset must restore db 0 even though current_database showed no drift, got: {info_after}"
        );
    }

    /// A "DISCARD without MULTI" reply must be tolerated even with `multi_active`
    /// set — the cluster case, where a successful AllNodes DISCARD still aggregates
    /// to that error (see `reset_connection_state`). A standalone server with no
    /// MULTI open stands in for the reply. A-B validated: the old `is_err()` gate
    /// discarded the connection here.
    #[tokio::test]
    async fn reset_ignores_discard_without_multi_even_when_multi_flag_set() {
        let server = TestServer::start().await;

        let mut client = {
            let mut request = crate::client::ConnectionRequest::default();
            request.addresses.push(crate::client::NodeAddress {
                host: "127.0.0.1".into(),
                port: server.port,
                unix_socket_path: None,
            });
            crate::client::Client::new(request, None)
                .await
                .expect("client connects to the test server")
        };

        // The tracker believes a MULTI is open, but the connection has none, so the
        // server's DISCARD replies "DISCARD without MULTI" — the expected, ignorable
        // error. Reset must still succeed (connection is clean, reusable).
        client.set_multi_sent_for_test(true);
        client
            .reset_connection_state(0)
            .await
            .expect("a DISCARD-without-MULTI reply must be ignored, not propagated");
    }

    /// A max-size-1 async pool holding `client` as its one borrowed connection.
    fn pool_with_borrowed(client: &crate::client::Client) -> (Arc<super::PoolMutex>, u64) {
        let pool_arc = Arc::new(super::PoolMutex::new(
            super::ClientPool::new(super::PoolConfig {
                max_size: 1,
                min_idle: 0,
                idle_timeout: std::time::Duration::from_secs(60),
                request_timeout: std::time::Duration::from_secs(1),
                test_on_borrow: false,
                connection_request: Vec::new(),
                is_async: true,
                configured_database_id: 0,
                abandon_timeout: std::time::Duration::from_secs(300),
            })
            .expect("valid pool config"),
        ));
        let client_id = {
            let mut pool = pool_arc.lock();
            let id = pool.add_client(client.clone());
            assert_eq!(pool.try_acquire(), id as i64);
            id
        };
        (pool_arc, client_id)
    }

    fn request_for(ports: &[u16]) -> crate::client::ConnectionRequest {
        let mut request = crate::client::ConnectionRequest::default();
        for &port in ports {
            request.addresses.push(crate::client::NodeAddress {
                host: "127.0.0.1".into(),
                port,
                unix_socket_path: None,
            });
        }
        request
    }

    /// Release must discard a connection the borrow left unusable and still reuse a
    /// clean one; the dirty commands are flagged at dispatch (`unresettable`). The
    /// read-only cases pin that read-only mode, which rejects DISCARD locally, still
    /// reuses a clean connection.
    #[tokio::test]
    async fn release_discards_a_connection_left_unusable() {
        let cases: [(bool, &[&str], bool); 8] = [
            (false, &["PING"], true),
            (false, &["CLIENT", "REPLY", "SKIP"], false),
            (false, &["CLIENT", "REPLY", "OFF"], false),
            (false, &["SUBSCRIBE", "release-discard-test"], false),
            (false, &["MONITOR"], false),
            (false, &["RESET"], false),
            (true, &["PING"], true),
            (true, &["CLIENT", "REPLY", "OFF"], false),
        ];
        for (read_only, command, reused) in cases {
            let server = TestServer::start().await;

            let mut request = request_for(&[server.port]);
            request.read_only = read_only;
            let mut client = crate::client::Client::new(request, None)
                .await
                .expect("client connects to the test server");
            let (pool_arc, client_id) = pool_with_borrowed(&client);

            let mut cmd = redis::cmd(command[0]);
            for arg in &command[1..] {
                cmd.arg(*arg);
            }
            let _ = client.send_command(&mut cmd, None).await;

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(
                pool.idle_count(),
                u32::from(reused),
                "read_only={read_only} {command:?}: reused={reused} expected"
            );
            let _ = pool.drain_discarded_ids();
        }
    }

    /// With replicas and read routing, a `CLIENT REPLY OFF` must still discard the
    /// client wherever it landed. A-B: re-idled before the reset caught replicas.
    #[tokio::test]
    async fn release_discards_a_replica_left_unusable() {
        let primary = TestServer::start().await;
        let replica = TestServer::start_replica_of(primary.port).await;

        for (read_only, command, reused) in [
            (false, &["PING"][..], true),
            (false, &["CLIENT", "REPLY", "OFF"][..], false),
            (true, &["PING"][..], true),
            (true, &["CLIENT", "REPLY", "OFF"][..], false),
        ] {
            let mut request = request_for(&[primary.port, replica.port]);
            request.read_from = Some(crate::client::ReadFrom::PreferReplica);
            request.read_only = read_only;
            let mut client = crate::client::Client::new(request, None)
                .await
                .expect("client connects to primary and replica");
            let (pool_arc, client_id) = pool_with_borrowed(&client);

            let mut cmd = redis::cmd(command[0]);
            for arg in &command[1..] {
                cmd.arg(*arg);
            }
            let _ = client.send_command(&mut cmd, None).await;

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(
                pool.idle_count(),
                u32::from(reused),
                "read_only={read_only} {command:?}: reused={reused} expected"
            );
            let _ = pool.drain_discarded_ids();
        }
    }

    /// A replica going down must not make a clean borrow's release discard a client
    /// that still serves commands. A-B: discarded when release probed every node
    /// with SELECT.
    #[tokio::test]
    async fn release_reuses_a_client_while_a_replica_is_down() {
        let primary = TestServer::start().await;
        let replica = TestServer::start_replica_of(primary.port).await;

        let mut request = request_for(&[primary.port, replica.port]);
        request.read_from = Some(crate::client::ReadFrom::PreferReplica);
        let mut client = crate::client::Client::new(request, None)
            .await
            .expect("client connects to primary and replica");
        let (pool_arc, client_id) = pool_with_borrowed(&client);

        drop(replica);
        client
            .send_command(redis::cmd("SET").arg("k").arg("v"), None)
            .await
            .expect("the primary still serves writes");

        super::release_client_async(pool_arc.clone(), client_id).await;
        let mut pool = pool_arc.lock();
        assert_eq!(pool.idle_count(), 1, "a usable client must be re-idled");
        assert!(pool.drain_discarded_ids().is_empty());
    }

    /// Creates ACL user `name` with `rules` and returns a request that logs in as it.
    async fn acl_user_request(
        port: u16,
        name: &str,
        rules: &[&str],
    ) -> crate::client::ConnectionRequest {
        let mut admin = crate::client::Client::new(request_for(&[port]), None)
            .await
            .expect("admin client connects");
        let mut setuser = redis::cmd("ACL");
        setuser.arg("SETUSER").arg(name).arg("on").arg("nopass");
        for rule in rules {
            setuser.arg(*rule);
        }
        admin
            .send_command(&mut setuser, None)
            .await
            .expect("create ACL user");

        let mut request = request_for(&[port]);
        request.authentication_info = Some(crate::client::AuthenticationInfo {
            username: Some(name.into()),
            password: Some("unused".into()),
            ..Default::default()
        });
        // Pin the precondition on a throwaway client (`ACL DRYRUN` needs 7.0+).
        let mut probe = crate::client::Client::new(request.clone(), None)
            .await
            .expect("probe client connects as the restricted user");
        let denied = probe.send_command(&mut redis::cmd("DISCARD"), None).await;
        assert_eq!(
            denied.map_err(|e| e.kind()),
            Err(redis::ErrorKind::PermissionDenied),
            "{name} must be denied DISCARD"
        );
        request
    }

    /// A clean borrow by an ACL user without `@transaction` must be reused: release
    /// sends no DISCARD for it to be denied. A-B: discarded when release always sent
    /// DISCARD and failed on its `NOPERM`.
    #[tokio::test]
    async fn release_reuses_a_client_without_transaction_permission() {
        let server = TestServer::start().await;

        let request = acl_user_request(server.port, "notx", &["+@all", "-@transaction"]).await;
        let mut client = crate::client::Client::new(request, None)
            .await
            .expect("client connects as the restricted user");
        let (pool_arc, client_id) = pool_with_borrowed(&client);
        client
            .send_command(&mut redis::cmd("PING"), None)
            .await
            .expect("PING as the restricted user");

        super::release_client_async(pool_arc.clone(), client_id).await;
        let mut pool = pool_arc.lock();
        assert_eq!(pool.idle_count(), 1, "a clean borrow must be re-idled");
        assert!(pool.drain_discarded_ids().is_empty());
    }

    /// A user who may MULTI but not DISCARD leaves the transaction open when their
    /// own DISCARD is denied; release must discard the client. A-B: re-idled with
    /// MULTI open when a denied release DISCARD counted as benign.
    #[tokio::test]
    async fn release_discards_a_client_whose_discard_was_denied() {
        let server = TestServer::start().await;

        let request = acl_user_request(server.port, "nodisc", &["+@all", "-discard"]).await;
        let mut client = crate::client::Client::new(request, None)
            .await
            .expect("client connects as the restricted user");
        let (pool_arc, client_id) = pool_with_borrowed(&client);
        client
            .send_command(&mut redis::cmd("MULTI"), None)
            .await
            .expect("MULTI is allowed");
        let denied = client.send_command(&mut redis::cmd("DISCARD"), None).await;
        assert_eq!(
            denied.map_err(|e| e.kind()),
            Err(redis::ErrorKind::PermissionDenied)
        );

        super::release_client_async(pool_arc.clone(), client_id).await;
        let mut pool = pool_arc.lock();
        assert_eq!(pool.idle_count(), 0, "an open MULTI must not be re-idled");
        assert_eq!(pool.drain_discarded_ids(), vec![client_id]);
    }

    /// A WATCH without MULTI must not leak to the next borrower, whose EXEC would
    /// abort on a key it never watched. A-B: leaked when release sent only DISCARD,
    /// which doesn't unwatch without an open MULTI.
    #[tokio::test]
    async fn release_unwatches_a_watch_without_multi() {
        let server = TestServer::start().await;

        let mut client = crate::client::Client::new(request_for(&[server.port]), None)
            .await
            .expect("client connects");
        let mut other = crate::client::Client::new(request_for(&[server.port]), None)
            .await
            .expect("second client connects");
        let (pool_arc, client_id) = pool_with_borrowed(&client);
        client
            .send_command(redis::cmd("WATCH").arg("watched"), None)
            .await
            .expect("WATCH");

        super::release_client_async(pool_arc.clone(), client_id).await;
        assert_eq!(pool_arc.lock().idle_count(), 1, "WATCH alone is resettable");

        other
            .send_command(redis::cmd("SET").arg("watched").arg("changed"), None)
            .await
            .expect("touch the watched key from another connection");
        client
            .send_command(&mut redis::cmd("MULTI"), None)
            .await
            .expect("MULTI");
        client
            .send_command(redis::cmd("SET").arg("unrelated").arg("v"), None)
            .await
            .expect("queue SET");
        let exec = client
            .send_command(&mut redis::cmd("EXEC"), None)
            .await
            .expect("EXEC");
        assert_ne!(
            exec,
            redis::Value::Nil,
            "the next borrower's EXEC must not abort"
        );
    }

    /// A client released with its circuit breaker open must be reused with the
    /// breaker still open, so it keeps protecting callers, whether the borrow was
    /// clean or sent MULTI or WATCH (the reset's DISCARD/UNWATCH skip the breaker).
    /// A-B: discarded when release always sent DISCARD (clean) or when the breaker
    /// refused the reset command (MULTI, WATCH).
    #[tokio::test]
    async fn release_keeps_a_client_whose_breaker_is_open() {
        for sent in [None, Some("MULTI"), Some("WATCH")] {
            let server = TestServer::start().await;

            let mut request = request_for(&[server.port]);
            request.client_circuit_breaker = Some(crate::client::ClientCircuitBreakerConfig {
                window_size_ms: 60_000,
                failure_rate_threshold: 0.5,
                min_errors: 1,
                open_timeout_ms: 60_000,
                count_timeouts: true,
                consecutive_successes: 1,
            });
            let mut client = crate::client::Client::new(request, None)
                .await
                .expect("client connects");
            let (pool_arc, client_id) = pool_with_borrowed(&client);
            if let Some(command) = sent {
                let mut cmd = redis::cmd(command);
                if command == "WATCH" {
                    cmd.arg("watched");
                }
                client.send_command(&mut cmd, None).await.expect(command);
            }
            client.trip_circuit_breaker_for_test();

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(pool.idle_count(), 1, "{sent:?}");
            assert!(pool.drain_discarded_ids().is_empty(), "{sent:?}");
            assert!(
                !client.is_circuit_breaker_healthy(),
                "{sent:?}: the re-idled client must keep its open breaker"
            );
        }
    }

    /// A blocking command still in flight when the client is released (the caller
    /// gave up waiting) holds the connection, so release must discard the client
    /// even though the borrow sent nothing else to reset. A-B: re-idled with the
    /// BLPOP still blocking it.
    #[tokio::test]
    async fn release_discards_a_client_with_a_blocking_command_in_flight() {
        let server = TestServer::start().await;

        let client = crate::client::Client::new(request_for(&[server.port]), None)
            .await
            .expect("client connects");
        let (pool_arc, client_id) = pool_with_borrowed(&client);

        // What a binding does around a blocking dispatch.
        let flag = super::get_blocking_flag(client_id).expect("pooled client has a flag");
        flag.fetch_add(1, std::sync::atomic::Ordering::Release);
        let mut blocked = client.clone();
        let blpop = tokio::spawn(async move {
            let _ = blocked
                .send_command(redis::cmd("BLPOP").arg("empty").arg(0), None)
                .await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        super::release_client_async(pool_arc.clone(), client_id).await;
        {
            let mut pool = pool_arc.lock();
            assert_eq!(
                pool.idle_count(),
                0,
                "a blocked client must not be re-idled"
            );
            assert_eq!(pool.drain_discarded_ids(), vec![client_id]);
        }
        blpop.abort();
    }

    /// Longer than a connection's own close on drop, shorter than the 3 s periodic
    /// check that closes a dropped node's socket without a kill.
    const SOCKET_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

    async fn connection_id(client: &mut crate::client::Client) -> i64 {
        match client
            .send_command(redis::cmd("CLIENT").arg("ID"), None)
            .await
        {
            Ok(redis::Value::Int(id)) => id,
            other => panic!("unexpected CLIENT ID reply: {other:?}"),
        }
    }

    /// The server's `CLIENT LIST` line for connection `id`, empty once it is gone.
    async fn client_list_line(observer: &mut crate::client::Client, id: i64) -> String {
        match observer
            .send_command(redis::cmd("CLIENT").arg("LIST").arg("ID").arg(id), None)
            .await
        {
            Ok(redis::Value::BulkString(line)) => String::from_utf8_lossy(&line).into_owned(),
            Ok(redis::Value::VerbatimString { text, .. }) => text,
            other => panic!("unexpected CLIENT LIST reply: {other:?}"),
        }
    }

    /// Whether connection `id` is still open after waiting up to `settle` for it to close.
    async fn still_open_after(
        observer: &mut crate::client::Client,
        id: i64,
        settle: std::time::Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + settle;
        loop {
            let open = !client_list_line(observer, id).await.is_empty();
            if !open || std::time::Instant::now() >= deadline {
                return open;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    async fn wait_until_running(observer: &mut crate::client::Client, id: i64, cmd: &str) {
        let field = format!("cmd={cmd} ");
        for _ in 0..40 {
            if client_list_line(observer, id).await.contains(&field) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("precondition: connection {id} never showed {field}");
    }

    /// Destroying a pool closes a borrowed client's socket, so a blocked BLPOP
    /// fails and the server drops it. A-B: pre-fix the socket stays open.
    #[tokio::test]
    async fn destroy_kills_a_borrowed_blocking_client() {
        let server = TestServer::start().await;
        let mut client = crate::client::Client::new(request_for(&[server.port]), None)
            .await
            .expect("client connects");
        let mut observer = crate::client::Client::new(request_for(&[server.port]), None)
            .await
            .expect("observer connects");
        let (pool_arc, _) = pool_with_borrowed(&client);
        let id = connection_id(&mut client).await;
        let mut blocked = client.clone();
        let blpop = tokio::spawn(async move {
            blocked
                .send_command(redis::cmd("BLPOP").arg("empty").arg(0), None)
                .await
        });
        wait_until_running(&mut observer, id, "blpop").await;

        super::ClientPool::destroy(pool_arc.lock());

        assert!(
            !still_open_after(&mut observer, id, SOCKET_SETTLE).await,
            "the destroyed pool's borrowed socket is still open"
        );
        let result = tokio::time::timeout(SOCKET_SETTLE, blpop)
            .await
            .expect("the blocked BLPOP returns once its socket closes")
            .expect("join");
        assert!(result.is_err(), "BLPOP on a killed socket: {result:?}");
    }

    /// Destroy is a force close: a slow non-blocking command in flight fails. A-B:
    /// pre-fix it completes once the server answers.
    #[tokio::test]
    async fn destroy_fails_in_flight_non_blocking_command() {
        let server = TestServer::start().await;
        let mut request = request_for(&[server.port]);
        // Above the pause, so the command can't time out on its own.
        request.request_timeout = Some(5_000);
        let mut client = crate::client::Client::new(request, None)
            .await
            .expect("client connects");
        let mut observer = crate::client::Client::new(request_for(&[server.port]), None)
            .await
            .expect("observer connects");
        let (pool_arc, _) = pool_with_borrowed(&client);
        let id = connection_id(&mut client).await;
        observer
            .send_command(
                redis::cmd("CLIENT").arg("PAUSE").arg(2_000).arg("WRITE"),
                None,
            )
            .await
            .expect("CLIENT PAUSE");
        let mut slow = client.clone();
        let set = tokio::spawn(async move {
            slow.send_command(redis::cmd("SET").arg("paused-key").arg("v"), None)
                .await
        });
        wait_until_running(&mut observer, id, "set").await;

        super::ClientPool::destroy(pool_arc.lock());

        let result = tokio::time::timeout(SOCKET_SETTLE, set)
            .await
            .expect("the in-flight SET returns once its socket closes")
            .expect("join");
        assert!(result.is_err(), "SET on a killed socket: {result:?}");
        assert!(
            !still_open_after(&mut observer, id, SOCKET_SETTLE).await,
            "the destroyed pool's borrowed socket is still open"
        );
    }

    /// Idle eviction and abandon reclaim close the discarded client's socket at
    /// once, and leave the pool's other clients working. A-B: pre-fix each socket
    /// stays open until the periodic connection check notices the drop.
    #[tokio::test]
    async fn discard_kills_idle_and_reclaimed_sockets() {
        let server = TestServer::start().await;
        let connect = || crate::client::Client::new(request_for(&[server.port]), None);
        let mut observer = connect().await.expect("observer connects");
        let (mut evicted, mut reclaimed, mut kept) = (
            connect().await.expect("client connects"),
            connect().await.expect("client connects"),
            connect().await.expect("client connects"),
        );
        let evicted_id = connection_id(&mut evicted).await;
        let reclaimed_id = connection_id(&mut reclaimed).await;
        let pool_arc = Arc::new(super::PoolMutex::new(
            super::ClientPool::new(super::PoolConfig {
                max_size: 3,
                min_idle: 0,
                idle_timeout: std::time::Duration::from_millis(100),
                request_timeout: std::time::Duration::from_secs(1),
                test_on_borrow: false,
                connection_request: Vec::new(),
                is_async: true,
                configured_database_id: 0,
                abandon_timeout: std::time::Duration::from_secs(300),
            })
            .expect("valid pool config"),
        ));
        pool_arc.lock().add_client(evicted.clone());
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        {
            let mut pool = pool_arc.lock();
            let reclaimed_pool_id = pool.add_client(reclaimed.clone());
            pool.add_client(kept.clone());
            assert!(pool.try_acquire() >= 0, "borrows the kept client");
            assert_eq!(pool.try_acquire(), reclaimed_pool_id as i64);
            assert_eq!(pool.try_acquire(), -3, "evicts the expired client");
            // What the abandon monitor does to an inactive borrow.
            let entry = pool.remove_in_use(reclaimed_pool_id).expect("borrowed");
            pool.discard_entry(entry);
        }

        assert!(
            !still_open_after(&mut observer, evicted_id, SOCKET_SETTLE).await,
            "the evicted idle client's socket is still open"
        );
        assert!(
            !still_open_after(&mut observer, reclaimed_id, SOCKET_SETTLE).await,
            "the reclaimed client's socket is still open"
        );
        assert_eq!(
            kept.send_command(&mut redis::cmd("PING"), None)
                .await
                .expect("the pool's other client keeps working"),
            redis::Value::SimpleString("PONG".into())
        );
    }

    /// A blocking command that the client timed out on (the server was paused) may
    /// leave its waiter armed, so release must discard the client even though the
    /// binding's blocking counter already dropped to zero. One that the server
    /// answered (nil on its own timeout) leaves nothing behind. Covers a single
    /// command, a pipeline and a transaction. A-B: each re-idled after the
    /// client-side timeout when its call site didn't flag it.
    #[tokio::test]
    async fn release_discards_a_client_whose_blocking_command_timed_out() {
        for sent in ["command", "pipeline", "transaction"] {
            let server = TestServer::start().await;

            let mut client = crate::client::Client::new(request_for(&[server.port]), None)
                .await
                .expect("client connects");
            let mut other = crate::client::Client::new(request_for(&[server.port]), None)
                .await
                .expect("second client connects");
            let (pool_arc, client_id) = pool_with_borrowed(&client);
            let mut blpop = redis::cmd("BLPOP");
            blpop.arg("empty").arg(0.1);
            let mut batch = redis::pipe();
            batch.add_command(blpop.clone());
            if sent == "transaction" {
                batch.atomic();
            }
            let send = |client: &mut crate::client::Client| {
                let (blpop, batch) = (blpop.clone(), batch.clone());
                let mut client = client.clone();
                async move {
                    match sent {
                        "command" => client.send_command(&mut blpop.clone(), None).await,
                        "pipeline" => {
                            client
                                .send_pipeline(
                                    &batch,
                                    None,
                                    true,
                                    Some(1_000),
                                    redis::PipelineRetryStrategy::default(),
                                )
                                .await
                        }
                        _ => {
                            client
                                .send_transaction(&batch, None, Some(1_000), true)
                                .await
                        }
                    }
                }
            };

            send(&mut client)
                .await
                .unwrap_or_else(|e| panic!("{sent}: the server answers BLPOP's own timeout: {e}"));
            assert!(
                !client.borrow_is_dirty_for_test(),
                "{sent}: a nil BLPOP is clean"
            );

            other
                .send_command(redis::cmd("CLIENT").arg("PAUSE").arg(3_000), None)
                .await
                .expect("CLIENT PAUSE");
            let err = send(&mut client)
                .await
                .expect_err("the paused server never answers in time");
            assert!(err.is_timeout(), "{sent}: client-side timeout: {err}");

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(
                pool.idle_count(),
                0,
                "{sent}: a timed-out blocker must not be re-idled"
            );
            assert_eq!(pool.drain_discarded_ids(), vec![client_id], "{sent}");
        }
    }

    /// A MULTI or WATCH the open circuit breaker refused never reached the server, so
    /// it must not mark the borrow dirty. A-B: marked dirty when tracking ran before
    /// the breaker check.
    #[tokio::test]
    async fn breaker_refused_multi_and_watch_are_not_tracked() {
        let server = TestServer::start().await;

        let mut request = request_for(&[server.port]);
        request.client_circuit_breaker = Some(crate::client::ClientCircuitBreakerConfig {
            window_size_ms: 60_000,
            failure_rate_threshold: 0.5,
            min_errors: 1,
            open_timeout_ms: 60_000,
            count_timeouts: true,
            consecutive_successes: 1,
        });
        let mut client = crate::client::Client::new(request, None)
            .await
            .expect("client connects");
        client.trip_circuit_breaker_for_test();

        for (command, arg) in [("MULTI", None), ("WATCH", Some("watched"))] {
            let mut cmd = redis::cmd(command);
            if let Some(arg) = arg {
                cmd.arg(arg);
            }
            assert!(
                client.send_command(&mut cmd, None).await.is_err(),
                "{command}: the open breaker must refuse it"
            );
        }
        assert!(
            !client.borrow_is_dirty_for_test(),
            "a refused command must not mark the borrow dirty"
        );
    }

    /// A command refused for want of an in-flight slot never reached the server, so
    /// it must not mark the client unresettable and release must reuse it. A-B:
    /// discarded when tracking ran before the in-flight reserve.
    #[tokio::test]
    async fn release_reuses_a_client_after_an_inflight_refused_command() {
        for args in [&["MONITOR"][..], &["RESET"], &["CLIENT", "REPLY", "OFF"]] {
            let server = TestServer::start().await;

            let mut client = crate::client::Client::new(request_for(&[server.port]), None)
                .await
                .expect("client connects");
            let (pool_arc, client_id) = pool_with_borrowed(&client);

            let held: Vec<_> = std::iter::from_fn(|| client.reserve_inflight_request()).collect();
            let mut cmd = redis::cmd(args[0]);
            for arg in &args[1..] {
                cmd.arg(*arg);
            }
            let err = client
                .send_command(&mut cmd, None)
                .await
                .expect_err("no in-flight slot");
            assert!(
                err.to_string().contains("maximum inflight"),
                "{args:?}: refused by the limit: {err}"
            );
            drop(held);

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(pool.idle_count(), 1, "{args:?}");
            assert!(pool.drain_discarded_ids().is_empty(), "{args:?}");
        }
    }

    /// A MULTI or WATCH that read-only mode rejects locally never reached the server,
    /// so release must still reuse the client. A-B: discarded when the rejected
    /// command was tracked as sent.
    #[tokio::test]
    async fn release_reuses_a_read_only_client_after_a_rejected_multi() {
        for command in ["MULTI", "WATCH"] {
            let server = TestServer::start().await;

            let mut request = request_for(&[server.port]);
            request.read_only = true;
            let mut client = crate::client::Client::new(request, None)
                .await
                .expect("read-only client connects");
            let (pool_arc, client_id) = pool_with_borrowed(&client);

            let mut cmd = redis::cmd(command);
            if command == "WATCH" {
                cmd.arg("watched");
            }
            let rejected = client.send_command(&mut cmd, None).await;
            assert_eq!(
                rejected.map_err(|e| e.kind()),
                Err(redis::ErrorKind::ReadOnly),
                "{command}"
            );

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(pool.idle_count(), 1, "{command}: must be re-idled");
            assert!(pool.drain_discarded_ids().is_empty(), "{command}");
        }
    }

    /// Read-only mode rejects a pipeline holding MULTI or WATCH before it reaches the
    /// server, so release must re-idle the client. A-B: discarded when the rejected
    /// batch was still tracked as sent.
    #[tokio::test]
    async fn release_reuses_a_read_only_client_after_a_rejected_multi_pipeline() {
        for command in ["MULTI", "WATCH"] {
            let server = TestServer::start().await;

            let mut request = request_for(&[server.port]);
            request.read_only = true;
            let mut client = crate::client::Client::new(request, None)
                .await
                .expect("read-only client connects");
            let (pool_arc, client_id) = pool_with_borrowed(&client);

            let mut pipe = redis::pipe();
            pipe.cmd(command);
            if command == "WATCH" {
                pipe.arg("watched");
            }
            client
                .send_pipeline(
                    &pipe,
                    None,
                    false,
                    None,
                    redis::PipelineRetryStrategy::default(),
                )
                .await
                .expect_err("read-only mode rejects the batch");

            super::release_client_async(pool_arc.clone(), client_id).await;
            let mut pool = pool_arc.lock();
            assert_eq!(pool.idle_count(), 1, "{command}: must be re-idled");
            assert!(pool.drain_discarded_ids().is_empty(), "{command}");
        }
    }

    /// End-to-end through the FFI entry `acquire_scope_outcome`, exercising the glue the
    /// direct-call tests skip: that a non-zero parent `current_database()` is actually
    /// read from the client registry, that a wrong-db idle connection drives the
    /// `NeedsResync` spawn (first call returns -1), and that the FFI retry converges to
    /// a `Reused` scope on the parent's runtime db.
    ///
    /// The other pool tests all run on db 0, so the `.unwrap_or(0)` registry read and the
    /// resync spawn are indistinguishable from no-ops there. Here the parent SELECTs db 4
    /// before the scope opens on db 0, so only a working glue path yields a db-4 scope.
    #[tokio::test]
    async fn acquire_scope_outcome_reads_the_parent_runtime_db_and_retries_to_reuse() {
        let server = TestServer::start().await;

        let connection_request_bytes = {
            use protobuf::Message as _;
            let mut request = crate::connection_request::ConnectionRequest::new();
            request
                .addresses
                .push(crate::connection_request::NodeAddress {
                    host: "127.0.0.1".into(),
                    port: server.port.into(),
                    ..Default::default()
                });
            request.lib_name = "GlideRust".into();
            request.database_id = 0;
            request
                .write_to_bytes()
                .expect("serialize connection request")
        };

        // A real, connected parent client that has SELECTed db 4, so its shared
        // current_database() (an Arc<AtomicU32>) reports 4 to acquire_scope_outcome.
        let mut parent = {
            let mut request = crate::client::ConnectionRequest::default();
            request.addresses.push(crate::client::NodeAddress {
                host: "127.0.0.1".into(),
                port: server.port,
                unix_socket_path: None,
            });
            crate::client::Client::new(request, None)
                .await
                .expect("parent client connects to the test server")
        };
        let mut select = redis::cmd("SELECT");
        select.arg(4);
        parent
            .send_command(&mut select, None)
            .await
            .expect("parent SELECT 4 succeeds");
        assert_eq!(parent.current_database(), 4, "parent must now report db 4");

        let client_id = 7_064_008_u64;
        crate::scope::register_client(client_id, parent);

        let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
            ScopePoolConfig::default(),
            connection_request_bytes.clone(),
            client_id,
        )));
        crate::pool::get_client_scope_pools()
            .insert(client_id, ScopePoolHandle::for_test(&pool_arc));

        // Seat one idle connection on db 0 (mismatched with the parent's db 4).
        let reservation = pool_arc
            .lock()
            .reserve_slot()
            .expect("pool must grant a reservation");
        let _ = crate::scope::create_scope_connection(
            pool_arc.clone(),
            None,
            &connection_request_bytes,
            ScopeTarget::Standalone,
            reservation,
        )
        .await;

        // First FFI acquire: the only idle connection is on db 0 while the parent is on
        // db 4, so the glue must read db 4, return -1, and spawn the resync.
        let handle = tokio::runtime::Handle::current();
        let first = crate::scope::acquire_scope_outcome(
            client_id,
            connection_request_bytes.clone(),
            &handle,
            None,
        );
        assert!(
            matches!(first, crate::scope::ScopeAcquireOutcome::Retry(_)),
            "a wrong-db idle connection must defer the acquire and spawn a resync: {first:?}"
        );

        let scope_id = crate::scope::acquire_scope(
            client_id,
            connection_request_bytes.clone(),
            &handle,
            None,
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("acquire converges to a reused scope after resync");

        // The reused connection must really be on db 4: a key set here is absent on db 0.
        crate::scope::execute_scope_command(
            scope_id,
            "SET",
            &[b"db4-key".to_vec(), b"here".to_vec()],
            None,
        )
        .await
        .expect("SET on the acquired scope succeeds");
        crate::scope::execute_scope_command(scope_id, "SELECT", &[b"0".to_vec()], None)
            .await
            .expect("SELECT 0 succeeds");
        let on_db0 =
            crate::scope::execute_scope_command(scope_id, "GET", &[b"db4-key".to_vec()], None)
                .await
                .expect("GET succeeds");
        assert!(
            matches!(on_db0, redis::Value::Nil),
            "the key must be absent on db 0 — acquire_scope_outcome handed out a db-4 connection"
        );

        crate::scope::unregister_client(client_id);
        crate::pool::get_client_scope_pools().remove(&client_id);
    }

    #[test]
    fn guard_commit_keeps_slot_drop_reclaims_it() {
        let count = Arc::new(AtomicU32::new(2));

        let committed = ScopeReservation::for_test(count.clone());
        committed.commit();
        assert_eq!(
            count.load(Ordering::Acquire),
            2,
            "commit must not decrement the reservation count"
        );

        let dropped = ScopeReservation::for_test(count.clone());
        drop(dropped);
        assert_eq!(
            count.load(Ordering::Acquire),
            1,
            "dropping an uncommitted guard must give the slot back exactly once"
        );
    }

    /// Regression: a detached creation task cancelled before commit must still
    /// give its reservation back.
    #[tokio::test]
    async fn guard_reclaims_slot_when_creation_task_is_cancelled() {
        let count = Arc::new(AtomicU32::new(1));
        let count_in_task = count.clone();

        // Task parks forever (models a create_scope_connection blocked on a
        // paused shard), then gets cancelled.
        let handle = tokio::spawn(async move {
            let _reservation = ScopeReservation::for_test(count_in_task);
            futures::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        handle.abort();
        let _ = handle.await;

        assert_eq!(
            count.load(Ordering::Acquire),
            0,
            "a cancelled creation task must give its reservation back, not leak it"
        );
    }

    #[test]
    fn give_back_saturates_at_zero() {
        let count = Arc::new(AtomicU32::new(0));

        drop(ScopeReservation::for_test(count.clone()));
        assert_eq!(
            count.load(Ordering::Acquire),
            0,
            "guard give-back must saturate at zero"
        );

        saturating_dec(&count);
        assert_eq!(
            count.load(Ordering::Acquire),
            0,
            "saturating_dec must saturate at zero"
        );
    }

    /// Two concurrent borrowers of the same healthy target must EACH reserve
    /// their own slot while capacity is free (RFC #5815: concurrent dials are
    /// unbounded up to max_total), never serialize on one in-flight creation.
    #[test]
    fn distinct_borrower_same_target_each_reserve() {
        let config = ScopePoolConfig {
            max_total: 8,
            ..ScopePoolConfig::default()
        };
        let mut pool = ScopePool::new(config, Vec::new(), 1);
        let registry: DashMap<u64, ScopeEntry> = DashMap::new();
        let target = ScopeTarget::cluster_primary("10.0.0.1:6379");

        // Borrower #1 reserves and holds its slot (its creation is in flight).
        let _r1 = match pool.try_acquire(&registry, target.clone(), 0, None) {
            ScopeAcquire::Reserved { reservation, .. } => reservation,
            other => panic!("borrower #1 must reserve, got {other:?}"),
        };
        let _r2 = match pool.try_acquire(&registry, target, 0, None) {
            ScopeAcquire::Reserved { reservation, .. } => reservation,
            other => panic!(
                "a distinct concurrent borrower of the same target must reserve \
                 (not serialize), got {other:?}"
            ),
        };
        assert_eq!(
            pool.total_count.load(Ordering::Acquire),
            2,
            "both distinct borrowers reserve their own slot"
        );
    }

    /// A standalone scope opens against a server bound to the IPv6 loopback `::1`,
    /// for both the bare (`::1`) and bracketed (`[::1]`) host spellings. The old scope
    /// path built a `redis://::1:PORT` URL and re-parsed it; redis-rs rejects the
    /// unbracketed IPv6 host, so the scope never seated and the borrower saw only an
    /// eventual pool-exhaustion timeout. Building `ConnectionInfo` directly — and
    /// trimming brackets on the standalone host as the cluster branch does — makes both
    /// spellings connect. Pre-fix, `create_scope_connection` seats nothing and the
    /// `try_acquire` below panics.
    #[tokio::test]
    async fn scope_opens_against_ipv6_standalone_target() {
        let server = TestServer::start_ipv6().await;

        // Both accepted IPv6 spellings must seat a connection. The bracketed form is
        // the cluster-vs-standalone asymmetry the standalone bracket-trim closes.
        for (offset, host) in [(0_u64, "::1"), (1_u64, "[::1]")] {
            // Seed the scope with the host as a `NodeAddress` would carry it.
            let connection_request_bytes = {
                use protobuf::Message as _;
                let mut request = crate::connection_request::ConnectionRequest::new();
                request
                    .addresses
                    .push(crate::connection_request::NodeAddress {
                        host: host.into(),
                        port: server.port.into(),
                        ..Default::default()
                    });
                request.lib_name = "GlideRust".into();
                request
                    .write_to_bytes()
                    .expect("serialize connection request")
            };

            let client_id = 7_124_000_u64 + offset;
            let pool_arc = Arc::new(ScopeMutex::new(ScopePool::new(
                ScopePoolConfig::default(),
                connection_request_bytes.clone(),
                client_id,
            )));
            crate::pool::get_client_scope_pools()
                .insert(client_id, ScopePoolHandle::for_test(&pool_arc));
            let registry = crate::pool::get_scope_registry();

            // Reserve a slot the RAII way (#7120), then hand the guard to the creator.
            let reservation = pool_arc
                .lock()
                .reserve_slot()
                .expect("pool must grant a reservation");
            let _ = crate::scope::create_scope_connection(
                pool_arc.clone(),
                None,
                &connection_request_bytes,
                ScopeTarget::Standalone,
                reservation,
            )
            .await;

            // The connection must have seated. Pre-fix, create fails, idle is empty,
            // and this acquire returns `Reserved` (the slot was counted before connecting).
            let scope_id = {
                let mut pool = pool_arc.lock();
                match pool.try_acquire(registry, ScopeTarget::Standalone, 0, None) {
                    ScopeAcquire::Reused(id) => id,
                    other => {
                        panic!("scope against {host} did not seat a connection: {other:?}")
                    }
                }
            };

            // And it is a live, usable connection.
            let pong = crate::scope::execute_scope_command(scope_id, "PING", &[], None)
                .await
                .expect("PING on the IPv6 scope must succeed");
            assert!(
                matches!(&pong, redis::Value::SimpleString(s) if s == "PONG")
                    || matches!(&pong, redis::Value::BulkString(b) if b.as_ref() == b"PONG"),
                "unexpected PING reply from IPv6 scope ({host}): {pong:?}"
            );

            crate::pool::get_client_scope_pools().remove(&client_id);
        }
    }
}

/// Tests for the abandon-monitor race fix (issue #6971).
///
/// The abandon monitor must skip `PooledClient` entries whose `is_blocking` flag
/// is `true`.  These tests verify the invariant end-to-end using the live monitor
/// task against a pool populated with a lazy (no-connection) test client.
///
/// No real Valkey server is required.
#[cfg(test)]
mod abandon_monitor_tests {
    use super::*;
    use std::time::Duration;

    /// Build a `PoolConfig` with the given `abandon_timeout` and otherwise
    /// minimal / safe values.
    fn test_pool_config(abandon_timeout: Duration) -> PoolConfig {
        PoolConfig {
            max_size: 4,
            min_idle: 0,
            idle_timeout: Duration::from_secs(300),
            request_timeout: Duration::from_secs(5),
            test_on_borrow: false,
            connection_request: vec![],
            is_async: false,
            configured_database_id: 0,
            abandon_timeout,
        }
    }

    /// Regression test for issue #6971.
    ///
    /// The abandon monitor iterates `pool.in_use` and checks `is_blocking`
    /// before deciding whether to evict a client.  This test inserts a client
    /// whose `borrowed_at` is already past the abandon timeout, sets
    /// `is_blocking = true`, and asserts the monitor does **not** evict it.
    ///
    /// On the buggy code path the flag was set via `try_lock`, which could fail
    /// under pool-mutex contention, causing the monitor to evict the client
    /// erroneously.  The fix stores the flag in `BLOCKING_FLAG_REGISTRY` as an
    /// `Arc<AtomicU32>` shared with `PooledClient.is_blocking`, so the binding
    /// can set it lock-free before spawn.
    #[test]
    #[serial_test::serial]
    fn abandon_monitor_skips_blocking_clients() {
        // ── 1. Runtime ─────────────────────────────────────────────────────────
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("tokio runtime");

        let abandon_timeout = Duration::from_millis(200);

        // ── 2. Pool setup ───────────────────────────────────────────────────────
        let pool_id = {
            let pool = ClientPool::new(test_pool_config(abandon_timeout)).expect("ClientPool::new");
            register_pool(pool)
        };
        let pool_arc = get_pool(pool_id).expect("pool registered");

        // ── 3. Insert a test client into the pool's in_use map ─────────────────
        //
        // We need a PooledClient in `pool.in_use` with:
        //   • borrowed_at = some time well in the past (past abandon_timeout)
        //   • is_blocking  = true
        //
        // Steps:
        //   a. add_client() → idle
        //   b. try_acquire() → in_use  (sets borrowed_at = now)
        //   c. register_pool_client() so the monitor-side unregister works
        //   d. Back-date borrowed_at so the monitor's age check triggers
        //   e. Set is_blocking = true so the monitor must skip the entry
        let client_id: u64;
        {
            let mut pool = pool_arc.lock();

            // (a) add a lazy test client (no TCP connection)
            let glide_client = crate::client::create_test_glide_client();
            let cid = pool.add_client(glide_client);
            client_id = cid;

            // (b) move from idle → in_use
            let acquired = pool.try_acquire();
            assert_eq!(
                acquired, client_id as i64,
                "try_acquire should return the only idle client"
            );

            // (c) register the pool→client mapping (normally done by JNI/FFI after try_acquire)
            register_pool_client(pool_id, client_id);

            // (d) back-date borrowed_at so the monitor's age check fires
            if let Some(entry) = pool.in_use.get_mut(&client_id) {
                entry.borrowed_at = Some(Instant::now() - abandon_timeout * 3);
            }
        } // pool mutex released

        // (e) Set is_blocking = true lock-free — simulates what a binding does
        //     right before spawning the blocking command.
        let flag = get_blocking_flag(client_id).expect("flag registered by add_client");
        flag.fetch_add(1, Ordering::Release);

        // ── 4. Start the abandon monitor ───────────────────────────────────────
        start_abandon_monitor(pool_id, rt.handle());

        // ── 5. Sleep 3× the scan interval so the monitor fires at least once ───
        // scan_interval = abandon_timeout / 2, so 3× scan_interval = 1.5× timeout.
        std::thread::sleep(abandon_timeout * 3);

        // ── 6. Assertions ──────────────────────────────────────────────────────
        {
            let pool = pool_arc.lock();
            assert!(
                pool.in_use.contains_key(&client_id),
                "Issue #6971 regression: abandon monitor evicted client {} even though \
                 is_blocking=true. The monitor must skip clients executing blocking commands.",
                client_id
            );
        }

        assert!(
            get_blocking_flag(client_id).is_some(),
            "Client {} was removed from BLOCKING_FLAG_REGISTRY while is_blocking=true",
            client_id
        );

        // ── 7. Cleanup ─────────────────────────────────────────────────────────
        flag.store(0, Ordering::Release);
        {
            let mut pool = pool_arc.lock();
            pool.in_use.remove(&client_id);
            pool.total_count -= 1;
        }
        unregister_blocking_flag(client_id);
        unregister_pool_client(client_id);
        unregister_pool(pool_id);
    }

    /// Companion test: the monitor **does** evict a client whose `borrowed_at`
    /// has passed the abandon timeout and whose `is_blocking` flag is `false`.
    ///
    /// This confirms the monitor is actually running and that the first test is
    /// meaningful — it cannot pass simply because the monitor never fires.
    #[test]
    #[serial_test::serial]
    fn abandon_monitor_evicts_non_blocking_abandoned_clients() {
        // ── 1. Runtime ─────────────────────────────────────────────────────────
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("tokio runtime");

        let abandon_timeout = Duration::from_millis(200);

        // ── 2. Pool setup ───────────────────────────────────────────────────────
        let pool_id = {
            let pool = ClientPool::new(test_pool_config(abandon_timeout)).expect("ClientPool::new");
            register_pool(pool)
        };
        let pool_arc = get_pool(pool_id).expect("pool registered");

        // ── 3. Insert a test client (is_blocking stays false) ──────────────────
        let client_id: u64;
        let glide_client = crate::client::create_test_glide_client();
        let mut borrower = glide_client.clone();
        {
            let mut pool = pool_arc.lock();
            let cid = pool.add_client(glide_client);
            client_id = cid;

            let acquired = pool.try_acquire();
            assert_eq!(acquired, client_id as i64);

            register_pool_client(pool_id, client_id);

            // Back-date borrowed_at past the abandon timeout
            if let Some(entry) = pool.in_use.get_mut(&client_id) {
                entry.borrowed_at = Some(Instant::now() - abandon_timeout * 3);
            }
        }
        // is_blocking remains false — the monitor should evict this client.

        // ── 4. Start the abandon monitor ───────────────────────────────────────
        start_abandon_monitor(pool_id, rt.handle());

        // ── 5. Sleep long enough for the monitor to fire ───────────────────────
        std::thread::sleep(abandon_timeout * 4);

        // ── 6. The client must have been evicted ───────────────────────────────
        {
            let pool = pool_arc.lock();
            assert!(
                !pool.in_use.contains_key(&client_id),
                "Abandon monitor should have evicted client {} (is_blocking=false, \
                 borrowed_at past timeout), but it is still in pool.in_use",
                client_id
            );
        }

        // The monitor also calls unregister_blocking_flag / unregister_pool_client,
        // so the registries should no longer contain this client.
        assert!(
            get_blocking_flag(client_id).is_none(),
            "Client {} should have been removed from BLOCKING_FLAG_REGISTRY by the monitor",
            client_id
        );
        let reclaimed = rt
            .block_on(borrower.send_command(&mut redis::cmd("PING"), None))
            .unwrap_err();
        assert_eq!(
            reclaimed.kind(),
            redis::ErrorKind::ClientClosed,
            "the borrower's handle must fail once its client is reclaimed"
        );

        // ── 7. Cleanup ─────────────────────────────────────────────────────────
        unregister_pool(pool_id);
    }

    /// A scope blocking on behalf of a borrowed client keeps the abandon monitor
    /// off that client until the scope command ends.
    #[test]
    #[serial_test::serial]
    fn abandon_monitor_skips_client_whose_scope_is_blocking() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("tokio runtime");
        let abandon_timeout = Duration::from_millis(200);
        let pool_id = register_pool(
            ClientPool::new(test_pool_config(abandon_timeout)).expect("ClientPool::new"),
        );
        let pool_arc = get_pool(pool_id).expect("pool registered");
        let client_id = {
            let mut pool = pool_arc.lock();
            let cid = pool.add_client(crate::client::create_test_glide_client());
            assert_eq!(pool.try_acquire(), cid as i64);
            register_pool_client(pool_id, cid);
            cid
        };
        let backdate = |pool_arc: &Arc<PoolMutex>| {
            let mut pool = pool_arc.lock();
            pool.in_use
                .get_mut(&client_id)
                .expect("borrowed")
                .borrowed_at = Some(Instant::now() - abandon_timeout * 3);
        };

        // A non-blocking scope command refreshes activity but leaves no mark.
        backdate(&pool_arc);
        assert!(track_scope_command_by_client(client_id, "GET", &[b"k".to_vec()]).is_none());
        let borrowed_at = pool_arc.lock().in_use.get(&client_id).unwrap().borrowed_at;
        assert!(borrowed_at.unwrap().elapsed() < abandon_timeout);

        backdate(&pool_arc);
        let guard =
            track_scope_command_by_client(client_id, "BLPOP", &[b"k".to_vec(), b"0".to_vec()])
                .expect("a blocking scope command marks its borrowed parent");
        backdate(&pool_arc);
        start_abandon_monitor(pool_id, rt.handle());
        std::thread::sleep(abandon_timeout * 4);
        assert!(
            pool_arc.lock().in_use.contains_key(&client_id),
            "the monitor reclaimed a client whose scope is still blocking"
        );

        drop(guard);
        let flag = get_blocking_flag(client_id).expect("still registered");
        assert_eq!(flag.load(Ordering::Acquire), 0, "the mark clears on drop");

        unregister_pool(pool_id);
    }

    /// Verifies that the `AtomicU32` blocking counter correctly handles concurrent
    /// blocking dispatches: the abandon monitor must not evict a client until the
    /// counter reaches zero, even after a partial decrement.
    #[test]
    #[serial_test::serial]
    fn abandon_monitor_respects_blocking_counter() {
        // ── 1. Runtime ─────────────────────────────────────────────────────────
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("tokio runtime");

        let abandon_timeout = Duration::from_millis(200);

        // ── 2. Pool setup ───────────────────────────────────────────────────────
        let pool_id = {
            let pool = ClientPool::new(test_pool_config(abandon_timeout)).expect("ClientPool::new");
            register_pool(pool)
        };
        let pool_arc = get_pool(pool_id).expect("pool registered");

        // ── 3. Insert a test client (backdated) ────────────────────────────────
        let client_id: u64;
        {
            let mut pool = pool_arc.lock();
            let glide_client = crate::client::create_test_glide_client();
            let cid = pool.add_client(glide_client);
            client_id = cid;

            let acquired = pool.try_acquire();
            assert_eq!(acquired, client_id as i64);

            register_pool_client(pool_id, client_id);

            // Back-date borrowed_at well past the abandon timeout
            if let Some(entry) = pool.in_use.get_mut(&client_id) {
                entry.borrowed_at = Some(Instant::now() - abandon_timeout * 3);
            }
        }

        // ── 4. Simulate two concurrent blocking dispatches ─────────────────────
        let arc = get_blocking_flag(client_id).expect("flag registered by add_client");
        arc.fetch_add(1, Ordering::Release); // command 1 starts
        arc.fetch_add(1, Ordering::Release); // command 2 starts

        // ── 5. Start monitor and wait — should NOT evict (counter = 2) ─────────
        start_abandon_monitor(pool_id, rt.handle());
        std::thread::sleep(abandon_timeout * 3);

        {
            let pool = pool_arc.lock();
            assert!(
                pool.in_use.contains_key(&client_id),
                "Abandon monitor must not evict client {} while blocking counter = 2",
                client_id
            );
        }

        // ── 6. Decrement once (command 1 completes) — still NOT evicted ─────────
        arc.fetch_sub(1, Ordering::Release); // counter now 1
        std::thread::sleep(abandon_timeout * 2);

        {
            let pool = pool_arc.lock();
            assert!(
                pool.in_use.contains_key(&client_id),
                "Abandon monitor must not evict client {} while blocking counter = 1",
                client_id
            );
        }

        // ── 7. Decrement to 0 (command 2 completes) — NOW evicted ───────────────
        arc.fetch_sub(1, Ordering::Release); // counter now 0
        std::thread::sleep(abandon_timeout * 4);

        {
            let pool = pool_arc.lock();
            assert!(
                !pool.in_use.contains_key(&client_id),
                "Abandon monitor should have evicted client {} once blocking counter = 0 \
                 and borrowed_at past timeout, but it is still in pool.in_use",
                client_id
            );
        }

        assert!(
            get_blocking_flag(client_id).is_none(),
            "Client {} should have been removed from BLOCKING_FLAG_REGISTRY after eviction",
            client_id
        );

        // ── 8. Cleanup ─────────────────────────────────────────────────────────
        unregister_pool(pool_id);
    }
}

/// Regression tests for #7168: every path that permanently drops a `PooledClient`
/// must report its id through `drain_discarded_ids()`, because that is the only
/// signal a binding gets to reclaim the adapter / handle it holds for that id.
#[cfg(test)]
mod client_pool_tests {
    use super::*;
    use std::net::TcpListener;

    fn test_pool_config(request_timeout: Duration) -> PoolConfig {
        PoolConfig {
            max_size: 4,
            min_idle: 0,
            idle_timeout: Duration::from_secs(300),
            request_timeout,
            test_on_borrow: false,
            connection_request: vec![],
            is_async: false,
            configured_database_id: 0,
            abandon_timeout: Duration::ZERO,
        }
    }

    /// A lazily-connecting client aimed at `port` on loopback. Nothing is sent
    /// until the first command, so the test controls what is (or is not)
    /// listening when `reset_connection_state` runs.
    async fn lazy_client_to(port: u16) -> GlideClient {
        let mut request = crate::client::ConnectionRequest::default();
        request.addresses.push(crate::client::NodeAddress {
            host: "127.0.0.1".into(),
            port,
            unix_socket_path: None,
        });
        request.lazy_connect = true;
        request.connection_timeout = Some(60_000);
        request.request_timeout = Some(60_000);
        request.connection_retry_strategy = None;
        GlideClient::new(request, None)
            .await
            .expect("lazy client construction does not connect")
    }

    /// Goes through acquire -> release rather than stopping at `add_client` so
    /// the entry has a `last_idle_at` set by `return_to_idle`, the field the
    /// eviction test back-dates.
    fn add_idle_client(pool: &mut ClientPool, client: GlideClient) -> u64 {
        let client_id = pool.add_client(client);
        assert_eq!(pool.try_acquire(), client_id as i64);
        let entry = pool.take_for_release(client_id).expect("in_use");
        pool.return_to_idle(entry);
        client_id
    }

    /// Pool code writes the client-to-pool map while holding the pool lock, so a
    /// refresh that waited for that lock with its map guard still held would
    /// deadlock against it.
    #[test]
    fn refresh_by_client_waits_for_the_pool_lock_without_holding_the_map() {
        let pool_id =
            register_pool(ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap());
        let pool_arc = get_pool(pool_id).unwrap();
        let stale = Instant::now() - Duration::from_secs(60);
        let client_id = {
            let mut pool = pool_arc.lock();
            let id = pool.add_client(crate::client::create_test_glide_client());
            assert_eq!(pool.try_acquire(), id as i64);
            pool.in_use.get_mut(&id).unwrap().borrowed_at = Some(stale);
            id
        };
        register_pool_client(pool_id, client_id);

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_pool = pool_arc.clone();
        let holder = std::thread::spawn(move || {
            let _guard = holder_pool.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();

        let refresher = std::thread::spawn(move || refresh_activity_by_client(client_id));
        std::thread::sleep(Duration::from_millis(100));

        let (removed_tx, removed_rx) = std::sync::mpsc::channel();
        let remover = std::thread::spawn(move || {
            unregister_pool_client(client_id);
            removed_tx.send(()).unwrap();
        });
        let removed = removed_rx.recv_timeout(Duration::from_secs(2));

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        refresher.join().unwrap();
        remover.join().unwrap();
        let refreshed = pool_arc.lock().in_use[&client_id].borrowed_at != Some(stale);
        drop(pool_arc);
        unregister_pool(pool_id);

        assert!(
            removed.is_ok(),
            "the map write waited for a refresh that was waiting for the pool lock"
        );
        assert!(
            refreshed,
            "the refresher read the map after the removal, so the test exercised nothing"
        );
    }

    /// A pool is not supported with RDMA, so a pool whose clients would request it
    /// must be refused before any client is created.
    #[cfg(feature = "proto")]
    #[test]
    fn new_rejects_a_request_with_rdma() {
        use protobuf::Message as _;
        let mut request = crate::connection_request::ConnectionRequest::new();
        request.rdma_config = Some(Default::default()).into();
        let mut config = test_pool_config(Duration::from_secs(5));
        config.connection_request = request.write_to_bytes().unwrap();

        match ClientPool::new(config) {
            Err(PoolError::InvalidConfig(message)) => assert!(
                message.starts_with("RDMA cannot be combined with connection pooling"),
                "{message}"
            ),
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("a pool with RDMA should be rejected"),
        }
    }

    #[cfg(feature = "proto")]
    #[test]
    fn new_accepts_a_request_without_rdma() {
        use protobuf::Message as _;
        let request = crate::connection_request::ConnectionRequest::new();
        let mut config = test_pool_config(Duration::from_secs(5));
        config.connection_request = request.write_to_bytes().unwrap();

        assert!(ClientPool::new(config).is_ok());
    }

    #[test]
    fn discard_client_reports_id_and_clears_registries() {
        let mut pool = ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap();
        let client_id = add_idle_client(&mut pool, crate::client::create_test_glide_client());
        let entry = pool.idle.pop_back().expect("client is idle");
        register_pool_client(1, client_id);
        assert!(get_blocking_flag(client_id).is_some());

        pool.discard_client(entry.client_id);

        assert_eq!(pool.total_count, 0);
        assert_eq!(pool.drain_discarded_ids(), vec![client_id]);
        assert!(get_blocking_flag(client_id).is_none());
        assert!(!is_pool_client(client_id));
    }

    /// A reserved slot has no client behind it, so releasing it must not hand
    /// bindings an id to reclaim.
    #[test]
    fn release_reservation_reports_nothing() {
        let mut pool = ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap();
        // Bindings reserve a slot with a bare increment before creating the client.
        pool.total_count += 1;

        pool.release_reservation();

        assert_eq!(pool.total_count, 0);
        assert!(pool.drain_discarded_ids().is_empty());
    }

    /// Idle-timeout eviction in `try_acquire` must report the evicted id; a
    /// binding's per-id adapter (FFI: a tokio runtime + connection) is
    /// otherwise held until destroy.
    #[test]
    fn idle_eviction_reports_discarded_id() {
        let mut pool = ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap();
        let client_id = add_idle_client(&mut pool, crate::client::create_test_glide_client());

        pool.idle.back_mut().expect("client is idle").last_idle_at =
            Instant::now() - pool.config.idle_timeout * 2;

        assert_eq!(
            pool.try_acquire(),
            -3,
            "the only idle client must be evicted"
        );
        assert_eq!(pool.total_count, 0);
        assert_eq!(
            pool.drain_discarded_ids(),
            vec![client_id],
            "evicted client id must be reported so bindings reclaim their side"
        );
        assert!(get_blocking_flag(client_id).is_none());
    }

    /// A client discarded after a failed reset in `release_client_async` must
    /// have its id reported (the case from #7168).
    #[test]
    fn reset_failure_reports_discarded_id() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();

        // Bind then drop: nothing listens on this port, so the lazy client's
        // first command (the reset's DISCARD) fails with a connect error.
        let dead_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        rt.block_on(async {
            let pool_arc = Arc::new(PoolMutex::new(
                ClientPool::new(test_pool_config(Duration::from_millis(500))).unwrap(),
            ));
            let client = lazy_client_to(dead_port).await;
            // Dirty, so the reset sends DISCARD to the dead port.
            client.set_multi_sent_for_test(true);
            let client_id = {
                let mut pool = pool_arc.lock();
                let id = pool.add_client(client);
                assert_eq!(pool.try_acquire(), id as i64);
                id
            };

            release_client_async(pool_arc.clone(), client_id).await;

            let mut pool = pool_arc.lock();
            assert_eq!(
                pool.idle_count(),
                0,
                "a client that failed reset must not be reused"
            );
            assert_eq!(pool.total_count, 0);
            assert_eq!(
                pool.drain_discarded_ids(),
                vec![client_id],
                "reset-failure discard must be reported so bindings reclaim their side"
            );
            assert!(get_blocking_flag(client_id).is_none());
        });
    }

    /// `LeakGuard`, run when `release_client_async` is cancelled mid-reset
    /// (pool destroy), must report the id along with freeing the slot.
    #[test]
    fn cancelled_release_reports_discarded_id() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();

        // A listener that accepts (kernel backlog) but never speaks: the reset's
        // connect succeeds and the handshake then waits, so the release future
        // is still pending when it is aborted.
        let blackhole = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = blackhole.local_addr().unwrap().port();

        rt.block_on(async {
            let pool_arc = Arc::new(PoolMutex::new(
                ClientPool::new(test_pool_config(Duration::from_secs(30))).unwrap(),
            ));
            let client = lazy_client_to(port).await;
            // Dirty, so the reset sends DISCARD and waits on the silent listener.
            client.set_multi_sent_for_test(true);
            let client_id = {
                let mut pool = pool_arc.lock();
                let id = pool.add_client(client);
                assert_eq!(pool.try_acquire(), id as i64);
                id
            };

            let release = tokio::spawn(release_client_async(pool_arc.clone(), client_id));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if pool_arc.lock().in_use.is_empty() {
                    break;
                }
                assert!(Instant::now() < deadline, "release never took the client");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!release.is_finished(), "reset must still be pending");

            release.abort();
            let _ = release.await;

            let mut pool = pool_arc.lock();
            assert_eq!(pool.total_count, 0);
            assert_eq!(
                pool.drain_discarded_ids(),
                vec![client_id],
                "LeakGuard discard must be reported so bindings reclaim their side"
            );
            assert!(get_blocking_flag(client_id).is_none());
        });
        drop(blackhole);
    }

    /// Release takes the client out of `in_use` before the reset runs, so the
    /// active count is exact when release returns; and a reset that never runs
    /// (dropped before its first poll) still gives the slot back.
    #[test]
    fn release_frees_the_slot_before_the_reset_runs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _enter = rt.enter();
        let pool_arc = Arc::new(PoolMutex::new(
            ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap(),
        ));
        let client_id = add_idle_client(
            &mut pool_arc.lock(),
            crate::client::create_test_glide_client(),
        );
        let lease = pool_arc.lock().try_acquire_lease() as u64;
        assert_eq!(pool_arc.lock().active_count(), 1);

        let release = release_lease(pool_arc.clone(), lease).expect("current lease");
        assert_eq!(
            pool_arc.lock().active_count(),
            0,
            "the client still counted as borrowed once release returned"
        );

        drop(release);
        let mut pool = pool_arc.lock();
        assert_eq!(pool.total_count, 0, "an unrun reset leaked the slot");
        assert_eq!(pool.drain_discarded_ids(), vec![client_id]);
    }

    /// Each borrow gets its own lease, and a lease ends with its borrow: a
    /// repeated release, arriving after the client was lent again, must leave
    /// the new borrow alone.
    #[test]
    fn stale_lease_cannot_release_the_next_borrow() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pool_arc = Arc::new(PoolMutex::new(
            ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap(),
        ));
        let client_id = add_idle_client(
            &mut pool_arc.lock(),
            crate::client::create_test_glide_client(),
        );

        let first = pool_arc.lock().try_acquire_lease() as u64;
        assert_eq!(pool_arc.lock().client_for_lease(first), Some(client_id));
        let release = release_lease(pool_arc.clone(), first).expect("current lease");
        assert!(
            pool_arc.lock().client_for_lease(first).is_none(),
            "the lease must end before the reset runs"
        );
        rt.block_on(release);
        let second = pool_arc.lock().try_acquire_lease() as u64;
        assert_ne!(first, second);

        assert!(release_lease(pool_arc.clone(), first).is_none());

        let pool = pool_arc.lock();
        assert!(pool.client_for_lease(first).is_none());
        assert!(
            pool.in_use.contains_key(&client_id),
            "the stale release took the new borrow"
        );
        assert_eq!(pool.client_for_lease(second), Some(client_id));
    }

    /// A discarded client is never lent again, so every clone of it, such as a
    /// borrower's handle, must fail rather than send on it.
    #[test]
    fn discard_fails_every_clone_without_sending() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dead_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        rt.block_on(async {
            let mut pool = ClientPool::new(test_pool_config(Duration::from_secs(5))).unwrap();
            let client = lazy_client_to(dead_port).await;
            let mut borrower = client.clone();
            let client_id = pool.add_client(client);
            let lease = pool.try_acquire_lease() as u64;

            let before = borrower
                .send_command(&mut redis::cmd("PING"), None)
                .await
                .unwrap_err();
            assert_ne!(before.kind(), redis::ErrorKind::ClientClosed);

            let entry = pool.remove_in_use(client_id).expect("borrowed");
            pool.discard_entry(entry);

            assert!(pool.client_for_lease(lease).is_none());
            let after = borrower
                .send_command(&mut redis::cmd("PING"), None)
                .await
                .unwrap_err();
            assert_eq!(after.kind(), redis::ErrorKind::ClientClosed);
            assert_eq!(
                crate::errors::error_type(&after),
                crate::errors::RequestErrorType::Closing
            );
            let pipeline = redis::pipe().cmd("PING").to_owned();
            let batch = borrower
                .send_pipeline(&pipeline, None, false, None, Default::default())
                .await
                .unwrap_err();
            assert_eq!(batch.kind(), redis::ErrorKind::ClientClosed);
            let auth = borrower
                .update_connection_password(Some("secret".into()), true)
                .await
                .unwrap_err();
            assert_eq!(auth.kind(), redis::ErrorKind::ClientClosed);
        });
    }
}

/// A forked child inherits the registries as the parent left them. A shard
/// lock held by one of the parent's other threads at fork time is never
/// released in the child, so the child must start with fresh registries.
#[cfg(all(test, unix))]
mod fork_tests {
    use super::*;
    use crate::fork_slot::assert_in_forked_child;
    use serial_test::serial;
    use std::sync::mpsc;
    use std::time::Duration;

    fn test_pool() -> ClientPool {
        ClientPool::new(PoolConfig {
            max_size: 2,
            min_idle: 0,
            idle_timeout: Duration::from_secs(300),
            request_timeout: Duration::from_secs(5),
            test_on_borrow: false,
            connection_request: vec![],
            is_async: false,
            configured_database_id: 0,
            abandon_timeout: Duration::ZERO,
        })
        .unwrap()
    }

    /// Hold the registry shard the next pool id lands in, across the fork.
    fn hold_next_pool_shard() -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let next_id = NEXT_POOL_ID.load(Ordering::Relaxed);
        let holder = std::thread::spawn(move || {
            let _shard = get_pool_registry().entry(next_id);
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();
        (release_tx, holder)
    }

    #[test]
    #[serial]
    fn child_registers_a_pool_while_the_parent_holds_a_registry_lock() {
        let (release, holder) = hold_next_pool_shard();
        assert_in_forked_child(|| {
            let id = register_pool(test_pool());
            get_pool(id).is_some()
        });
        release.send(()).unwrap();
        holder.join().unwrap();
    }
}
