# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import os
import threading
import time
from typing import Generator, List, Optional

import pytest
from glide_shared.cache import ClientSideCache
from glide_shared.commands.batch import Batch, ClusterBatch
from glide_shared.config import (
    BackoffStrategy,
    GlideClientConfiguration,
    GlideClusterClientConfiguration,
    NodeAddress,
    ProtocolVersion,
    ReadFrom,
    ServerCredentials,
)
from glide_shared.exceptions import ClosingError
from glide_sync import GlideClient as SyncGlideClient
from glide_sync import GlideClusterClient as SyncGlideClusterClient
from glide_sync import TGlideClient as TSyncGlideClient
from glide_sync.logger import Level as LogLevel
from glide_sync.logger import Logger

from tests.utils.cluster import ValkeyCluster
from tests.utils.pubsub_test_utils import sync_pubsub_test_clients  # noqa: F401
from tests.utils.utils import (
    DEFAULT_SYNC_TEST_LOG_LEVEL,
    DEFAULT_TEST_CONNECTION_TIMEOUT_MS,
    INITIAL_PASSWORD,
    NEW_PASSWORD,
    USERNAME,
    auth_client,
    config_set_new_password,
    create_sync_client_config,
    set_new_acl_username_with_password,
)

# Test teardown retry configuration
TEST_TEARDOWN_MAX_RETRIES = 3
TEST_TEARDOWN_BASE_DELAY = 1  # seconds
MAX_BACKOFF_TIME = 8  # seconds

Logger.set_logger_config(DEFAULT_SYNC_TEST_LOG_LEVEL)


# Client pool keyed by (worker_id, cluster_mode, protocol) to avoid per-test
# connection overhead. xdist-safe via worker_id prefix.
_sync_client_pool: dict = {}
_sync_client_pool_lock = threading.Lock()


def _get_worker_id() -> str:
    """Get the xdist worker id, or 'main' if not running under xdist."""
    return os.environ.get("PYTEST_XDIST_WORKER", "main")


def _client_is_usable(client) -> bool:
    """Check if a pooled client's FFI handle is still valid (not closed/freed).

    Accesses internals: _is_closed, _core_client, _ffi.NULL.
    These are stable attributes unlikely to change, but grouped here for clarity.
    """
    if (
        client is None
    ):  # First call before any client has been created for this pool key
        return False
    return (
        not client._is_closed
        and client._core_client is not None
        and client._core_client != client._ffi.NULL
    )


def pytest_sessionfinish(session, exitstatus):
    """Close all pooled clients at end of test session to prevent fd leaks."""
    with _sync_client_pool_lock:
        clients = list(_sync_client_pool.values())
        _sync_client_pool.clear()
    for client in clients:
        if _client_is_usable(client):
            try:
                client.close()
            except Exception:
                pass


def _pool_teardown(client, cluster_mode: bool, cache_key: tuple) -> None:
    """Reset server state after a test. Evicts client from pool on failure."""
    if not _client_is_usable(client):
        return
    try:
        # TODO #6144: replace custom_command with typed methods once available
        # TODO #6166: use typed CONFIG SET and FLUSHALL once available
        batch = (
            ClusterBatch(is_atomic=False) if cluster_mode else Batch(is_atomic=False)
        )
        batch.custom_command(["CLIENT", "UNPAUSE"])
        batch.custom_command(["CONFIG", "SET", "timeout", "0"])
        # SELECT reaches every node in cluster mode and is legal there on every
        # engine (only a non-zero index is refused); Valkey 9 cluster tests do
        # select other databases.
        batch.custom_command(["SELECT", "0"])
        batch.custom_command(["UNWATCH"])
        batch.custom_command(["FLUSHALL", "ASYNC"])
        client.exec(batch, raise_on_error=True)
        # Sent on its own, not in the batch: glide-core records the name only from
        # a single CLIENT SETNAME and replays the recorded name on reconnect.
        client.custom_command(["CLIENT", "SETNAME", ""])
    except Exception:
        try:
            client.close()
        except Exception:
            pass
        with _sync_client_pool_lock:
            _sync_client_pool.pop(cache_key, None)


@pytest.fixture(scope="function")
def glide_sync_client(
    request,
    cluster_mode: bool,
    protocol: ProtocolVersion,
) -> Generator[TSyncGlideClient, None, None]:
    """Get sync socket client for tests. Reuses connections with auto-recovery.

    xdist-safe: pool is keyed per worker to avoid cross-worker races.
    """
    cache_key = (_get_worker_id(), cluster_mode, protocol)
    with _sync_client_pool_lock:
        client = _sync_client_pool.get(cache_key)
    needs_new = not _client_is_usable(client)

    if not needs_new:
        assert client is not None  # narrowing: _client_is_usable returned True
        try:
            # TODO #6144: replace with client.ping() once moved to base class
            client.custom_command(["PING"])
        except Exception:
            try:
                client.close()
            except Exception:
                pass
            needs_new = True

    if needs_new:
        client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            request_timeout=5000,
        )
        with _sync_client_pool_lock:
            _sync_client_pool[cache_key] = client

    assert client is not None
    yield client

    _pool_teardown(client, cluster_mode, cache_key)


@pytest.fixture(scope="function")
def management_sync_client(
    request,
    cluster_mode: bool,
    protocol: ProtocolVersion,
) -> Generator[TSyncGlideClient, None, None]:
    """Get async socket client for tests, used to manage the state when tests are on the client ability to connect"""
    client = create_sync_client(
        request, cluster_mode, protocol=protocol, lazy_connect=False
    )
    try:
        yield client
    finally:
        # Close the client first, then run teardown
        client.close()
        # Run teardown which has its own robust error handling
        sync_test_teardown(request, cluster_mode, protocol)


@pytest.fixture(scope="function")
def acl_glide_sync_client(
    request,
    cluster_mode: bool,
    protocol: ProtocolVersion,
    management_sync_client: TSyncGlideClient,
) -> Generator[TSyncGlideClient, None, None]:
    """
    Client fot tests that use a server pre-configured with an ACL user.
    This function first uses the management client to register the USERNAME with INITIAL_PASSWORD,so that
    the client would be able to connect.
    It then returns a client with this USERNAME and INITIAL_PASSWORD already set as its ServerCredentials.
    """

    set_new_acl_username_with_password(
        management_sync_client, USERNAME, INITIAL_PASSWORD
    )

    client = create_sync_client(
        request,
        cluster_mode,
        protocol=protocol,
        credentials=ServerCredentials(username=USERNAME, password=INITIAL_PASSWORD),
        request_timeout=2000,
        lazy_connect=False,
    )
    try:
        yield client
    finally:
        # Close the client first, then run teardown
        client.close()
        # Run teardown which has its own robust error handling
        sync_test_teardown(request, cluster_mode, protocol)


def create_sync_client(
    request=None,
    cluster_mode: bool = False,
    credentials: Optional[ServerCredentials] = None,
    database_id: int = 0,
    addresses: Optional[List[NodeAddress]] = None,
    client_name: Optional[str] = None,
    protocol: ProtocolVersion = ProtocolVersion.RESP3,
    request_timeout: Optional[int] = 1000,
    connection_timeout: Optional[int] = DEFAULT_TEST_CONNECTION_TIMEOUT_MS,
    cluster_mode_pubsub: Optional[
        GlideClusterClientConfiguration.PubSubSubscriptions
    ] = None,
    standalone_mode_pubsub: Optional[
        GlideClientConfiguration.PubSubSubscriptions
    ] = None,
    read_from: ReadFrom = ReadFrom.PRIMARY,
    client_az: Optional[str] = None,
    reconnect_strategy: Optional[BackoffStrategy] = None,
    valkey_cluster: Optional[ValkeyCluster] = None,
    use_tls: Optional[bool] = None,
    tls_insecure: Optional[bool] = None,
    lazy_connect: Optional[bool] = False,
    enable_compression: Optional[bool] = None,
    inflight_requests_limit: Optional[int] = None,
    reconciliation_interval_ms: Optional[int] = None,
    root_pem_cacerts: Optional[bytes] = None,
    client_cert_pem: Optional[bytes] = None,
    client_key_pem: Optional[bytes] = None,
    read_only: bool = False,
    cache: Optional[ClientSideCache] = None,
    lib_name: Optional[str] = None,
    client_info_tag: Optional[str] = None,
) -> TSyncGlideClient:
    # Create sync client
    config = create_sync_client_config(
        request,
        cluster_mode,
        credentials,
        database_id,
        addresses,
        client_name,
        protocol,
        request_timeout,
        connection_timeout,
        cluster_mode_pubsub,
        standalone_mode_pubsub,
        read_from,
        client_az,
        reconnect_strategy,
        valkey_cluster,
        use_tls=use_tls,
        tls_insecure=tls_insecure,
        lazy_connect=lazy_connect,
        enable_compression=enable_compression,
        inflight_requests_limit=inflight_requests_limit,
        reconciliation_interval_ms=reconciliation_interval_ms,
        root_pem_cacerts=root_pem_cacerts,
        client_cert_pem=client_cert_pem,
        client_key_pem=client_key_pem,
        read_only=read_only,
        cache=cache,
        lib_name=lib_name,
        client_info_tag=client_info_tag,
    )
    if cluster_mode:
        return SyncGlideClusterClient.create(config)
    else:
        return SyncGlideClient.create(config)


@pytest.fixture(scope="function")
def glide_sync_tls_client(
    request,
    cluster_mode: bool,
    protocol: ProtocolVersion,
    tls_insecure: bool,
) -> Generator[TSyncGlideClient, None, None]:
    """
    Get sync client for tests with TLS enabled.
    """
    client = create_sync_client(
        request,
        cluster_mode,
        protocol=protocol,
        use_tls=True,
        tls_insecure=tls_insecure,
        valkey_cluster=pytest.valkey_tls_cluster if cluster_mode else pytest.standalone_tls_cluster,  # type: ignore
    )
    try:
        yield client
    finally:
        # Close the client first, then run teardown
        client.close()
        # Run teardown which has its own robust error handling
        sync_test_teardown(request, cluster_mode, protocol)


def sync_test_teardown(
    request,
    cluster_mode: bool,
    protocol: ProtocolVersion,
    valkey_cluster: Optional[ValkeyCluster] = None,
):
    """
    Perform teardown tasks such as flushing all data from the cluster.

    If authentication is required, attempt to connect with the known password,
    reset it back to empty, and proceed with teardown.

    This function is made robust to handle connection timeouts and other transient
    errors that can occur after password changes and connection kills.

    ``valkey_cluster`` routes the teardown client to a non-default cluster
    (e.g. the dedicated auth-test cluster); when ``None`` the ambient
    ``pytest.valkey_cluster`` / ``pytest.standalone_cluster`` is used.
    """
    # Add a small delay to allow server to stabilize after password/connection changes
    time.sleep(0.5)

    # Retry connection attempts with exponential backoff
    max_retries = TEST_TEARDOWN_MAX_RETRIES
    base_delay = TEST_TEARDOWN_BASE_DELAY

    for attempt in range(max_retries):
        try:
            _attempt_teardown(request, cluster_mode, protocol, valkey_cluster)
            return  # Success, exit the function
        except (ClosingError, TimeoutError) as e:
            if attempt == max_retries - 1:
                # Last attempt failed, log the error but don't fail the test
                Logger.log(
                    LogLevel.WARN,
                    "test_teardown",
                    f"Test teardown failed after {max_retries} attempts: {e}",
                )
                return
            else:
                # Wait before retrying with exponential backoff
                delay = min(base_delay * (2**attempt), MAX_BACKOFF_TIME)
                Logger.log(
                    LogLevel.WARN,
                    "test_teardown",
                    f"Teardown attempt {attempt + 1} failed, retrying in {delay}s: {e}",
                )
                time.sleep(delay)


def _attempt_teardown(
    request,
    cluster_mode: bool,
    protocol: ProtocolVersion,
    valkey_cluster: Optional[ValkeyCluster] = None,
):
    """
    Single attempt at teardown operations. This function may raise exceptions
    which will be handled by the retry logic in test_teardown.
    """
    credentials = None
    try:
        # Try connecting without credentials with increased timeouts
        client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            request_timeout=5000,  # Increased from 2000ms
            connection_timeout=5000,  # Increased from default 1000ms
            valkey_cluster=valkey_cluster,
        )
        client.custom_command(["FLUSHALL"])
        client.close()
    except ClosingError as e:
        # Check if the error is due to authentication or connection issues
        if "NOAUTH" in str(e):
            # Use the known password to authenticate
            credentials = ServerCredentials(password=NEW_PASSWORD)
            client = create_sync_client(
                request,
                cluster_mode,
                protocol=protocol,
                request_timeout=5000,  # Increased timeout
                connection_timeout=5000,  # Increased timeout
                credentials=credentials,
                valkey_cluster=valkey_cluster,
            )
            try:
                auth_client(client, NEW_PASSWORD)
                # Reset the server password back to empty
                config_set_new_password(client, "")
                client.update_connection_password(None)
                # Perform the teardown
                client.custom_command(["FLUSHALL"])
            finally:
                client.close()
        elif "timed out" in str(e) or "Failed to create initial connections" in str(e):
            # Handle connection timeout errors more gracefully
            # These are often transient after password changes and connection kills
            raise TimeoutError(f"Connection timeout during teardown: {e}")
        else:
            raise e
