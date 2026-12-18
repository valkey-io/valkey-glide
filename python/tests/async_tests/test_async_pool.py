# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""
Integration tests for Client-Instance Pooling (Python async).
Mirrors sync test_sync_pool.py and Java ClientPoolIntegrationTest for
cross-language parity.

Parameterized over cluster_mode (True/False) to ensure both standalone and
cluster deployments behave identically.
"""

import asyncio
import gc
import itertools
import multiprocessing
import os
import queue
import threading
import uuid
import weakref

import anyio
import pytest
from glide import (
    AllNodes,
    AsyncClientPool,
    AwsCredentials,
    GlideClient,
    GlideClientConfiguration,
    GlideClusterClient,
    GlideClusterClientConfiguration,
    IamAuthConfig,
    NodeAddress,
    PoolConfig,
    ServerCredentials,
    ServiceType,
)
from glide import client_pool as client_pool_module
from glide_shared._glide_ffi import _GlideFFI
from glide_shared.exceptions import ClosingError, ConfigurationError

from tests.constants import (
    IAM_TEST_CLUSTER_NAME,
    IAM_TEST_REGION_US_EAST_1,
    IAM_USERNAME,
)
from tests.utils.utils import check_if_server_version_lt, create_client_config
from tests.utils.utils import get_standalone_address as _get_standalone_address
from tests.utils.utils import require_cluster_addresses, wait_for

pytestmark = pytest.mark.asyncio


# ─── Helpers ──────────────────────────────────────────────────────────────────


def _get_pool_client_config(cluster_mode: bool):
    """Build a client configuration for standalone or cluster mode."""
    if cluster_mode:
        return GlideClusterClientConfiguration(
            addresses=require_cluster_addresses(),
            request_timeout=5000,
        )
    else:
        return GlideClientConfiguration(
            addresses=[_get_standalone_address()],
            request_timeout=5000,
        )


def _get_lib_name_config(cluster_mode: bool, lib_name, client_info_tag, client_name):
    """Build a client configuration carrying lib_name / client_info_tag."""
    kwargs = dict(request_timeout=5000, client_name=client_name)
    if lib_name is not None:
        kwargs["lib_name"] = lib_name
    if client_info_tag is not None:
        kwargs["client_info_tag"] = client_info_tag
    if cluster_mode:
        return GlideClusterClientConfiguration(
            addresses=require_cluster_addresses(), **kwargs
        )
    return GlideClientConfiguration(addresses=[_get_standalone_address()], **kwargs)


def _make_key(cluster_mode: bool, prefix: str) -> str:
    """Generate a key with hash tag for cluster mode to avoid cross-slot issues."""
    uid = uuid.uuid4().hex[:8]
    if cluster_mode:
        return f"{{pool-test}}-{prefix}-{uid}"
    return f"{prefix}-{uid}"


async def _wait_for_pool_ready(pool, min_idle=1, timeout_s=30):
    """Poll until pool has at least min_idle clients ready."""
    deadline = asyncio.get_event_loop().time() + timeout_s
    idle = pool.idle_count
    while idle < min_idle and asyncio.get_event_loop().time() < deadline:
        await asyncio.sleep(0.05)
        idle = pool.idle_count
    assert idle >= min_idle, (
        f"Pool did not reach {min_idle} idle clients within {timeout_s}s "
        f"(idle={idle}, total={pool.total_count})"
    )


def _pooled_id(pool, lease_id: int) -> int:
    """The pooled client a current borrow uses; its lease id changes per borrow."""
    out = pool._ffi.new("uint64_t *")
    ref = pool._lib.glide_pool_lease_client(pool.pool_id, lease_id, out)
    assert ref != 0, "the borrow is current"
    pool._lib.glide_pool_release_client_ref(ref)
    return out[0]


async def test_borrow_finalizer_can_run_while_cffi_is_locked(monkeypatch):
    glide_ffi = _GlideFFI()
    released = []

    class LeaseLibrary:
        def glide_pool_lease_client(self, _pool_id, _lease_id, pooled_id):
            pooled_id[0] = 42
            return 1

        @property
        def glide_pool_release_client_ref(self):
            # Exercise CFFI's real lookup without freeing a fake native pointer.
            getattr(glide_ffi.lib, "glide_pool_release_client_ref")
            return released.append

    monkeypatch.setattr(client_pool_module, "_bind_to_running_loop", lambda _: None)
    monkeypatch.setattr(
        client_pool_module, "_client_registry", weakref.WeakValueDictionary()
    )
    pool = object.__new__(AsyncClientPool)
    pool._ffi = glide_ffi.ffi
    pool._lib = LeaseLibrary()
    pool._client_cache = {}
    pool._cache_lock = threading.Lock()
    pool._pool_id = 1
    pool._is_cluster = False
    pool._client_config = GlideClientConfiguration(addresses=[NodeAddress("127.0.0.1")])
    pool._callback_ids = itertools.count()
    pool._conn_req_bytes = b""
    client = pool._get_or_create_client(1)
    pool._client_cache.clear()

    def collect_while_locked():
        nonlocal client
        with glide_ffi.ffi._lock:
            del client
            gc.collect()

    collector = threading.Thread(target=collect_while_locked, daemon=True)
    collector.start()
    collector.join(5)
    assert not collector.is_alive(), "the borrow finalizer waited on its CFFI lock"
    assert released == [1]


class TestAsyncClientPool:
    """Async pool lifecycle tests."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_create_and_metrics(self, cluster_mode):
        """Create pool, acquire client, execute commands, release, close."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        await _wait_for_pool_ready(pool, 1)

        try:
            assert pool.idle_count >= 1

            async with pool.borrow() as client:
                key = _make_key(cluster_mode, "metrics")
                await client.set(key, "hello")
                val = await client.get(key)
                assert val == b"hello"
                await client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_borrow_and_commands(self, cluster_mode):
        """Borrow client from pool, execute commands, auto-release."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        await _wait_for_pool_ready(pool, 1)

        try:
            async with pool.borrow() as client:
                key = _make_key(cluster_mode, "borrow")
                await client.set(key, "world")
                val = await client.get(key)
                assert val == b"world"
                await client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_reuse(self, cluster_mode):
        """LIFO: same pooled client returned after release, under a new lease."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        await _wait_for_pool_ready(pool, 1)

        try:
            id1 = await pool.acquire()
            conn1 = _pooled_id(pool, id1)
            pool.release(id1)
            await asyncio.sleep(0.05)

            id2 = await pool.acquire()
            conn2 = _pooled_id(pool, id2)
            pool.release(id2)

            assert conn1 == conn2
            assert id1 != id2
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_metrics(self, cluster_mode):
        """Metrics reflect pool state."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=2))
        await _wait_for_pool_ready(pool, 1)

        try:
            assert pool.idle_count >= 1
            assert pool.total_count >= 1
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_timeout_on_exhaustion(self, cluster_mode):
        """Timeout when pool is exhausted."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=1, min_idle=1))
        await _wait_for_pool_ready(pool, 1)

        try:
            # Acquire the only client
            client_id = await pool.acquire()

            # Second acquire should timeout
            with pytest.raises(TimeoutError):
                await pool.acquire(timeout=0.5)

            pool.release(client_id)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_acquire_timeout_zero_fails_immediately(self, cluster_mode):
        """acquire(timeout=0) must fail immediately on an exhausted pool.

        A falsy-check (`timeout or default`) would replace 0 with the pool's
        acquire_timeout_s and block for that long instead.
        """
        import time

        config = _get_pool_client_config(cluster_mode)
        # A long default makes the difference between "0" and "fell back to the default" obvious.
        pool = await AsyncClientPool.create(
            config, PoolConfig(max_size=1, min_idle=1, acquire_timeout_s=30.0)
        )
        await _wait_for_pool_ready(pool, 1)

        try:
            client_id = await pool.acquire()

            start = time.monotonic()
            with pytest.raises(TimeoutError):
                await pool.acquire(timeout=0)
            assert time.monotonic() - start < 5.0

            pool.release(client_id)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_concurrent_access(self, cluster_mode):
        """Multiple tasks borrow/release concurrently."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=4, min_idle=4))
        await _wait_for_pool_ready(pool, 1)

        try:
            errors = []

            async def worker(task_idx):
                try:
                    async with pool.borrow() as client:
                        key = _make_key(cluster_mode, f"concurrent-{task_idx}")
                        await client.set(key, f"task-{task_idx}")
                        val = await client.get(key)
                        assert val == f"task-{task_idx}".encode()
                        await client.delete([key])
                except Exception as e:
                    errors.append(e)

            tasks = [asyncio.create_task(worker(i)) for i in range(8)]
            await asyncio.gather(*tasks)

            assert not errors, f"Worker errors: {errors}"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_close_rejects_acquire(self, cluster_mode):
        """Closed pool rejects acquire."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=2, min_idle=1))
        await _wait_for_pool_ready(pool, 1)

        pool.close()

        with pytest.raises(RuntimeError, match="closed"):
            await pool.acquire()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_publish_concurrent(self, cluster_mode):
        """Multiple tasks publishing through pooled clients concurrently."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(
            config, PoolConfig(max_size=4, min_idle=4, acquire_timeout_s=15.0)
        )
        await _wait_for_pool_ready(pool, 1)

        try:
            channel = f"pool-pub-{uuid.uuid4().hex[:8]}"
            errors = []

            async def publisher(task_id):
                for i in range(5):
                    try:
                        async with pool.borrow() as client:
                            await client.custom_command(
                                ["PUBLISH", channel, f"msg-{task_id}-{i}"]
                            )
                    except Exception as e:
                        errors.append(f"Task {task_id} msg {i}: {e}")

            tasks = [asyncio.create_task(publisher(t)) for t in range(4)]
            await asyncio.gather(*tasks)
            assert not errors, f"Publish errors: {errors}"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_blocking_cmd_isolation(self, cluster_mode):
        """BLPOP on one client doesn't stall GET/SET on another."""
        if cluster_mode:
            return  # BLPOP with timeout is standalone-only for this test
        config = _get_pool_client_config(False)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=2, min_idle=2))
        await _wait_for_pool_ready(pool, 2)

        try:
            key = _make_key(False, "blocking")

            # Client 1: BLPOP with long timeout (will be unblocked by LPUSH)
            async def blocking():
                async with pool.borrow() as client:
                    return await client.custom_command(["BLPOP", key, "30"])

            blocking_task = asyncio.create_task(blocking())
            await asyncio.sleep(0.05)

            # Client 2: GET/SET should complete immediately
            import time

            start = time.monotonic()
            async with pool.borrow() as client:
                k = _make_key(False, "nonblocking")
                await client.set(k, "fast")
                val = await client.get(k)
                await client.delete([k])
                # Unblock the BLPOP by pushing to its key
                await client.custom_command(["LPUSH", key, "unblock"])
            elapsed = time.monotonic() - start

            assert val == b"fast"
            assert (
                elapsed < 1.0
            ), f"Non-blocking ops took {elapsed:.2f}s (should be <1s)"

            result = await blocking_task
            assert result is not None  # BLPOP got the pushed value
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    async def test_scope_on_pool_borrowed_client(self, cluster_mode):
        """Scoped connection works on a pool-borrowed client (not just direct clients)."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        try:
            key = _make_key(cluster_mode, "scope-on-pool")
            async with pool.borrow() as client:
                await client.set(key, "0")

                # Open a scope on the pool-borrowed client
                async with await client.scoped_connection() as scope:
                    await scope.watch(key)
                    val = await scope.get(key)
                    await scope.multi()
                    await scope.set(key, str(int(val) + 1))
                    result = await scope.exec()
                    assert result is not None  # No conflict

                assert await client.get(key) == b"1"
                await client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    async def test_scope_stops_executing_after_pool_close(self, cluster_mode):
        """A scope must not outlive the pool its client was borrowed from.

        Closing the pool has to invalidate outstanding scopes before it returns;
        otherwise the scope keeps reading and mutating keyspace on a connection
        whose owner is gone.
        """
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        key = _make_key(cluster_mode, "scope-after-pool-close")
        scope = None
        try:
            async with pool.borrow() as client:
                scope = await client.scoped_connection()

                # Prove the scope works first, so a later failure cannot be a
                # false positive.
                await scope.set(key, "before")
                assert await scope.get(key) == "before"
                await client.delete([key])

                # Tear the pool down with the scope still outstanding and the
                # client still borrowed — how #6889 was reported.
                pool.close()

                # No polling: invalidation happens before glide_pool_destroy
                # returns, so the very next command must fail. A write, so a
                # regression is the actual harm — mutating keyspace through a
                # scope whose owner is gone.
                with pytest.raises(RuntimeError, match="invalid scope"):
                    await scope.set(key, "after")
        finally:
            if scope is not None and not scope.is_released:
                await scope.close()
            pool.close()
            # This test builds its own pool, so no fixture FLUSHALL runs. If the
            # scope got one write in before invalidation, drop the key.
            cleanup = await GlideClient.create(config)
            try:
                await cleanup.delete([key])
            finally:
                await cleanup.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    async def test_pool_abandon_detection(self, cluster_mode):
        """Watchdog reclaims abandoned clients after abandon_timeout expires."""
        config = _get_pool_client_config(cluster_mode)
        # Create pool with 2-second abandon timeout for fast test
        pool = await AsyncClientPool.create(
            config,
            PoolConfig(max_size=1, min_idle=1, abandon_timeout_ms=2000),
        )
        await _wait_for_pool_ready(pool, 1)

        try:
            # Acquire the only client — do NOT release it
            abandoned_id = await pool.acquire()
            assert pool.active_count == 1
            assert pool.idle_count == 0

            # Wait for the abandon monitor to reclaim it (scan interval = timeout/2 = 1s,
            # so it should be reclaimed within ~3 seconds)
            deadline = asyncio.get_event_loop().time() + 5
            while pool.active_count > 0 and asyncio.get_event_loop().time() < deadline:
                await asyncio.sleep(0.2)

            # The abandon monitor discards the abandoned client (safety: prevents
            # stale release from corrupting another borrower's connection)
            assert pool.active_count == 0, (
                f"Expected abandon monitor to discard abandoned client within 5s. "
                f"idle={pool.idle_count}, active={pool.active_count}"
            )

            # Verify the pool can still serve new requests (creates a fresh client)
            new_client_id = await pool.acquire(timeout=5)
            assert new_client_id is not None

            # The abandoned lease ended with the discard; the new one is current.
            assert (
                pool._lib.glide_pool_lease_client(
                    pool.pool_id, abandoned_id, pool._ffi.NULL
                )
                == 0
            )
            assert _pooled_id(pool, new_client_id) > 0
            pool.release(new_client_id)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_stale_release_leaves_the_next_borrow_alone(self, cluster_mode):
        """Releasing an ended borrow again, after its connection was lent on,
        must not free the new borrow."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=1, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        try:
            first = await pool.acquire()
            pool.release(first)
            second = await pool.acquire()
            client = pool._get_or_create_client(second)

            pool.release(first)

            with pytest.raises(TimeoutError):
                await pool.acquire(timeout=0.5)
            assert await client.ping() == b"PONG"
            pool.release(second)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_close_on_borrowed_client_ends_only_the_borrow(self, cluster_mode):
        """close() on a borrowed client returns it to the pool; it must not
        close or free the connection the next borrower gets."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=1, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        try:
            async with pool.borrow() as client:
                await client.close()
                with pytest.raises(ClosingError):
                    await client.ping()
            # Run the wrapper's finalizer now, so an extra adapter release
            # would free the connection before the next borrow uses it.
            del client
            gc.collect()
            for _ in range(3):
                async with pool.borrow() as client:
                    assert await client.ping() == b"PONG"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_released_client_raises_closing_error(self, cluster_mode):
        """A client kept past its borrow fails instead of using the connection's
        next borrow."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=1, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        try:
            async with pool.borrow() as client:
                kept = client
            lease = await pool.acquire()
            with pytest.raises(ClosingError):
                await kept.custom_command(["CLIENT", "SETNAME", "stale-writer"])
            pool.release(lease)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    async def test_abandon_reclaim_fences_the_borrower(self, cluster_mode):
        """A reclaimed borrow's client fails, and its connection closes, so the
        pool's counts match the server."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(
            config, PoolConfig(max_size=1, min_idle=1, abandon_timeout_ms=300)
        )
        await _wait_for_pool_ready(pool, 1)
        observer = await GlideClient.create(config)
        try:
            lease = await pool.acquire()
            client = pool._get_or_create_client(lease)
            connection = await client.custom_command(["CLIENT", "ID"])

            async def _reclaimed():
                return pool.total_count == 0

            await wait_for(
                _reclaimed, "the abandon monitor never reclaimed the borrow", 5
            )
            with pytest.raises(ClosingError):
                await client.ping()

            async def _connection_closed():
                return not await observer.custom_command(
                    ["CLIENT", "LIST", "ID", str(connection)]
                )

            await wait_for(
                _connection_closed, "the reclaimed connection is still open", 5
            )
            pool.release(lease)
        finally:
            await observer.close()
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    async def test_pool_abandon_skips_client_whose_scope_is_blocking(
        self, cluster_mode
    ):
        """A scope blocking on behalf of a borrowed client keeps the abandon
        monitor from reclaiming that client."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(
            config,
            PoolConfig(max_size=1, min_idle=1, abandon_timeout_ms=2000),
        )
        await _wait_for_pool_ready(pool, 1)
        key = _make_key(cluster_mode, "scope-blocking-abandon")
        try:
            async with pool.borrow() as client:
                async with await client.scoped_connection() as scope:
                    blpop = asyncio.create_task(
                        scope.execute_command("BLPOP", key, "4")
                    )
                    await asyncio.sleep(3.5)
                    assert (
                        pool.active_count == 1
                    ), "the blocked scope's parent was reclaimed"
                    assert await blpop is None
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    async def test_pool_abandon_detection_disabled(self, cluster_mode):
        """Setting abandon_timeout_ms=0 disables the abandon monitor."""
        config = _get_pool_client_config(cluster_mode)
        pool = await AsyncClientPool.create(
            config,
            PoolConfig(max_size=1, min_idle=1, abandon_timeout_ms=0),
        )
        await _wait_for_pool_ready(pool, 1)

        try:
            # Acquire and hold without releasing
            client_id = await pool.acquire()
            assert pool.active_count == 1

            # Wait 3 seconds — no monitor should reclaim it
            await asyncio.sleep(3)
            assert pool.idle_count == 0, "Client should NOT be reclaimed when disabled"
            assert pool.active_count == 1

            # Manually release
            pool.release(client_id)
            # Wait for async state reset to complete
            await asyncio.sleep(0.5)
            assert pool.idle_count == 1
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_ordinary_client_survives_pool_borrow_release(self, cluster_mode):
        """Ordinary and pooled async clients draw pipe ids from one sequence, so
        a pooled client cannot displace an ordinary one in the pipe registry.
        ``fail_after`` turns a regression into a failure instead of a hang.
        """
        from glide._ffi_instance import _ASYNC_FFI
        from glide.glide_client import _client_registry

        ReaderClass = GlideClusterClient if cluster_mode else GlideClient

        # A shared-sequence id falls strictly between these two samples; a local
        # counter does not, however many clients this process already created.
        seq_before = _ASYNC_FFI.lib.glide_allocate_client_id()
        reader = await ReaderClass.create(_get_pool_client_config(cluster_mode))
        try:
            seq_after = _ASYNC_FFI.lib.glide_allocate_client_id()
            assert seq_before < reader._pipe_client_id < seq_after

            pool = await AsyncClientPool.create(
                _get_pool_client_config(cluster_mode),
                PoolConfig(max_size=1, min_idle=1),
            )
            try:
                await _wait_for_pool_ready(pool, 1)

                key = _make_key(cluster_mode, "survives")

                async def reader_roundtrip():
                    await reader.set(key, "seeded")
                    assert await reader.get(key) == b"seeded"

                assert _client_registry[reader._pipe_client_id] is reader
                with anyio.fail_after(10):
                    await reader_roundtrip()

                async with pool.borrow():
                    pass
                assert _client_registry[reader._pipe_client_id] is reader
                with anyio.fail_after(10):
                    await reader_roundtrip()
            finally:
                pool.close()
        finally:
            await reader.close()


def _has_client_info_field(client_info: str, field: str, expected: str) -> bool:
    """Return True if a whitespace-delimited ``field=expected`` token is present."""
    return f"{field}={expected}" in client_info.split()


class TestAsyncPoolLibName:
    """Pooled clients must report the same lib-name as direct clients.

    Mirrors Java's ClientPoolIntegrationTest lib-name coverage: default,
    user-configured lib_name, client_info_tag only, and the two combined.
    Requires a Valkey server >= 7.2.0 (CLIENT SETINFO / lib-name reporting).
    """

    async def _assert_pooled_lib_name(
        self, cluster_mode, lib_name, client_info_tag, expected_lib_name
    ):
        client_name = f"pool-lib-name-{uuid.uuid4().hex[:8]}"
        config = _get_lib_name_config(
            cluster_mode, lib_name, client_info_tag, client_name
        )
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        try:
            async with pool.borrow() as client:
                if await check_if_server_version_lt(client, "7.2.0"):
                    pytest.skip("lib-name reporting requires Valkey >= 7.2.0")

                if cluster_mode:
                    await self._assert_cluster_pool_lib_name(
                        client_name, expected_lib_name
                    )
                else:
                    client_info = await client.custom_command(["CLIENT", "INFO"])
                    info_str = (
                        client_info.decode()
                        if isinstance(client_info, (bytes, bytearray))
                        else str(client_info)
                    )
                    assert _has_client_info_field(
                        info_str, "lib-name", expected_lib_name
                    ), (
                        f"Expected pooled client lib-name={expected_lib_name}, "
                        f"but CLIENT INFO returned: {info_str}"
                    )
        finally:
            pool.close()

    async def _assert_cluster_pool_lib_name(self, client_name, expected_lib_name):
        """Inspect CLIENT LIST across all nodes for the pooled connection."""
        observer = await GlideClusterClient.create(
            GlideClusterClientConfiguration(
                addresses=require_cluster_addresses(), request_timeout=5000
            )
        )
        try:
            responses = await observer.custom_command(
                ["CLIENT", "LIST"], route=AllNodes()
            )
            values = (
                list(responses.values()) if isinstance(responses, dict) else [responses]
            )
            pooled_connections = 0
            for value in values:
                text = (
                    value.decode()
                    if isinstance(value, (bytes, bytearray))
                    else str(value)
                )
                for line in text.splitlines():
                    if not _has_client_info_field(line, "name", client_name):
                        continue
                    pooled_connections += 1
                    assert _has_client_info_field(
                        line, "lib-name", expected_lib_name
                    ), (
                        f"Expected pooled connection to report "
                        f"lib-name={expected_lib_name}, but CLIENT LIST returned: {line}"
                    )
            assert (
                pooled_connections > 0
            ), "Expected at least one pooled cluster connection in CLIENT LIST"
        finally:
            await observer.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pooled_client_reports_default_lib_name(self, cluster_mode):
        await self._assert_pooled_lib_name(cluster_mode, None, None, "GlidePy")

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pooled_client_reports_configured_lib_name(self, cluster_mode):
        await self._assert_pooled_lib_name(
            cluster_mode, "custom-client", None, "custom-client"
        )

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pooled_client_reports_client_info_tag(self, cluster_mode):
        await self._assert_pooled_lib_name(
            cluster_mode, None, "framework:1.2", "GlidePy(framework:1.2)"
        )

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pooled_client_reports_combined_library_metadata(self, cluster_mode):
        await self._assert_pooled_lib_name(
            cluster_mode,
            "custom-client",
            "framework:1.2",
            "custom-client(framework:1.2)",
        )


class TestPoolPubsubRejection:
    """Pool creation should reject configs with pubsub subscriptions."""

    async def test_pool_rejects_pubsub_config(self):
        """Pool creation with pubsub subscriptions raises ValueError."""
        config = GlideClientConfiguration(
            addresses=[NodeAddress()],
            request_timeout=5000,
            pubsub_subscriptions=GlideClientConfiguration.PubSubSubscriptions(
                callback=None,
                context=None,
                channels_and_patterns={
                    GlideClientConfiguration.PubSubChannelModes.Exact: {"test-channel"}
                },
            ),
        )
        with pytest.raises(ValueError, match="pubsub"):
            AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))

    async def test_pool_rejects_cluster_pubsub_config(self):
        """Pool creation with cluster pubsub subscriptions raises ValueError."""
        config = GlideClusterClientConfiguration(
            addresses=require_cluster_addresses(),
            request_timeout=5000,
            pubsub_subscriptions=GlideClusterClientConfiguration.PubSubSubscriptions(
                callback=None,
                context=None,
                channels_and_patterns={
                    GlideClusterClientConfiguration.PubSubChannelModes.Exact: {
                        "test-channel"
                    }
                },
            ),
        )
        with pytest.raises(ValueError, match="pubsub"):
            AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))


class _CountingProvider:
    """A thread-safe credential provider (sync or async) that counts its calls."""

    def __init__(self, delay_s: float = 0.0):
        self.calls = 0
        self._delay_s = delay_s
        self._lock = threading.Lock()

    def _count(self):
        with self._lock:
            self.calls += 1
        return AwsCredentials("test_access_key", "test_secret_key")

    def sync(self):
        creds = self._count()
        if self._delay_s:
            import time

            time.sleep(self._delay_s)
        return creds

    async def asynchronous(self):
        creds = self._count()
        if self._delay_s:
            await asyncio.sleep(self._delay_s)
        return creds


def _failing_provider():
    raise RuntimeError("credentials unavailable")


class _RefreshProvider(_CountingProvider):
    """Healthy for the first `healthy_calls` calls (startup), then fails or stalls.

    `refresh_started` is set when the first call past `healthy_calls` begins.
    """

    def __init__(self, healthy_calls: int, fail: bool, delay_s: float = 0.0):
        super().__init__(delay_s=0.0)
        self._healthy_calls = healthy_calls
        self._fail = fail
        self._refresh_delay_s = delay_s
        self.refresh_started = threading.Event()
        self.failures = 0

    def _refresh_step(self):
        """Count the call; True when it is a refresh that must wait, raises on failure."""
        creds = self._count()
        if self.calls <= self._healthy_calls:
            return creds, False
        self.refresh_started.set()
        if self._fail:
            with self._lock:
                self.failures += 1
            raise RuntimeError("credentials unavailable on refresh")
        return creds, True

    def sync(self):
        import time

        creds, wait = self._refresh_step()
        if wait:
            time.sleep(self._refresh_delay_s)
        return creds

    async def asynchronous(self):
        creds, wait = self._refresh_step()
        if wait:
            await asyncio.sleep(self._refresh_delay_s)
        return creds


async def _wait_for_calls_to_settle(
    provider, quiet_s: float = 1.0, timeout_s: float = 15.0
):
    """Wait until the provider has not been called for `quiet_s` seconds."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout_s
    last = provider.calls
    last_change = loop.time()
    while loop.time() < deadline:
        await asyncio.sleep(0.1)
        if provider.calls != last:
            last = provider.calls
            last_change = loop.time()
        elif loop.time() - last_change >= quiet_s:
            return
    raise AssertionError("provider calls did not settle")


def _iam_pool_config(request, cluster_mode: bool, provider, refresh_s: int = 5):
    """A pool config with IAM auth and a custom provider, against the TLS fixtures."""
    tls_cluster = getattr(
        pytest, "valkey_tls_cluster" if cluster_mode else "standalone_tls_cluster", None
    )
    if tls_cluster is None:
        pytest.skip("IAM tests require a TLS server; none provisioned")
    return create_client_config(
        request=request,
        cluster_mode=cluster_mode,
        credentials=ServerCredentials(
            username=IAM_USERNAME,
            iam_config=IamAuthConfig(
                cluster_name=IAM_TEST_CLUSTER_NAME,
                service=ServiceType.ELASTICACHE,
                region=IAM_TEST_REGION_US_EAST_1,
                refresh_interval_seconds=refresh_s,
                credential_provider=provider,
            ),
        ),
        request_timeout=5000,
        valkey_cluster=tls_cluster,
        use_tls=True,
        tls_insecure=True,
    )


@pytest.mark.parametrize("provider_kind", ["sync", "asynchronous"])
class TestAsyncPoolCredentialProvider:
    """Custom IAM credential providers in async pools (sync and async providers)."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_accepts_custom_credential_provider(
        self, request, cluster_mode, provider_kind
    ):
        """Warmup calls the provider for each pooled client and commands work."""
        provider = _CountingProvider()
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind)
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=3, min_idle=2))
        try:
            await _wait_for_pool_ready(pool, 2)
            assert provider.calls >= 2
            key = _make_key(cluster_mode, "iam-provider")
            async with pool.borrow() as client:
                await client.set(key, "v")
                assert await client.get(key) == b"v"
                await client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_create_with_provider(
        self, request, cluster_mode, provider_kind
    ):
        """AsyncClientPool.create (with its probe client) works with a provider."""
        provider = _CountingProvider()
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind)
        )
        pool = await AsyncClientPool.create(config, PoolConfig(max_size=2, min_idle=1))
        try:
            async with pool.borrow() as client:
                assert await client.ping() is not None
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_refreshes_credentials_for_pooled_clients(
        self, request, cluster_mode, provider_kind
    ):
        provider = _CountingProvider()
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind), refresh_s=1
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))
        try:
            await _wait_for_pool_ready(pool, 1)
            before = provider.calls

            async def _refreshed():
                return provider.calls > before

            await wait_for(_refreshed, "credential provider was not refreshed", 10)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_concurrent_borrows_with_a_shared_provider(
        self, request, cluster_mode, provider_kind
    ):
        """Many tasks borrow while pooled clients refresh through one provider."""
        provider = _CountingProvider()
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind), refresh_s=1
        )
        pool = AsyncClientPool(
            config, PoolConfig(max_size=4, min_idle=4, acquire_timeout_s=15.0)
        )

        async def work():
            for _ in range(20):
                async with pool.borrow() as client:
                    await client.ping()

        try:
            await _wait_for_pool_ready(pool, 4)
            with anyio.fail_after(60):
                await asyncio.gather(*(work() for _ in range(8)))
            assert provider.calls >= 4
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_scoped_connection_works_with_a_provider(
        self, request, cluster_mode, provider_kind
    ):
        provider = _CountingProvider()
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind)
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))
        try:
            await _wait_for_pool_ready(pool, 1)
            key = _make_key(cluster_mode, "iam-scope")
            async with pool.borrow() as client:
                async with await client.scoped_connection(routing_key=key) as scope:
                    await scope.set(key, "s")
                    assert await scope.get(key) in (b"s", "s")
                await client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_close_closes_the_owner_and_stops_provider_calls(
        self, request, cluster_mode, provider_kind
    ):
        from glide_shared import ffi_helpers

        provider = _CountingProvider()
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind), refresh_s=1
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))
        await _wait_for_pool_ready(pool, 1)
        owner = pool._credential_owner
        callback_id = owner.callback_id
        assert ffi_helpers._credential_provider_owners.get(callback_id) is owner
        pool.close()
        assert pool._credential_owner is None
        assert not owner.is_open()
        assert ffi_helpers._credential_provider_owners.get(callback_id) is None
        calls = provider.calls
        await asyncio.sleep(2.5)
        assert provider.calls == calls

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_two_pools_use_their_own_providers(
        self, request, cluster_mode, provider_kind
    ):
        first, second = _CountingProvider(), _CountingProvider()
        pool_a = AsyncClientPool(
            _iam_pool_config(
                request, cluster_mode, getattr(first, provider_kind), refresh_s=1
            ),
            PoolConfig(max_size=2, min_idle=1),
        )
        pool_b = AsyncClientPool(
            _iam_pool_config(
                request, cluster_mode, getattr(second, provider_kind), refresh_s=1
            ),
            PoolConfig(max_size=2, min_idle=1),
        )
        try:
            await _wait_for_pool_ready(pool_a, 1)
            await _wait_for_pool_ready(pool_b, 1)
            assert first.calls >= 1 and second.calls >= 1
            pool_a.close()
            first_calls, second_calls = first.calls, second.calls

            async def _second_refreshed():
                return second.calls > second_calls

            await wait_for(_second_refreshed, "second provider not refreshed", 10)
            assert first.calls == first_calls
        finally:
            pool_a.close()
            pool_b.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_close_while_warmup_is_in_flight(
        self, request, cluster_mode, provider_kind
    ):
        """Closing on the loop thread while warmup calls a slow provider must not hang."""
        provider = _CountingProvider(delay_s=0.5)
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind)
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=4, min_idle=3))
        with anyio.fail_after(15):
            pool.close()
        # Let the warmup threads finish against the closed owner, then check that
        # none of them seated a client in the destroyed pool.
        await _wait_for_calls_to_settle(provider, quiet_s=1.0)
        assert pool.is_closed
        assert pool.metrics() == {"idle": 0, "active": 0, "total": 0}

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_provider_failing_on_refresh_keeps_the_pool_usable(
        self, request, cluster_mode, provider_kind
    ):
        """A provider that works at startup and raises on refresh does not break the pool."""
        provider = _RefreshProvider(healthy_calls=1, fail=True)
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind), refresh_s=1
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))
        try:
            await _wait_for_pool_ready(pool, 1)

            async def refresh_failed():
                return provider.failures > 0

            await wait_for(
                refresh_failed, "the refresh never called the failing provider"
            )
            assert not pool.is_closed
            async with pool.borrow() as client:
                assert await client.ping() is not None
        finally:
            pool.close()
        assert pool.metrics()["total"] == 0

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_close_during_a_slow_refresh_does_not_hang(
        self, request, cluster_mode, provider_kind
    ):
        """Closing while a refresh is inside the provider returns and leaves no clients."""
        from glide_shared import ffi_helpers

        provider = _RefreshProvider(healthy_calls=1, fail=False, delay_s=3.0)
        config = _iam_pool_config(
            request, cluster_mode, getattr(provider, provider_kind), refresh_s=1
        )
        pool = AsyncClientPool(config, PoolConfig(max_size=2, min_idle=1))
        callback_id = pool._credential_owner.callback_id
        await _wait_for_pool_ready(pool, 1)
        while not provider.refresh_started.is_set():
            await asyncio.sleep(0.05)
        # close() blocks the loop thread, so an async provider mid-refresh cannot
        # finish until it returns. The pool must still come back within its deadline.
        with anyio.fail_after(15):
            pool.close()
        assert ffi_helpers._credential_provider_owners.get(callback_id) is None
        assert pool.metrics() == {"idle": 0, "active": 0, "total": 0}
        await _wait_for_calls_to_settle(provider, quiet_s=4.0, timeout_s=20)


class TestAsyncPoolCredentialProviderErrors:
    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_pool_create_fails_with_the_provider_error(
        self, request, cluster_mode
    ):
        """A failing provider fails AsyncClientPool.create with a credential error."""
        config = _iam_pool_config(request, cluster_mode, _failing_provider)
        with pytest.raises(ClosingError, match="credential|Credential|callback"):
            await AsyncClientPool.create(config, PoolConfig(max_size=2, min_idle=1))

    async def test_async_provider_without_a_running_loop_is_rejected(self):
        from glide.client_pool import _provider_runtime

        async def provider():
            return AwsCredentials("a", "b")

        # Runs on a worker thread, which has no running loop.
        with pytest.raises(ConfigurationError, match="running event loop"):
            await asyncio.to_thread(_provider_runtime, provider)


@pytest.mark.anyio
class TestPoolErrorHandling:
    """Negative tests — pool creation surfaces connectivity errors."""

    @pytest.mark.requires_tcp
    async def test_pool_bad_address_create_fails(self, request):
        """Pool with unreachable address: create should raise immediately."""
        from glide_shared.config import GlideClientConfiguration, NodeAddress

        config = GlideClientConfiguration(
            addresses=[NodeAddress("192.0.2.1", 1)],  # RFC 5737 TEST-NET
            request_timeout=2000,
        )
        with pytest.raises(Exception):
            await AsyncClientPool.create(config, PoolConfig(max_size=1, min_idle=1))


# ─── Fork safety ──────────────────────────────────────────────────────────────


def _run_in_forked_child(child, timeout_s: float = 30.0) -> None:
    """Run the coroutine function `child` on a fresh loop in a forked child.

    Fails unless it returns normally. A hung child is killed.
    """
    ctx = multiprocessing.get_context("fork")
    errors = ctx.Queue()

    def _target():
        try:
            asyncio.run(child())
        except BaseException as e:  # noqa: BLE001
            errors.put(f"{type(e).__name__}: {e}")
            # The queue's feeder thread must flush before the hard exit.
            errors.close()
            errors.join_thread()
            os._exit(1)

    process = ctx.Process(target=_target)
    process.start()
    process.join(timeout_s)
    if process.is_alive():
        process.kill()
        process.join()
        pytest.fail("forked child hung")
    detail = ""
    if process.exitcode:
        try:
            detail = errors.get(timeout=1)
        except queue.Empty:
            detail = "(child exited without a diagnostic)"
    assert process.exitcode == 0, f"forked child failed: {detail}"


@pytest.mark.parametrize("cluster_mode", [True, False])
class TestAsyncPoolFork:
    async def test_new_pool_in_child_after_parent_used_pool(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        pool_config = PoolConfig(max_size=2, min_idle=1)
        pool = await AsyncClientPool.create(config, pool_config)
        try:
            async with pool.borrow(timeout=5) as client:
                await client.get("fork-pool")

            async def child():
                child_pool = await AsyncClientPool.create(config, pool_config)
                try:
                    for _ in range(5):
                        async with child_pool.borrow(timeout=5) as client:
                            await client.get("fork-pool")
                finally:
                    child_pool.close()

            _run_in_forked_child(child)
        finally:
            pool.close()

    async def test_inherited_pool_raises_in_child(self, cluster_mode):
        pool = await AsyncClientPool.create(
            _get_pool_client_config(cluster_mode), PoolConfig(max_size=2, min_idle=1)
        )
        try:

            async def child():
                with pytest.raises(ClosingError, match="before fork"):
                    await pool.acquire(timeout=1)
                with pytest.raises(ClosingError, match="before fork"):
                    pool.release(1)

            _run_in_forked_child(child)
        finally:
            pool.close()

    async def test_borrow_exit_in_child_does_not_mask_the_error(self, cluster_mode):
        pool = await AsyncClientPool.create(
            _get_pool_client_config(cluster_mode), PoolConfig(max_size=2, min_idle=1)
        )
        try:
            borrow = pool.borrow(timeout=5)
            await borrow.__aenter__()

            async def child():
                suppressed = await borrow.__aexit__(
                    ValueError, ValueError("user error"), None
                )
                assert suppressed is False

            _run_in_forked_child(child)
            await borrow.__aexit__(None, None, None)
        finally:
            pool.close()

    async def test_scope_on_inherited_client_raises_in_child(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        client_class = GlideClusterClient if cluster_mode else GlideClient
        client = await client_class.create(config)
        try:

            async def child():
                with pytest.raises(ClosingError, match="before fork"):
                    await client.scoped_connection(timeout=5, routing_key="fork-scope")

            _run_in_forked_child(child)
        finally:
            await client.close()

    async def test_scope_in_child_after_parent_used_scope(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        client_class = GlideClusterClient if cluster_mode else GlideClient
        client = await client_class.create(config)
        try:
            async with await client.scoped_connection(
                timeout=5, routing_key="fork-scope"
            ) as scope:
                await scope.get("fork-scope")

            async def child():
                child_client = await client_class.create(config)
                try:
                    async with await child_client.scoped_connection(
                        timeout=5, routing_key="fork-scope"
                    ) as scope:
                        await scope.get("fork-scope")
                finally:
                    await child_client.close()

            _run_in_forked_child(child)
        finally:
            await client.close()

    async def test_inherited_open_scope_fails_in_child(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        client_class = GlideClusterClient if cluster_mode else GlideClient
        client = await client_class.create(config)
        try:
            async with await client.scoped_connection(
                timeout=5, routing_key="fork-scope"
            ) as scope:

                async def child():
                    with pytest.raises(RuntimeError, match="invalid scope"):
                        await scope.get("fork-scope")

                _run_in_forked_child(child, timeout_s=10)
        finally:
            await client.close()
