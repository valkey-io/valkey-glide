# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""
Integration tests for Client-Instance Pooling (Python sync client).
Requires a Valkey server (uses test infrastructure endpoints).

Parameterized over cluster_mode (True/False) to ensure both standalone and
cluster deployments behave identically.
"""

import gc
import os
import signal
import threading
import time
import traceback
import uuid

import pytest
from glide_shared._glide_ffi import _GlideFFI
from glide_shared.config import (
    AwsCredentials,
    GlideClientConfiguration,
    GlideClusterClientConfiguration,
    IamAuthConfig,
    NodeAddress,
    RdmaConfiguration,
    RdmaProvider,
    ServerCredentials,
    ServiceType,
)
from glide_shared.exceptions import ClosingError, ConfigurationError
from glide_shared.routes import AllNodes
from glide_sync.client_pool import ClientPool, PoolConfig
from glide_sync.glide_client import GlideClient, GlideClusterClient

from tests.constants import (
    IAM_TEST_CLUSTER_NAME,
    IAM_TEST_REGION_US_EAST_1,
    IAM_USERNAME,
)
from tests.utils.utils import (
    create_sync_client_config,
)
from tests.utils.utils import get_standalone_address as _get_standalone_address
from tests.utils.utils import (
    require_cluster_addresses,
    sync_check_if_server_version_lt,
    sync_wait_for,
)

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


def _wait_for_pool_ready(pool, min_idle=1, timeout_s=30):
    """Poll until pool has at least min_idle clients ready."""
    deadline = time.monotonic() + timeout_s
    while pool.metrics().get("idle", 0) < min_idle and time.monotonic() < deadline:
        time.sleep(0.05)


def _pooled_id(pool, lease_id: int) -> int:
    """The pooled client a current borrow uses; its lease id changes per borrow."""
    out = pool._ffi.new("uint64_t *")
    ref = pool._lib.glide_pool_lease_client(pool.pool_id, lease_id, out)
    assert ref != 0, "the borrow is current"
    pool._lib.glide_pool_release_client_ref(ref)
    return out[0]


def test_borrow_finalizer_can_run_while_cffi_is_locked():
    glide_ffi = _GlideFFI()
    released = []

    class LeaseLibrary:
        def glide_pool_lease_client(self, _pool_id, _lease_id, _client_id):
            return 1

        @property
        def glide_pool_release_client_ref(self):
            # Exercise CFFI's real lookup without freeing a fake native pointer.
            getattr(glide_ffi.lib, "glide_pool_release_client_ref")
            return released.append

    pool = object.__new__(ClientPool)
    pool._ffi = glide_ffi.ffi
    pool._lib = LeaseLibrary()
    pool._client_cache = {}
    pool._cache_lock = threading.Lock()
    pool._pool_id = 1
    pool._create_pid = os.getpid()
    pool._client_config = GlideClientConfiguration(addresses=[NodeAddress("127.0.0.1")])
    pool._conn_req_bytes = b""
    client = pool._get_or_create_client(2)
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


class TestClientPool:
    """Tests for the ClientPool class backed by glide-core::pool via FFI."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_create_and_metrics(self, cluster_mode):
        """Pool creates successfully and reports metrics."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(
            config, PoolConfig(max_size=5, min_idle=1, acquire_timeout_s=10.0)
        )
        _wait_for_pool_ready(pool, 1)

        try:
            metrics = pool.metrics()
            assert metrics["idle"] >= 1, f"Expected at least 1 idle, got {metrics}"
            assert metrics["total"] >= 1, f"Expected total >= 1, got {metrics}"
            assert not pool.is_closed
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_borrow_and_commands(self, cluster_mode):
        """Borrow a client, run commands, auto-release."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(
            config, PoolConfig(max_size=5, min_idle=1, acquire_timeout_s=10.0)
        )
        _wait_for_pool_ready(pool, 1)

        try:
            key = _make_key(cluster_mode, "borrow")
            with pool.borrow() as client:
                client.set(key, "hello")
                result = client.get(key)
                assert result == b"hello" or result == "hello"
                client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_reuse(self, cluster_mode):
        """LIFO reuse: same pooled client returned after release, under a new lease."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(
            config, PoolConfig(max_size=5, min_idle=1, acquire_timeout_s=10.0)
        )
        _wait_for_pool_ready(pool, 1)

        try:
            id1 = pool.acquire()
            conn1 = _pooled_id(pool, id1)
            pool.release(id1)
            time.sleep(0.05)
            id2 = pool.acquire()
            conn2 = _pooled_id(pool, id2)
            pool.release(id2)
            assert conn1 == conn2, f"Expected LIFO reuse: {conn1} != {conn2}"
            assert id1 != id2, "each borrow gets its own lease"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_stale_release_leaves_the_next_borrow_alone(self, cluster_mode):
        """Releasing an ended borrow again, after its connection was lent on,
        must not free the new borrow."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(config, PoolConfig(max_size=1, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        try:
            first = pool.acquire()
            pool.release(first)
            second = pool.acquire()
            client = pool._get_or_create_client(second)

            pool.release(first)

            with pytest.raises(TimeoutError):
                pool.acquire(timeout=0.5)
            assert client.ping() == b"PONG"
            pool.release(second)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_close_on_borrowed_client_ends_only_the_borrow(self, cluster_mode):
        """close() on a borrowed client returns it to the pool; it must not
        close or free the connection the next borrower gets."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(config, PoolConfig(max_size=1, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        try:
            with pool.borrow() as client:
                client.close()
                with pytest.raises(ClosingError):
                    client.ping()
            # Run the wrapper's finalizer now, so an extra adapter release
            # would free the connection before the next borrow uses it.
            del client
            gc.collect()
            for _ in range(3):
                with pool.borrow() as client:
                    assert client.ping() == b"PONG"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_released_client_raises_closing_error(self, cluster_mode):
        """A client kept past its borrow fails instead of using the connection's
        next borrow."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(config, PoolConfig(max_size=1, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        try:
            with pool.borrow() as client:
                kept = client
            lease = pool.acquire()
            with pytest.raises(ClosingError):
                kept.custom_command(["CLIENT", "SETNAME", "stale-writer"])
            pool.release(lease)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_abandon_reclaim_fences_the_borrower(self, cluster_mode):
        """A reclaimed borrow's client fails, also after the pool frees the
        connection's adapter (once a use-after-free)."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(
            config, PoolConfig(max_size=1, min_idle=1, abandon_timeout_ms=300)
        )
        _wait_for_pool_ready(pool, 1)
        try:
            lease = pool.acquire()
            client = pool._get_or_create_client(lease)
            deadline = time.monotonic() + 5
            while pool.total_count > 0 and time.monotonic() < deadline:
                time.sleep(0.1)
            assert pool.total_count == 0, "the abandon monitor reclaimed the borrow"

            with pytest.raises(ClosingError):
                client.ping()
            # The next acquire drains the discard and frees the pool's adapter reference.
            pool.release(pool.acquire())
            with pytest.raises(ClosingError):
                client.ping()
            pool.release(lease)
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_close_rejects_acquire(self, cluster_mode):
        """Closed pool raises on acquire."""
        config = _get_pool_client_config(cluster_mode)
        p = ClientPool.create(config, PoolConfig(max_size=2, min_idle=0))
        p.close()
        with pytest.raises(RuntimeError, match="closed"):
            p.acquire()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_concurrent_access(self, cluster_mode):
        """Multiple threads can borrow and use clients concurrently."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool(
            config, PoolConfig(max_size=5, min_idle=1, acquire_timeout_s=10.0)
        )
        _wait_for_pool_ready(pool, 1)

        try:
            num_threads = 4
            results = [None] * num_threads
            errors = []

            def worker(idx):
                try:
                    with pool.borrow() as client:
                        key = _make_key(cluster_mode, f"concurrent-{idx}")
                        client.set(key, f"thread-{idx}")
                        val = client.get(key)
                        assert val == f"thread-{idx}".encode() or val == f"thread-{idx}"
                        client.delete([key])
                        results[idx] = True
                except Exception as e:
                    errors.append((idx, e))
                    results[idx] = False

            threads = [
                threading.Thread(target=worker, args=(i,)) for i in range(num_threads)
            ]
            for t in threads:
                t.start()
            for t in threads:
                t.join(timeout=30)

            assert not errors, f"Thread errors: {errors}"
            assert all(results), f"Not all threads succeeded: {results}"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_timeout_on_exhaustion(self, cluster_mode):
        """Pool raises TimeoutError when exhausted within timeout."""
        config = _get_pool_client_config(cluster_mode)
        p = ClientPool.create(
            config, PoolConfig(max_size=1, min_idle=1, acquire_timeout_s=1.0)
        )
        _wait_for_pool_ready(p, 1)

        try:
            # Acquire the only client
            client_id = p.acquire()

            # Second acquire should time out
            with pytest.raises(TimeoutError):
                p.acquire(timeout=0.5)

            p.release(client_id)
        finally:
            p.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_sync_pool_acquire_timeout_zero_fails_immediately(self, cluster_mode):
        """acquire(timeout=0) must fail immediately on an exhausted pool.

        A falsy-check (`timeout or default`) would replace 0 with the pool's
        acquire_timeout_s and block for that long instead.
        """
        config = _get_pool_client_config(cluster_mode)
        # A long default makes the difference between "0" and "fell back to the default" obvious.
        p = ClientPool.create(
            config, PoolConfig(max_size=1, min_idle=1, acquire_timeout_s=30.0)
        )
        _wait_for_pool_ready(p, 1)

        try:
            client_id = p.acquire()

            start = time.monotonic()
            with pytest.raises(TimeoutError):
                p.acquire(timeout=0)
            assert time.monotonic() - start < 5.0

            p.release(client_id)
        finally:
            p.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_publish_concurrent(self, cluster_mode):
        """Multiple threads publishing through pooled clients concurrently."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool.create(
            config, PoolConfig(max_size=4, min_idle=4, acquire_timeout_s=15.0)
        )
        _wait_for_pool_ready(pool, 1)

        try:
            channel = f"pool-pub-{uuid.uuid4().hex[:8]}"
            errors = []

            def publisher(thread_id):
                for i in range(5):
                    try:
                        with pool.borrow() as client:
                            client.custom_command(
                                ["PUBLISH", channel, f"msg-{thread_id}-{i}"]
                            )
                    except Exception as e:
                        errors.append(f"Thread {thread_id} msg {i}: {e}")

            threads = [threading.Thread(target=publisher, args=(t,)) for t in range(4)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(timeout=30)

            assert not errors, f"Publish errors: {errors}"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_blocking_cmd_isolation(self, cluster_mode):
        """BLPOP on one client doesn't stall GET/SET on another."""
        if cluster_mode:
            return  # BLPOP test is standalone only
        config = _get_pool_client_config(False)
        pool = ClientPool.create(
            config, PoolConfig(max_size=2, min_idle=2, acquire_timeout_s=10.0)
        )
        _wait_for_pool_ready(pool, 2)

        try:
            key = _make_key(False, "blocking")
            result_holder = [None]
            elapsed_holder = [0.0]

            def blocking_worker():
                with pool.borrow() as client:
                    result_holder[0] = client.custom_command(["BLPOP", key, "30"])

            def fast_worker():
                start = time.monotonic()
                with pool.borrow() as client:
                    k = _make_key(False, "nonblocking")
                    client.set(k, "fast")
                    val = client.get(k)
                    client.delete([k])
                    assert val == b"fast" or val == "fast"
                    # Unblock the BLPOP by pushing to its key
                    client.custom_command(["LPUSH", key, "unblock"])
                elapsed_holder[0] = time.monotonic() - start

            t_blocking = threading.Thread(target=blocking_worker)
            t_fast = threading.Thread(target=fast_worker)
            t_blocking.start()
            time.sleep(0.05)  # let BLPOP start
            t_fast.start()
            t_fast.join(timeout=5)
            t_blocking.join(timeout=5)

            assert (
                elapsed_holder[0] < 1.0
            ), f"Fast ops took {elapsed_holder[0]:.2f}s (should be <1s)"
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_scope_on_pool_borrowed_client(self, cluster_mode):
        """Scoped connection works on a pool-borrowed client (not just direct clients)."""
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        try:
            key = _make_key(cluster_mode, "scope-on-pool")
            with pool.borrow() as client:
                client.set(key, "0")

                # Open a scope on the pool-borrowed client
                with client.scoped_connection() as scope:
                    scope.watch(key)
                    val = scope.get(key)
                    scope.multi()
                    scope.set(key, str(int(val) + 1))
                    result = scope.exec()
                    assert result is not None  # No conflict

                assert client.get(key) == b"1"
                client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_scope_stops_executing_after_pool_close(self, cluster_mode):
        """A scope must not outlive the pool its client was borrowed from.

        Closing the pool has to invalidate outstanding scopes before it returns;
        otherwise the scope keeps reading and mutating keyspace on a connection
        whose owner is gone.
        """
        config = _get_pool_client_config(cluster_mode)
        pool = ClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        key = _make_key(cluster_mode, "scope-after-pool-close")
        scope = None
        try:
            with pool.borrow() as client:
                scope = client.scoped_connection()

                # Prove the scope works first, so a later failure cannot be a
                # false positive.
                scope.set(key, "before")
                assert scope.get(key) == "before"
                client.delete([key])

                # Tear the pool down with the scope still outstanding and the
                # client still borrowed — how #6889 was reported.
                pool.close()

                # No polling: invalidation happens before glide_pool_destroy
                # returns, so the very next command must fail. A write, so a
                # regression is the actual harm — mutating keyspace through a
                # scope whose owner is gone.
                with pytest.raises(RuntimeError, match="invalid scope"):
                    scope.set(key, "after")
        finally:
            if scope is not None and not scope.is_released:
                scope.close()
            pool.close()
            # This test builds its own pool, so no fixture FLUSHALL runs. If the
            # scope got one write in before invalidation, drop the key.
            cleanup = GlideClient.create(config)
            try:
                cleanup.delete([key])
            finally:
                cleanup.close()


def _has_client_info_field(client_info: str, field: str, expected: str) -> bool:
    """Return True if a whitespace-delimited ``field=expected`` token is present."""
    return f"{field}={expected}" in client_info.split()


class TestSyncPoolLibName:
    """Pooled clients must report the same lib-name as direct clients.

    Mirrors Java's ClientPoolIntegrationTest lib-name coverage: default,
    user-configured lib_name, client_info_tag only, and the two combined.
    Requires a Valkey server >= 7.2.0 (CLIENT SETINFO / lib-name reporting).
    """

    def _assert_pooled_lib_name(
        self, cluster_mode, lib_name, client_info_tag, expected_lib_name
    ):
        client_name = f"pool-lib-name-{uuid.uuid4().hex[:8]}"
        config = _get_lib_name_config(
            cluster_mode, lib_name, client_info_tag, client_name
        )
        pool = ClientPool.create(config, PoolConfig(max_size=3, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        try:
            with pool.borrow() as client:
                if sync_check_if_server_version_lt(client, "7.2.0"):
                    pytest.skip("lib-name reporting requires Valkey >= 7.2.0")

                if cluster_mode:
                    self._assert_cluster_pool_lib_name(client_name, expected_lib_name)
                else:
                    client_info = client.custom_command(["CLIENT", "INFO"])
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

    def _assert_cluster_pool_lib_name(self, client_name, expected_lib_name):
        """Inspect CLIENT LIST across all nodes for the pooled connection."""
        observer = GlideClusterClient.create(
            GlideClusterClientConfiguration(
                addresses=require_cluster_addresses(), request_timeout=5000
            )
        )
        try:
            responses = observer.custom_command(["CLIENT", "LIST"], AllNodes())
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
            observer.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pooled_client_reports_default_lib_name(self, cluster_mode):
        self._assert_pooled_lib_name(cluster_mode, None, None, "GlidePySync")

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pooled_client_reports_configured_lib_name(self, cluster_mode):
        self._assert_pooled_lib_name(
            cluster_mode, "custom-client", None, "custom-client"
        )

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pooled_client_reports_client_info_tag(self, cluster_mode):
        self._assert_pooled_lib_name(
            cluster_mode, None, "framework:1.2", "GlidePySync(framework:1.2)"
        )

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pooled_client_reports_combined_library_metadata(self, cluster_mode):
        self._assert_pooled_lib_name(
            cluster_mode,
            "custom-client",
            "framework:1.2",
            "custom-client(framework:1.2)",
        )


class TestPoolPubsubRejection:
    """Pool creation should reject configs with pubsub subscriptions."""

    def test_pool_rejects_pubsub_config(self):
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
            ClientPool(config, PoolConfig(max_size=2, min_idle=1))

    def test_pool_rejects_cluster_pubsub_config(self):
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
            ClientPool(config, PoolConfig(max_size=2, min_idle=1))


class _CountingProvider:
    """A thread-safe synchronous credential provider that counts its calls."""

    def __init__(self, delay_s: float = 0.0):
        self.calls = 0
        self._delay_s = delay_s
        self._lock = threading.Lock()

    def __call__(self):
        with self._lock:
            self.calls += 1
        if self._delay_s:
            time.sleep(self._delay_s)
        return AwsCredentials("test_access_key", "test_secret_key")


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

    def __call__(self):
        creds = super().__call__()
        if self.calls <= self._healthy_calls:
            return creds
        self.refresh_started.set()
        if self._fail:
            with self._lock:
                self.failures += 1
            raise RuntimeError("credentials unavailable on refresh")
        time.sleep(self._refresh_delay_s)
        return creds


def _wait_for_calls_to_settle(provider, quiet_s: float = 1.0, timeout_s: float = 15.0):
    """Wait until the provider has not been called for `quiet_s` seconds."""
    deadline = time.monotonic() + timeout_s
    last = provider.calls
    last_change = time.monotonic()
    while time.monotonic() < deadline:
        time.sleep(0.1)
        if provider.calls != last:
            last = provider.calls
            last_change = time.monotonic()
        elif time.monotonic() - last_change >= quiet_s:
            return
    raise AssertionError("provider calls did not settle")


async def _async_provider():
    return AwsCredentials("test_access_key", "test_secret_key")


def _iam_pool_config(request, cluster_mode: bool, provider, refresh_s: int = 5):
    """A pool config with IAM auth and a custom provider, against the TLS fixtures."""
    tls_cluster = getattr(
        pytest, "valkey_tls_cluster" if cluster_mode else "standalone_tls_cluster", None
    )
    if tls_cluster is None:
        pytest.skip("IAM tests require a TLS server; none provisioned")
    return create_sync_client_config(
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


class TestPoolCredentialProvider:
    """Custom IAM credential providers in sync pools."""

    def test_pool_rejects_async_credential_provider_before_native_call(
        self, monkeypatch
    ):
        """The sync client cannot run an async provider, so the pool says so up front."""
        import glide_sync.client_pool as pool_module

        monkeypatch.setattr(pool_module, "_SYNC_FFI", None)
        config = GlideClientConfiguration(
            addresses=[NodeAddress()],
            credentials=ServerCredentials(
                username="user",
                iam_config=IamAuthConfig(
                    cluster_name="cluster",
                    service=ServiceType.ELASTICACHE,
                    region="us-east-1",
                    credential_provider=_async_provider,
                ),
            ),
        )
        with pytest.raises(ConfigurationError, match="async credential providers"):
            ClientPool(config, PoolConfig(max_size=1, min_idle=0))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_accepts_custom_credential_provider(self, request, cluster_mode):
        """Warmup calls the provider for each pooled client and commands work."""
        provider = _CountingProvider()
        config = _iam_pool_config(request, cluster_mode, provider)
        pool = ClientPool(config, PoolConfig(max_size=3, min_idle=2))
        try:
            _wait_for_pool_ready(pool, 2)
            assert pool.metrics()["idle"] >= 2
            assert provider.calls >= 2
            key = _make_key(cluster_mode, "iam-provider")
            with pool.borrow() as client:
                client.set(key, "v")
                assert client.get(key) == b"v"
                client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_create_with_provider(self, request, cluster_mode):
        """ClientPool.create (with its probe client) works with a provider."""
        provider = _CountingProvider()
        config = _iam_pool_config(request, cluster_mode, provider)
        pool = ClientPool.create(config, PoolConfig(max_size=2, min_idle=1))
        try:
            with pool.borrow() as client:
                assert client.ping() is not None
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_create_fails_with_the_provider_error(self, request, cluster_mode):
        """A failing provider fails ClientPool.create instead of a later acquire timeout."""
        config = _iam_pool_config(request, cluster_mode, _failing_provider)
        with pytest.raises(ClosingError, match="credential|Credential|callback"):
            ClientPool.create(config, PoolConfig(max_size=2, min_idle=1))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_refreshes_credentials_for_pooled_clients(
        self, request, cluster_mode
    ):
        """The provider is called again on the refresh interval."""
        provider = _CountingProvider()
        config = _iam_pool_config(request, cluster_mode, provider, refresh_s=1)
        pool = ClientPool(config, PoolConfig(max_size=2, min_idle=1))
        try:
            _wait_for_pool_ready(pool, 1)
            before = provider.calls
            sync_wait_for(
                lambda: provider.calls > before,
                "credential provider was not refreshed",
                timeout=10,
            )
            with pool.borrow() as client:
                assert client.ping() is not None
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_pool_concurrent_borrows_with_a_shared_provider(
        self, request, cluster_mode
    ):
        """Many threads borrow while pooled clients refresh through one provider."""
        provider = _CountingProvider()
        config = _iam_pool_config(request, cluster_mode, provider, refresh_s=1)
        pool = ClientPool(
            config, PoolConfig(max_size=4, min_idle=4, acquire_timeout_s=15.0)
        )
        errors = []

        def work():
            try:
                for _ in range(20):
                    with pool.borrow() as client:
                        client.ping()
            except BaseException as error:  # noqa: BLE001
                errors.append(error)

        try:
            _wait_for_pool_ready(pool, 4)
            threads = [threading.Thread(target=work) for _ in range(8)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(timeout=60)
            assert not errors
            assert provider.calls >= 4
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_scoped_connection_works_with_a_provider(self, request, cluster_mode):
        """A scope opened on a pooled client still authenticates."""
        provider = _CountingProvider()
        config = _iam_pool_config(request, cluster_mode, provider)
        pool = ClientPool(config, PoolConfig(max_size=2, min_idle=1))
        try:
            _wait_for_pool_ready(pool, 1)
            key = _make_key(cluster_mode, "iam-scope")
            with pool.borrow() as client:
                with client.scoped_connection(routing_key=key) as scope:
                    scope.set(key, "s")
                    assert scope.get(key) in (b"s", "s")
                client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_close_closes_the_owner_and_stops_provider_calls(
        self, request, cluster_mode
    ):
        """After close the registry entry is gone and the provider is not called again."""
        from glide_shared import ffi_helpers

        provider = _CountingProvider()
        config = _iam_pool_config(request, cluster_mode, provider, refresh_s=1)
        pool = ClientPool(config, PoolConfig(max_size=2, min_idle=1))
        _wait_for_pool_ready(pool, 1)
        owner = pool._credential_owner
        callback_id = owner.callback_id
        assert ffi_helpers._credential_provider_owners.get(callback_id) is owner
        pool.close()
        assert pool._credential_owner is None
        assert not owner.is_open()
        assert ffi_helpers._credential_provider_owners.get(callback_id) is None
        calls = provider.calls
        time.sleep(2.5)
        assert provider.calls == calls

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_two_pools_use_their_own_providers(self, request, cluster_mode):
        """Closing one pool leaves the other pool's provider in use."""
        first, second = _CountingProvider(), _CountingProvider()
        pool_a = ClientPool(
            _iam_pool_config(request, cluster_mode, first, refresh_s=1),
            PoolConfig(max_size=2, min_idle=1),
        )
        pool_b = ClientPool(
            _iam_pool_config(request, cluster_mode, second, refresh_s=1),
            PoolConfig(max_size=2, min_idle=1),
        )
        try:
            _wait_for_pool_ready(pool_a, 1)
            _wait_for_pool_ready(pool_b, 1)
            assert pool_a._credential_owner.callback_id != (
                pool_b._credential_owner.callback_id
            )
            assert first.calls >= 1 and second.calls >= 1
            pool_a.close()
            first_calls, second_calls = first.calls, second.calls
            sync_wait_for(
                lambda: second.calls > second_calls,
                "the second pool's provider was not refreshed",
                timeout=10,
            )
            assert first.calls == first_calls
        finally:
            pool_a.close()
            pool_b.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_close_while_warmup_is_in_flight(self, request, cluster_mode):
        """Closing the pool while warmup threads call a slow provider does not crash."""
        from glide_shared import ffi_helpers

        provider = _CountingProvider(delay_s=0.5)
        config = _iam_pool_config(request, cluster_mode, provider)
        pool = ClientPool(config, PoolConfig(max_size=4, min_idle=3))
        callback_id = pool._credential_owner.callback_id
        pool.close()
        assert ffi_helpers._credential_provider_owners.get(callback_id) is None
        # Let the warmup threads finish against the closed owner, then check that
        # none of them seated a client in the destroyed pool.
        _wait_for_calls_to_settle(provider, quiet_s=1.0)
        assert pool.is_closed
        assert pool.metrics() == {"idle": 0, "active": 0, "total": 0}

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_provider_failing_on_refresh_keeps_the_pool_usable(
        self, request, cluster_mode
    ):
        """A provider that works at startup and raises on refresh does not break the pool."""
        provider = _RefreshProvider(healthy_calls=1, fail=True)
        config = _iam_pool_config(request, cluster_mode, provider, refresh_s=1)
        pool = ClientPool(config, PoolConfig(max_size=2, min_idle=1))
        try:
            _wait_for_pool_ready(pool, 1)
            sync_wait_for(
                lambda: provider.failures > 0,
                "the refresh never called the failing provider",
                timeout=10,
            )
            assert not pool.is_closed
            with pool.borrow() as client:
                assert client.ping() is not None
        finally:
            pool.close()
        assert pool.metrics()["total"] == 0

    @pytest.mark.parametrize("cluster_mode", [True, False])
    def test_close_during_a_slow_refresh_does_not_hang(self, request, cluster_mode):
        """Closing while a refresh is inside the provider returns and leaves no clients."""
        from glide_shared import ffi_helpers

        provider = _RefreshProvider(healthy_calls=1, fail=False, delay_s=3.0)
        config = _iam_pool_config(request, cluster_mode, provider, refresh_s=1)
        pool = ClientPool(config, PoolConfig(max_size=2, min_idle=1))
        callback_id = pool._credential_owner.callback_id
        _wait_for_pool_ready(pool, 1)
        assert provider.refresh_started.wait(10), "no refresh reached the provider"
        started = time.monotonic()
        pool.close()
        assert time.monotonic() - started < 10
        assert ffi_helpers._credential_provider_owners.get(callback_id) is None
        assert pool.metrics() == {"idle": 0, "active": 0, "total": 0}
        _wait_for_calls_to_settle(provider, quiet_s=4.0, timeout_s=20)


class TestPoolRdmaRejection:
    """Pool creation should reject configs with RDMA."""

    @pytest.mark.parametrize(
        "config_class", [GlideClientConfiguration, GlideClusterClientConfiguration]
    )
    def test_pool_rejects_rdma_config(self, config_class):
        """Refused before any client is created, so no server is needed."""
        config = config_class(
            addresses=[NodeAddress()],
            rdma=RdmaConfiguration(provider=RdmaProvider.Tcp()),
        )
        with pytest.raises(ValueError, match="RDMA"):
            ClientPool(config, PoolConfig(max_size=2, min_idle=1))


class TestPoolErrorHandling:
    """Negative tests — pool creation surfaces connectivity errors."""

    @pytest.mark.requires_tcp
    def test_pool_bad_address_create_fails(self, request):
        """Pool with unreachable address: create should raise immediately."""
        from glide_shared.config import GlideClientConfiguration, NodeAddress

        config = GlideClientConfiguration(
            addresses=[NodeAddress("192.0.2.1", 1)],  # RFC 5737 TEST-NET
            request_timeout=2000,
        )
        with pytest.raises(Exception):
            ClientPool.create(config, PoolConfig(max_size=1, min_idle=1))


# ─── Fork safety ──────────────────────────────────────────────────────────────


def _run_in_forked_child(child, timeout_s: int = 30) -> None:
    """Run `child` in a forked child and fail unless it returns normally.

    The alarm turns a hang in the child into a failure.
    """
    pid = os.fork()
    if pid == 0:
        code = 1
        try:
            # Drop pytest-timeout's inherited handler: it can't run while the
            # child is stuck in native code, so the alarm would not stop it.
            signal.signal(signal.SIGALRM, signal.SIG_DFL)
            signal.alarm(timeout_s)
            child()
            code = 0
        except BaseException:
            traceback.print_exc()
        finally:
            os._exit(code)
    _, status = os.waitpid(pid, 0)
    assert (
        os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0
    ), f"forked child failed (wait status {status})"


@pytest.mark.parametrize("cluster_mode", [True, False])
class TestPoolFork:
    def test_new_pool_in_child_after_parent_used_pool(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        pool_config = PoolConfig(max_size=2, min_idle=1)
        pool = ClientPool.create(config, pool_config)
        try:
            with pool.borrow(timeout=5) as client:
                client.get("fork-pool")

            def child():
                child_pool = ClientPool.create(config, pool_config)
                try:
                    for _ in range(5):
                        with child_pool.borrow(timeout=5) as client:
                            client.get("fork-pool")
                finally:
                    child_pool.close()

            _run_in_forked_child(child)
        finally:
            pool.close()

    def test_inherited_pool_raises_in_child(self, cluster_mode):
        pool = ClientPool.create(
            _get_pool_client_config(cluster_mode), PoolConfig(max_size=2, min_idle=1)
        )
        try:
            with pool.borrow(timeout=5) as client:
                client.get("fork-pool")

            def child():
                with pytest.raises(ClosingError, match="before fork"):
                    pool.acquire(timeout=1)
                with pytest.raises(ClosingError, match="before fork"):
                    pool.release(1)

            _run_in_forked_child(child)
        finally:
            pool.close()

    def test_scope_in_child_after_parent_used_scope(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        client = (GlideClusterClient if cluster_mode else GlideClient).create(config)
        try:
            with client.scoped_connection(timeout=5, routing_key="fork-scope") as scope:
                scope.get("fork-scope")

            def child():
                child_client = (
                    GlideClusterClient if cluster_mode else GlideClient
                ).create(config)
                try:
                    with child_client.scoped_connection(
                        timeout=5, routing_key="fork-scope"
                    ) as scope:
                        scope.get("fork-scope")
                finally:
                    child_client.close()

            _run_in_forked_child(child)
        finally:
            client.close()

    def test_borrow_exit_in_child_does_not_mask_the_error(self, cluster_mode):
        pool = ClientPool.create(
            _get_pool_client_config(cluster_mode), PoolConfig(max_size=2, min_idle=1)
        )
        try:
            borrow = pool.borrow(timeout=5)
            borrow.__enter__()

            def child():
                suppressed = borrow.__exit__(ValueError, ValueError("user error"), None)
                assert suppressed is False

            _run_in_forked_child(child)
            borrow.__exit__(None, None, None)
        finally:
            pool.close()

    def test_scope_on_inherited_client_in_child(self, cluster_mode):
        # Sync clients rebuild their native client in the child.
        config = _get_pool_client_config(cluster_mode)
        client = (GlideClusterClient if cluster_mode else GlideClient).create(config)
        try:
            with client.scoped_connection(timeout=5, routing_key="fork-scope") as scope:
                scope.get("fork-scope")

            def child():
                with client.scoped_connection(
                    timeout=5, routing_key="fork-scope"
                ) as scope:
                    scope.get("fork-scope")

            _run_in_forked_child(child)
        finally:
            client.close()

    def test_inherited_open_scope_fails_in_child(self, cluster_mode):
        config = _get_pool_client_config(cluster_mode)
        client = (GlideClusterClient if cluster_mode else GlideClient).create(config)
        try:
            with client.scoped_connection(timeout=5, routing_key="fork-scope") as scope:

                def child():
                    with pytest.raises(RuntimeError, match="invalid scope"):
                        scope.get("fork-scope")

                _run_in_forked_child(child, timeout_s=10)
        finally:
            client.close()
