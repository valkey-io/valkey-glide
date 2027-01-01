# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""
Client-instance pool for the synchronous GLIDE client.

Backed by the shared Rust pool in glide-core via FFI. The Rust pool owns
client lifecycle (creation, LIFO reuse, bounded size). This Python
class provides the acquire-with-timeout retry loop and maps client_id handles
to usable GlideClient wrappers for command dispatch.

Usage:
    from glide_sync import GlideClient, GlideClientConfiguration, NodeAddress
    from glide_sync.client_pool import ClientPool, PoolConfig

    config = GlideClientConfiguration([NodeAddress("localhost", 6379)])
    pool = ClientPool(config, PoolConfig(max_size=10, min_idle=2))

    # Borrow a client, use it, return it automatically
    with pool.borrow() as client:
        client.set("key", "value")
        result = client.get("key")

    pool.close()
"""

import functools
import os
import threading
import weakref
from dataclasses import dataclass
from typing import Optional

from glide_shared.config import BaseClientConfiguration, _is_async_callable
from glide_shared.connection_request import _create_sync_connection_request
from glide_shared.exceptions import ClosingError, ConfigurationError
from glide_shared.ffi_helpers import (
    _is_credential_provider_executing,
    create_credential_provider_callback,
    pool_exhausted_error,
)

from ._ffi_instance import _SYNC_FFI
from .glide_client import BaseClient, GlideClient


def _release_adapter_ref(lib, adapter_ptr, create_pid: int) -> None:
    """Give back a borrowed client's adapter reference (same fork guard as a direct client)."""
    if create_pid == os.getpid():
        lib.glide_pool_release_client_ref(adapter_ptr)


@dataclass
class PoolConfig:
    """Configuration for the client-instance pool."""

    max_size: int = 10
    """Maximum number of clients in the pool."""

    min_idle: int = 1
    """Minimum idle clients to pre-warm at creation."""

    idle_timeout_ms: int = 300_000
    """Evict idle clients after this duration (ms). Default: 5 minutes."""

    request_timeout_ms: int = 5_000
    """Request timeout for commands (ms)."""

    acquire_timeout_s: float = 5.0
    """Maximum time to wait when pool is exhausted (seconds).
    After a client create fails, the pool waits 100 ms, doubling up to 2 s
    while creates keep failing, before it tries another create. An acquire with a
    shorter timeout than that wait can time out before the pool tries again,
    even when the cause has cleared."""

    abandon_timeout_ms: int = 300_000
    """Maximum inactivity time for a borrowed client before the pool reclaims it (ms).
    The timer resets on every command sent. The abandon monitor skips clients
    executing blocking commands (BLPOP, XREAD BLOCK, etc.).
    Set to 0 to disable abandon detection. Default: 5 minutes."""


class ClientPool:
    """
    Client-instance pool backed by the Rust core.

    The Rust pool owns client lifecycle (creation, bounded size).
    This Python class provides:
    - acquire-with-timeout retry loop (exponential backoff)
    - One GlideClient wrapper per borrow, failing once that borrow ends
    - Zero-overhead borrow() context manager

    A custom credential provider must be a plain callable that returns
    credentials. Only ``async def`` providers are rejected at construction. A
    callable that returns an awaitable passes that check but fails on every
    fetch, so the pool then fails to create clients.
    """

    __slots__ = (
        "_ffi",
        "_lib",
        "_client_config",
        "_pool_config",
        "_closed",
        "_client_cache",
        "_conn_req_bytes",
        "_pool_id",
        "_cache_lock",
        "_create_pid",
        "_credential_owner",
        "__weakref__",  # the credential owner refers to the pool weakly
    )

    @classmethod
    def create(
        cls,
        client_config: BaseClientConfiguration,
        pool_config: Optional[PoolConfig] = None,
    ) -> "ClientPool":
        """Create a pool and validate connectivity with a probe client.

        Creates the pool infrastructure, then attempts to connect a single
        probe client using the same config. If the probe fails, the pool is
        destroyed and the actual connection error is propagated (not a timeout).

        Args:
            client_config: Client configuration (standalone or cluster).
            pool_config: Optional pool sizing/timeout configuration.

        Returns:
            A ready-to-use ClientPool instance.

        Raises:
            The same exception that GlideClient.create() would raise on
            connection failure.
        """
        pool = cls(client_config, pool_config)
        try:
            probe = GlideClient.create(client_config)
            probe.close()
        except Exception:
            pool.close()
            raise
        return pool

    def __init__(
        self,
        client_config: BaseClientConfiguration,
        pool_config: Optional[PoolConfig] = None,
    ):
        # A custom provider is shared by every pooled client. The sync client
        # cannot run an async provider.
        credentials = getattr(client_config, "credentials", None)
        iam_config = getattr(credentials, "iam_config", None)
        credential_provider = getattr(iam_config, "credential_provider", None)
        if credential_provider is not None and _is_async_callable(credential_provider):
            raise ConfigurationError(
                "The sync client pool does not support async credential providers; use the async client pool"
            )

        if client_config.address_resolver is not None:
            raise ValueError(
                "Pool clients cannot use a custom address resolver. "
                "Resolve addresses before configuring the pool."
            )

        # Reject pubsub subscriptions — pool state reset doesn't UNSUBSCRIBE
        if (
            hasattr(client_config, "pubsub_subscriptions")
            and client_config.pubsub_subscriptions
        ):
            raise ValueError(
                "Pool clients cannot have pubsub subscriptions configured. "
                "Use the main client's pubsub API for subscriptions."
            )

        # TODO: support RDMA in pools.
        if getattr(client_config, "rdma", None) is not None:
            raise ValueError(
                "Pool clients cannot have RDMA configured. "
                "Use a client outside a pool for RDMA transfers."
            )

        self._ffi = _SYNC_FFI.ffi
        self._lib = _SYNC_FFI.lib
        self._client_config = client_config
        self._pool_config = pool_config or PoolConfig()
        self._closed = False
        self._client_cache: dict = {}
        # Lock for _client_cache under free-threading (concurrent get_or_create_client)
        self._cache_lock = threading.Lock()

        # Serialize the connection request protobuf. Route through the shared
        # helper so pooled clients honour lib_name / client_info_tag exactly
        # like direct GlideClient.create() clients do.
        conn_req = _create_sync_connection_request(client_config)
        self._conn_req_bytes = conn_req.SerializeToString()

        # Create the Rust pool via FFI (SyncClient type)
        client_type = self._ffi.new("ClientType*")
        client_type._type = 1  # Sync = 1 (from ClientTypeEnum)
        # The owner is held strongly here and closed after glide_pool_destroy,
        # so no pooled client can call a closed provider.
        credential_callback, self._credential_owner = (
            create_credential_provider_callback(
                self._ffi,
                credential_provider,
                allow_async=False,
                provider_owner=self,
            )
        )
        try:
            # With a NULL provider this is glide_pool_create.
            pool_id = self._lib.glide_pool_create_with_credential_provider(
                self._pool_config.max_size,
                self._pool_config.min_idle,
                self._pool_config.idle_timeout_ms,
                self._pool_config.request_timeout_ms,
                self._pool_config.abandon_timeout_ms,
                self._conn_req_bytes,
                len(self._conn_req_bytes),
                client_type,
                credential_callback,
                self._credential_owner.callback_id if self._credential_owner else 0,
            )
        except BaseException:
            self._close_credential_owner()
            raise

        if pool_id < 0:
            self._close_credential_owner()
        if pool_id == -1:
            raise ValueError("Invalid pool configuration")
        if pool_id < 0:
            raise RuntimeError(f"Failed to create pool (error code: {pool_id})")

        self._pool_id = pool_id
        self._create_pid = os.getpid()

    def _close_credential_owner(self) -> None:
        owner = self._credential_owner
        self._credential_owner = None
        if owner is not None:
            owner.close()

    def _check_same_process(self) -> None:
        if self._create_pid != os.getpid():
            raise ClosingError(
                "Cannot use a pool created before fork(). "
                "Create a new pool in the child process."
            )

    @property
    def pool_id(self) -> int:
        return self._pool_id

    @property
    def is_closed(self) -> bool:
        return self._closed

    def acquire(self, timeout: Optional[float] = None) -> int:
        """
        Acquire a client_id from the Rust pool.

        Blocks in Rust using a condvar until a client is available or timeout.
        Single FFI call — no polling loop.

        Returns:
            The borrow's lease id, for borrow-scoped calls and release(). Each
            borrow gets a new one, even of the same connection.

        Raises:
            TimeoutError: If no client available within timeout. When the
                credential provider raised on its last call, that exception
                is the cause, unless the pool already has all its clients and
                either every one is borrowed or no provider call is running.
            RuntimeError: If pool is closed or invalid.
            ClosingError: If the pool was created before a fork().
        """
        self._check_same_process()
        if self._closed:
            raise RuntimeError("Pool is closed")

        timeout = (
            timeout if timeout is not None else self._pool_config.acquire_timeout_s
        )
        timeout_ms = int(timeout * 1000)

        client_id = self._lib.glide_pool_acquire_blocking(self._pool_id, timeout_ms)

        if client_id >= 0:
            return client_id
        if client_id == -2:
            raise RuntimeError("Invalid pool_id — pool was destroyed")

        owner = self._credential_owner
        cause = owner.last_error if owner is not None else None
        if cause is not None:
            raise pool_exhausted_error(timeout, self, owner, cause)
        raise TimeoutError(
            f"Pool exhausted: could not acquire client within {timeout}s"
        )

    def _release_borrow(self, client_id: int) -> None:
        if self._create_pid == os.getpid():
            self.release(client_id)

    def release(self, client_id: int) -> None:
        """Release a borrow back to the pool by its lease id.

        Its client raises ClosingError from then on. Releasing a borrow that
        has already ended does nothing.
        """
        self._check_same_process()
        with self._cache_lock:
            client = self._client_cache.pop(client_id, None)
            if client is not None:
                with client._client_lock:
                    client._is_closed = True
            self._lib.glide_pool_release(self._pool_id, client_id)

    def borrow(self, timeout: Optional[float] = None):
        """
        Returns a context manager that acquires a client from the Rust pool.

        The returned client dispatches commands through the native ClientAdapter
        managed by the Rust pool. On exit, the client is released back to the pool.

        Usage:
            with pool.borrow() as client:
                client.set("key", "value")
                result = client.get("key")
        """
        return _BorrowContext(self, timeout)

    def _get_or_create_client(self, client_id: int) -> BaseClient:
        """
        Get the client of a current borrow, by its lease id.

        Each borrow gets its own thin wrapper around the Rust-managed
        ClientAdapter, so a released borrow's client cannot reach the next one.
        """
        cached = self._client_cache.get(client_id)
        if cached is not None:
            return cached

        with self._cache_lock:
            # Double-check after acquiring lock
            cached = self._client_cache.get(client_id)
            if cached is not None:
                return cached

            adapter_ptr = self._lib.glide_pool_lease_client(
                self._pool_id, client_id, self._ffi.NULL
            )
            if adapter_ptr == 0:
                raise ClosingError("Pooled client was returned to the pool")

            # Create a GlideClient shell pointing to the pooled adapter.
            cast_ptr = self._ffi.cast("void*", adapter_ptr)

            client = GlideClient.__new__(GlideClient)  # type: ignore[type-abstract]
            # The borrow holds its own adapter reference; give it back once the
            # client is gone, so a call racing a release never sees a freed adapter.
            finalizer = weakref.finalize(
                client, _release_adapter_ref, self._lib, adapter_ptr, os.getpid()
            )
            # typeshed gives finalize empty __slots__; atexit is settable at runtime.
            finalizer.atexit = False  # type: ignore[misc]
            # close() on a borrowed client ends the borrow rather than closing
            # the connection the pool lends on.
            client._pool_release = functools.partial(self._release_borrow, client_id)
            client._ffi = self._ffi
            client._lib = self._lib
            client._config = self._client_config
            client._is_closed = False
            client._pubsub_queue = []
            client._pubsub_lock = threading.Lock()
            client._pubsub_condition = threading.Condition(client._pubsub_lock)
            client._pubsub_callback_ref = None
            client._client_lock = threading.Lock()
            client._core_client = cast_ptr
            client._conn_req_bytes = self._conn_req_bytes

            self._client_cache[client_id] = client
            return client

    def metrics(self) -> dict:
        """Get pool metrics: idle, active, total counts.

        Zeros when the pool was destroyed.
        """
        m = self._lib.glide_pool_metrics(self._pool_id)
        return {"idle": m.idle, "active": m.active, "total": m.total}

    @property
    def idle_count(self) -> int:
        return self.metrics()["idle"]

    @property
    def active_count(self) -> int:
        return self.metrics()["active"]

    @property
    def total_count(self) -> int:
        return self.metrics()["total"]

    def close(self) -> None:
        """Destroy the pool. All idle clients are closed."""
        if _is_credential_provider_executing(self):
            raise RuntimeError(
                "Cannot close a pool from its own credential provider callback"
            )
        if not self._closed:
            self._closed = True
            with self._cache_lock:
                for client in self._client_cache.values():
                    with client._client_lock:
                        client._is_closed = True
                self._client_cache.clear()
            self._lib.glide_pool_destroy(self._pool_id)
            # Pool threads may call the provider until destroy returns.
            self._close_credential_owner()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()

    def __del__(self):
        # Do NOT call close() from __del__. The FFI glide_pool_destroy call
        # can race with active pubsub callbacks from the Rust side, causing
        # segfaults. Users must call close() explicitly or use context manager.
        pass


class _BorrowContext:
    """Fast context manager for pool borrow/release (avoids generator overhead)."""

    __slots__ = ("_pool", "_timeout", "_client_id")

    def __init__(self, pool: ClientPool, timeout):
        self._pool = pool
        self._timeout = timeout
        self._client_id = -1

    def __enter__(self):
        self._client_id = self._pool.acquire(self._timeout)
        return self._pool._get_or_create_client(self._client_id)

    def __exit__(self, *_):
        # In a forked child the parent owns the borrow; don't mask the user's error.
        if self._pool._create_pid == os.getpid():
            self._pool.release(self._client_id)
        return False
