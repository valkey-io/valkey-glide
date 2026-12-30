# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import socket
import sys
import uuid
from typing import Dict, Iterator, List, Tuple

import pytest
from glide_shared.exceptions import RequestError

from tests.sync_tests.conftest import create_sync_client
from tests.utils.cluster import ValkeyCluster
from tests.utils.cluster_skip_guard import (
    fail_session_on_unexpected_cluster_skips,
    record_cluster_skip_report,
    reset_unexpected_cluster_skips,
)
from tests.utils.ft_test_helpers import parse_emulate_release_level
from tests.utils.utils import sync_check_if_server_version_lt


def pytest_addoption(parser):
    parser.addoption(
        "--tls",
        default=False,
        action="store_true",
        help="TLS enabled, defaults to `%(default)s`",
    )

    parser.addoption(
        "--no-tls",
        dest="tls",
        action="store_false",
        help="TLS disabled, defaults to `%(default)s`",
    )

    parser.addoption(
        "--compression",
        default=False,
        action="store_true",
        help="Enable compression for all tests, defaults to `%(default)s`",
    )

    parser.addoption(
        "--load-module",
        action="append",
        help="""Load additional Valkey modules (provide full path for the module's shared library).
            Use multiple times for multiple modules.
            Example:
            pytest -v --load-module=/path/to/module1.so --load-module=/path/to/module2.so""",
        default=[],
    )

    parser.addoption(
        "--cluster-endpoints",
        action="store",
        help="""Comma-separated list of cluster mode endpoints in the format host1:port1,host2:port2,...
            Note: The cluster will be flushed between tests. Tests marked
            requires_debug_command or requires_cluster_databases skip unless 7.0+
            servers run with --enable-debug-command yes and Valkey 9.0+ servers
            with --cluster-databases 16.
            Example:
                pytest -v --cluster-endpoints=127.0.0.1:6379
                pytest -v --cluster-endpoints=127.0.0.1:6379,127.0.0.1:6380
            """,
        default=None,
    )

    parser.addoption(
        "--standalone-endpoints",
        action="store",
        help="""Comma-separated list of standalone endpoints in the format host1:port1,host2:port2,...
            Note: The servers will be flushed between tests. Tests marked
            requires_debug_command skip unless 7.0+ servers run with
            --enable-debug-command yes.
            Example:
                pytest -v --standalone-endpoints=127.0.0.1:6379
                pytest -v --standalone-endpoints=127.0.0.1:6379,127.0.0.1:6380
            """,
        default=None,
    )

    parser.addoption(
        "--async-backend",
        action="append",
        choices=("asyncio", "uvloop", "trio"),
        help="""Async framework with which the tests will be run. By default, runs on asyncio and trio.
            Example:
                pytest -v --async-backend=trio
                pytest -v --async-backend=uvloop --async-backend=trio
            """,
        default=None,
    )

    parser.addoption(
        "--unix-socket",
        default=False,
        action="store_true",
        help="Run the standalone tests over Unix domain sockets with TCP disabled (--port 0) "
        "and no replicas. Cluster mode tests and tests marked requires_tcp are "
        "skipped. Not with --tls or existing endpoints.",
    )

    parser.addoption(
        "--mock-pubsub",
        default=False,
        action="store_true",
        help="Running with mock pubsub (skips tests that require real server connections)",
    )


def parse_endpoints(endpoints_str: str) -> List[List[str]]:
    """
    Parse the endpoints string into a list of lists containing host and port.
    """
    try:
        endpoints = [endpoint.split(":") for endpoint in endpoints_str.split(",")]
        for endpoint in endpoints:
            if len(endpoint) != 2:
                raise ValueError(
                    "Each endpoint should be in the format 'host:port'.\nEndpoints should be separated by commas."
                )
            host, port = endpoint
            if not host or not port.isdigit():
                raise ValueError(
                    "Both host and port should be specified and port should be a valid integer."
                )
        return endpoints
    except ValueError as e:
        raise ValueError("Invalid endpoints format: " + str(e))


def create_clusters(
    tls, load_module, cluster_endpoints, standalone_endpoints, unix_socket=False
):
    """
    Create Valkey clusters based on the provided options.
    """
    if unix_socket:
        # Cluster, TLS and replication tests are skipped in this mode.
        pytest.standalone_cluster = ValkeyCluster(
            tls=False,
            cluster_mode=False,
            shard_count=1,
            replica_count=0,
            load_module=load_module,
            unix_socket=True,
        )
        return

    if cluster_endpoints or standalone_endpoints:
        # Endpoints were passed by the caller, not creating clusters internally
        if cluster_endpoints:
            cluster_endpoints = parse_endpoints(cluster_endpoints)
            pytest.valkey_cluster = ValkeyCluster(tls=tls, addresses=cluster_endpoints)
        if standalone_endpoints:
            standalone_endpoints = parse_endpoints(standalone_endpoints)
            pytest.standalone_cluster = ValkeyCluster(
                tls=tls, addresses=standalone_endpoints
            )
    else:
        # No endpoints were provided, create new clusters
        pytest.valkey_cluster = ValkeyCluster(
            tls=tls,
            cluster_mode=True,
            load_module=load_module,
            addresses=cluster_endpoints,
            replica_count=2,
        )
        pytest.standalone_cluster = ValkeyCluster(
            tls=tls,
            cluster_mode=False,
            shard_count=1,
            replica_count=1,
            load_module=load_module,
            addresses=standalone_endpoints,
        )
        # Dedicated cluster for the auth suite. Auth tests fan CLIENT KILL out
        # over AllNodes and rotate requirepass; sharing the main cluster
        # bleeds a damaged topology into every cluster-mode test that runs
        # after. 3 primaries with no replicas is the smallest bootable Redis
        # Cluster shape and keeps setup cost low. Only the twin matching the
        # session's --tls mode is booted; the auth fixtures consume exactly
        # one of them per session.
        if tls:
            pytest.valkey_auth_tls_cluster = ValkeyCluster(
                tls=True,
                cluster_mode=True,
                shard_count=3,
                replica_count=0,
                load_module=load_module,
            )
        else:
            pytest.valkey_auth_cluster = ValkeyCluster(
                tls=False,
                cluster_mode=True,
                shard_count=3,
                replica_count=0,
                load_module=load_module,
            )

    if not (cluster_endpoints or standalone_endpoints):
        pytest.valkey_tls_cluster = ValkeyCluster(
            tls=True,
            cluster_mode=True,
            load_module=load_module,
            replica_count=2,
        )
        pytest.standalone_tls_cluster = ValkeyCluster(
            tls=True,
            cluster_mode=False,
            shard_count=1,
            replica_count=1,
            load_module=load_module,
        )


@pytest.fixture(autouse=True, scope="session")
def call_before_all_pytests(request):
    """
    Called after the Session object has been created and
    before performing collection and entering the run test loop.
    """
    tls = request.config.getoption("--tls")
    load_module = request.config.getoption("--load-module")
    cluster_endpoints = request.config.getoption("--cluster-endpoints")
    standalone_endpoints = request.config.getoption("--standalone-endpoints")

    # only run asyncio by default. trio is run in CI nightly
    request.config.async_backends = request.config.getoption("--async-backend") or (
        "asyncio",
    )

    create_clusters(
        tls,
        load_module,
        cluster_endpoints,
        standalone_endpoints,
        request.config.getoption("--unix-socket"),
    )


def pytest_configure(config):
    if config.getoption("--unix-socket") and (
        config.getoption("--tls")
        or config.getoption("--cluster-endpoints")
        or config.getoption("--standalone-endpoints")
    ):
        raise pytest.UsageError(
            "--unix-socket can't be combined with --tls, --cluster-endpoints or "
            "--standalone-endpoints"
        )


def pytest_sessionstart(session):
    reset_unexpected_cluster_skips()


def pytest_runtest_logreport(report):
    record_cluster_skip_report(report)


def pytest_sessionfinish(session, exitstatus):
    """
    Called after whole test run finished, right before
    returning the exit status to the system.
    """
    fail_session_on_unexpected_cluster_skips(session)
    for attr in (
        "valkey_cluster",
        "standalone_cluster",
        "valkey_tls_cluster",
        "standalone_tls_cluster",
        "valkey_auth_cluster",
        "valkey_auth_tls_cluster",
    ):
        try:
            delattr(pytest, attr)
        except AttributeError:
            pass


def pytest_collection_modifyitems(config, items):
    """
    Modify collected test items.

    With --unix-socket, it skips cluster mode tests and tests marked requires_tcp.
    If cluster or standalone endpoints are provided, it checks if the test requires
    cluster mode and skips it accordingly.
    """
    unix_socket = config.getoption("--unix-socket")
    for item in items:
        if (
            unix_socket
            and "cluster_mode" in item.fixturenames
            and item.callspec.params.get("cluster_mode") is True
        ):
            item.add_marker(
                pytest.mark.skip(reason="Cluster mode doesn't support Unix sockets")
            )
            continue
        if unix_socket and item.get_closest_marker("requires_tcp"):
            item.add_marker(pytest.mark.skip(reason="Test requires a TCP address"))
            continue
        if config.getoption("--cluster-endpoints") or config.getoption(
            "--standalone-endpoints"
        ):
            # DNS tests always require internally-created TLS clusters with
            # specific hostname configs — skip with any external endpoints.
            if "dns" in item.nodeid:
                item.add_marker(
                    pytest.mark.skip(reason="DNS tests require internal cluster setup")
                )
                continue

            # TLS tests need TLS clusters — skip only when --tls is not set.
            if "tls" in item.nodeid and not config.getoption("--tls"):
                item.add_marker(
                    pytest.mark.skip(
                        reason="TLS tests skipped: external endpoints provided without --tls"
                    )
                )
                continue

            if "cluster_mode" in item.fixturenames:
                cluster_mode_value = item.callspec.params.get("cluster_mode", None)
                if cluster_mode_value is True and not config.getoption(
                    "--cluster-endpoints"
                ):
                    item.add_marker(
                        pytest.mark.skip(
                            reason="Test skipped because cluster_mode=True and cluster endpoints weren't provided"
                        )
                    )
                elif cluster_mode_value is False and not config.getoption(
                    "--standalone-endpoints"
                ):
                    item.add_marker(
                        pytest.mark.skip(
                            reason="Test skipped because cluster_mode=False and standalone endpoints weren't provided"
                        )
                    )


@pytest.fixture(
    params=[
        pytest.param(
            (("asyncio", {"use_uvloop": False}), "asyncio"),
            id="asyncio",
        ),
        pytest.param(
            (("asyncio", {"use_uvloop": True}), "uvloop"),
            marks=[
                pytest.mark.skipif(
                    sys.platform == "win32",
                    reason="uvloop is unavailabe on windows",
                )
            ],
            id="uvloop",
        ),
        pytest.param(
            (("trio", {"restrict_keyboard_interrupt_to_checkpoints": True}), "trio"),
            id="trio",
        ),
    ]
)
def anyio_backend(request):
    if request.param[1] not in request.config.async_backends:
        pytest.skip(
            reason=f"{request.param[1]} is excluded",
            allow_module_level=True,
        )

    return request.param[0]


@pytest.fixture
def refused_port() -> int:
    """A free loopback port with nothing listening, so connects to it are refused.

    The probe socket is closed before the test uses the port: macOS silently drops
    connects to a socket that is bound but not listening, so they time out instead.
    """
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


@pytest.fixture(autouse=True)
def skip_if_version_below(request):
    """
    Skip test(s) if server version is below than given parameter. Can skip a complete test suite.

    Example:
        @pytest.mark.skip_if_version_below('7.0.0')
        async def test_meow_meow(...):
            ...
    """
    if request.node.get_closest_marker("skip_if_version_below"):
        min_version = request.node.get_closest_marker("skip_if_version_below").args[0]
        client = create_sync_client(request, False)
        try:
            if sync_check_if_server_version_lt(client, min_version):
                pytest.skip(
                    reason=f"This feature added in version {min_version}",
                    allow_module_level=True,
                )
        finally:
            client.close()


def _probe_search_1_3_capability(client) -> bool:
    probe_index = f"__glide_search_1_3_probe_{uuid.uuid4()}"
    try:
        client.custom_command(["FT.CREATE", probe_index, "SCHEMA", "title", "TEXT"])
    except RequestError as e:
        raise RuntimeError(
            "search 1.3 capability probe could not create a test index "
            f"(is the search module loaded at all?): {e}"
        ) from e
    try:
        client.custom_command(["FT.SEARCH", probe_index, "*", "INKEYS", "0"])
        return True
    except RequestError as e:
        if "Unexpected" in str(e) and "INKEYS" in str(e):
            return False
        raise RuntimeError(
            f"search 1.3 capability probe got an unexpected error: {e}"
        ) from e
    finally:
        try:
            client.custom_command(["FT.DROPINDEX", probe_index])
        except RequestError:
            client.custom_command(["FT.DROPINDEX", probe_index])


@pytest.fixture(scope="session")
def search_1_3_capability(request) -> bool:
    use_cluster_mode = bool(
        request.config.getoption("--cluster-endpoints")
        or getattr(pytest, "valkey_cluster", None) is not None
    )
    client = create_sync_client(request, use_cluster_mode)
    try:
        return _probe_search_1_3_capability(client)
    finally:
        client.close()


@pytest.fixture(scope="session")
def emulate_release_level(request, search_1_3_capability: bool) -> str:
    """Session-scoped ``search.emulate-release`` level, read with ``CONFIG GET``.

    Skips when the module is pre-1.3. Raises when a 1.3-capable module returns a
    reply that cannot be parsed, so a parsing fault is never reported as a skip.
    The level is read from one deployment, so every deployment in a session must
    share the same level.
    """
    if not search_1_3_capability:
        pytest.skip(
            reason="search module is present but pre-1.3; "
            "search.emulate-release does not exist on this module."
        )
    use_cluster_mode = bool(
        request.config.getoption("--cluster-endpoints")
        or getattr(pytest, "valkey_cluster", None) is not None
    )
    client = create_sync_client(request, use_cluster_mode)
    try:
        raw = client.custom_command(["CONFIG", "GET", "search.emulate-release"])
        level = parse_emulate_release_level(raw)
        if level is None:
            raise RuntimeError(
                "search module reports 1.3-capable, but CONFIG GET "
                f"search.emulate-release returned an unparseable reply: {raw!r}"
            )
        return level
    finally:
        client.close()


@pytest.fixture(autouse=True)
def _apply_requires_search_1_3(request):
    if request.node.get_closest_marker("requires_search_1_3"):
        if not request.getfixturevalue("search_1_3_capability"):
            pytest.skip(
                reason="search module is present but pre-1.3 (INKEYS probe "
                "rejected with 'Unexpected argument `INKEYS`'); this test "
                "exercises a valkey-search 1.3 feature and is skipped with "
                "an attributed reason rather than silently."
            )


# Server settings utils/cluster_manager.py turns on for the servers it starts but
# a stock server leaves off, so only external endpoints can lack them. Marker ->
# (server version that added the setting, probe that needs it, error the server
# gives without it, skip reason). Older servers have no such setting, so
# cluster_manager.py does not pass it to them and they are not probed.
_SERVER_SETTINGS = {
    "requires_debug_command": (
        "7.0.0",
        ["DEBUG", "SLEEP", "0"],
        "DEBUG command not allowed",
        "the server rejects DEBUG; start it with --enable-debug-command yes",
    ),
    "requires_cluster_databases": (
        "9.0.0",
        ["MOVE", "__glide_cluster_databases_probe", "1"],
        "DB index is out of range",
        "the cluster has one database; start it with --cluster-databases 16",
    ),
}
_server_setting_present: Dict[Tuple[str, bool], bool] = {}


@pytest.fixture(autouse=True)
def _apply_server_settings(request):
    if not (
        request.config.getoption("--cluster-endpoints")
        or request.config.getoption("--standalone-endpoints")
    ):
        return
    callspec = getattr(request.node, "callspec", None)
    cluster_mode = bool(callspec and callspec.params.get("cluster_mode"))
    for marker, (since, probe, rejection, reason) in _SERVER_SETTINGS.items():
        if not request.node.get_closest_marker(marker):
            continue
        key = (marker, cluster_mode)
        if key not in _server_setting_present:
            client = create_sync_client(request, cluster_mode)
            try:
                if not sync_check_if_server_version_lt(client, since):
                    client.custom_command(probe)
                _server_setting_present[key] = True
            except RequestError as e:
                if rejection not in str(e):
                    raise
                _server_setting_present[key] = False
            finally:
                client.close()
        if not _server_setting_present[key]:
            pytest.skip(reason=f"{reason} (external endpoints)")


@pytest.fixture(scope="session")
def valkey_mtls_cluster(request) -> ValkeyCluster:
    """
    A single TLS standalone node started with ``--tls-auth-clients yes``.

    The session clusters accept a client that sends no certificate, so they
    cannot show that a client cert was required or checked. Started on first
    use because only the mTLS tests need it.
    """
    if request.config.getoption("--cluster-endpoints") or request.config.getoption(
        "--standalone-endpoints"
    ):
        pytest.skip(
            reason="mTLS tests require an internally-created cluster with "
            "client-cert auth enabled"
        )
    return ValkeyCluster(
        tls=True,
        cluster_mode=False,
        shard_count=1,
        replica_count=0,
        tls_auth_clients=True,
    )


@pytest.fixture(scope="session")
def valkey_mtls_cluster_cluster(request) -> ValkeyCluster:
    """
    A TLS cluster (3 shards, 1 replica each) started with ``--tls-cluster yes``
    and ``--tls-auth-clients yes`` so both the cluster bus and clients use TLS
    with client certificates.

    The existing session clusters accept a client that sends no certificate,
    so they cannot show that a client cert was required or checked. Started on
    first use because only the mTLS tests need it.
    """
    if request.config.getoption("--cluster-endpoints") or request.config.getoption(
        "--standalone-endpoints"
    ):
        pytest.skip(
            reason="mTLS tests require an internally-created cluster with "
            "client-cert auth enabled"
        )
    return ValkeyCluster(
        tls=True,
        cluster_mode=True,
        shard_count=3,
        replica_count=1,
        tls_auth_clients=True,
    )


@pytest.fixture(scope="session")
def unix_socket_path(request) -> Iterator[str]:
    """The socket of a standalone node with TCP disabled."""
    if request.config.getoption("--cluster-endpoints") or request.config.getoption(
        "--standalone-endpoints"
    ):
        pytest.skip(reason="Unix socket tests require an internally-created server")
    cluster = ValkeyCluster(
        tls=False,
        cluster_mode=False,
        shard_count=1,
        replica_count=0,
        unix_socket=True,
    )
    yield cluster.unix_socket_paths[0]
    del cluster


@pytest.fixture
def valkey_mtls_target(
    request,
    cluster_mode,
    valkey_mtls_cluster,
    valkey_mtls_cluster_cluster,
) -> ValkeyCluster:
    """
    Return the mTLS-required fixture matching the requested ``cluster_mode``.

    Keyed by ``cluster_mode`` so the same test body exercises both the
    standalone and cluster topologies.
    """
    return valkey_mtls_cluster_cluster if cluster_mode else valkey_mtls_cluster


@pytest.fixture
def tls_insecure(request) -> bool:
    # If the test has param'd tls_insecure, use it
    # Otherwise default to False
    return getattr(request, "param", False)


@pytest.fixture(autouse=True)
def skip_if_mock_pubsub(request):
    """
    Skip test(s) if running with mock pubsub and test is marked with skip_if_mock_pubsub.

    Example:
        @pytest.mark.skip_if_mock_pubsub
        async def test_resubscribe_after_connection_kill(...):
            ...
    """
    if request.node.get_closest_marker("skip_if_mock_pubsub"):
        if request.config.getoption("--mock-pubsub"):
            pytest.skip(
                reason="Test skipped because it requires real server connections (running with --mock-pubsub)",
                allow_module_level=True,
            )
