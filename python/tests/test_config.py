# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import os
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import pytest
from glide_shared.cache import ClientSideCache
from glide_shared.commands.client_tracking import _parse_client_tracking_info
from glide_shared.config import (
    AdvancedBaseClientConfiguration,
    AdvancedGlideClientConfiguration,
    AdvancedGlideClusterClientConfiguration,
    BackoffStrategy,
    BaseClientConfiguration,
    ConfigurationError,
    GlideClientConfiguration,
    GlideClusterClientConfiguration,
    NodeAddress,
    PeriodicChecksManualInterval,
    PeriodicChecksStatus,
    ReadFrom,
    TlsAdvancedConfiguration,
)
from glide_shared.connection_request import (
    _create_async_connection_request,
    _create_sync_connection_request,
)
from glide_shared.exceptions import ClosingError, get_connection_error_class
from glide_shared.protobuf.connection_request_pb2 import ConnectionRequest
from glide_shared.protobuf.connection_request_pb2 import ReadFrom as ProtobufReadFrom
from glide_shared.protobuf.connection_request_pb2 import TlsMode


@pytest.mark.parametrize(
    ("request_factory", "runtime_default"),
    [
        (_create_async_connection_request, "GlidePy"),
        (_create_sync_connection_request, "GlidePySync"),
    ],
)
@pytest.mark.parametrize(
    ("lib_name", "client_info_tag", "expected"),
    [
        (None, None, "{default}"),
        ("custom-client", None, "custom-client"),
        (None, "framework:1.2", "{default}(framework:1.2)"),
        ("custom-client", "framework:1.2", "custom-client(framework:1.2)"),
        ("", None, "{default}"),
        (None, "", "{default}"),
        ("", "", "{default}"),
        ("lib:name/1.0", "tag@v2!", "lib:name/1.0(tag@v2!)"),
    ],
)
def test_connection_request_lib_name(
    request_factory, runtime_default, lib_name, client_info_tag, expected
):
    config = GlideClientConfiguration(
        addresses=[], lib_name=lib_name, client_info_tag=client_info_tag
    )

    request = request_factory(config)

    assert request.lib_name == expected.format(default=runtime_default)


# The client-instance pools build their own connection request when they create
# the underlying Rust pool. They must route it through the same helpers the
# direct clients use, so pooled clients report the same lib-name (default,
# user-configured, and with client_info_tag appended). These are unit tests: the
# native glide_pool_create call is stubbed so only the Python
# connection-request-building path runs — no server required. End-to-end
# coverage lives in the pool integration suites (test_async_pool.py /
# test_sync_pool.py).
class _FakeFFI:
    """Minimal stand-in for the CFFI ``ffi`` object used by the pools."""

    NULL = object()

    def new(self, *_args, **_kwargs):
        return SimpleNamespace(_type=0, async_client=SimpleNamespace())

    def from_buffer(self, data):
        return data

    def cast(self, _type, value):
        return value


class _FakeLib:
    """Minimal stand-in for the loaded native library."""

    noop_success_callback = object()
    noop_failure_callback = object()

    def glide_pool_create(self, *_args, **_kwargs):
        return 1  # positive id => "pool created"; no real pool is started

    def init_async_pipe(self, *_args, **_kwargs):
        pass

    def reinit_async_pipe(self, *_args, **_kwargs):
        pass

    def glide_pool_destroy(self, *_args, **_kwargs):
        return 0


def _fake_ffi_instance():
    return SimpleNamespace(ffi=_FakeFFI(), lib=_FakeLib())


def _pool_conn_req_lib_name(conn_req_bytes: bytes) -> str:
    request = ConnectionRequest()
    request.ParseFromString(conn_req_bytes)
    return request.lib_name


_POOL_LIB_NAME_CASES = [
    pytest.param(None, None, "{default}", id="defaults"),
    pytest.param("custom-client", None, "custom-client", id="custom-lib-name"),
    pytest.param(None, "framework:1.2", "{default}(framework:1.2)", id="tag-only"),
    pytest.param(
        "custom-client",
        "framework:1.2",
        "custom-client(framework:1.2)",
        id="lib-name-and-tag",
    ),
]


@pytest.mark.parametrize(
    ("lib_name", "client_info_tag", "expected"), _POOL_LIB_NAME_CASES
)
def test_sync_pool_connection_request_lib_name(lib_name, client_info_tag, expected):
    """ClientPool must send the same lib_name the sync client would."""
    from glide_sync import client_pool as sync_pool

    config = GlideClientConfiguration(
        addresses=[], lib_name=lib_name, client_info_tag=client_info_tag
    )

    with mock.patch.object(sync_pool, "_GlideFFI", return_value=_fake_ffi_instance()):
        pool = sync_pool.ClientPool(
            config, sync_pool.PoolConfig(max_size=1, min_idle=0)
        )

    assert _pool_conn_req_lib_name(pool._conn_req_bytes) == expected.format(
        default="GlidePySync"
    )
    assert (
        _pool_conn_req_lib_name(pool._conn_req_bytes)
        == _create_sync_connection_request(config).lib_name
    )


@pytest.mark.parametrize(
    ("lib_name", "client_info_tag", "expected"), _POOL_LIB_NAME_CASES
)
def test_async_pool_connection_request_lib_name(lib_name, client_info_tag, expected):
    """AsyncClientPool must send the same lib_name the async client would."""
    import glide.client_pool as async_pool
    import glide.glide_client as async_glide_client

    config = GlideClientConfiguration(
        addresses=[], lib_name=lib_name, client_info_tag=client_info_tag
    )

    fake = _fake_ffi_instance()
    # The async pool reads the module-level _ASYNC_FFI, sets up the shared pipe
    # (module globals + native lib), and casts a buffer. Stub all of that so only
    # the connection-request-building code runs.
    with (
        mock.patch.object(async_pool, "_ASYNC_FFI", fake),
        mock.patch.object(async_glide_client, "_detect_fork_and_reset", lambda: None),
    ):
        pool = async_pool.AsyncClientPool(
            config, async_pool.PoolConfig(max_size=1, min_idle=0)
        )

    assert _pool_conn_req_lib_name(pool._conn_req_bytes) == expected.format(
        default="GlidePy"
    )
    assert (
        _pool_conn_req_lib_name(pool._conn_req_bytes)
        == _create_async_connection_request(config).lib_name
    )


@pytest.mark.parametrize("field_name", ["lib_name", "client_info_tag"])
@pytest.mark.parametrize(
    "accepted_value",
    [
        pytest.param("", id="empty"),
        pytest.param("!", id="lower-boundary"),
        pytest.param("~", id="upper-boundary"),
        pytest.param("client!#$%&'*+,-./:;=?@[]^_`{|}~", id="punctuation"),
    ],
)
def test_client_library_metadata_accepts_printable_ascii(field_name, accepted_value):
    config = GlideClientConfiguration(addresses=[], **{field_name: accepted_value})

    assert getattr(config, field_name) == accepted_value


# CLIENT SETINFO validates both LIB-NAME and LIB-VER with validateClientAttr,
# which permits only visible ASCII characters from "!" through "~" so that
# CLIENT LIST remains space-delimited and parseable. Parentheses are additionally
# reserved as delimiters when composing lib_name and client_info_tag.
# See: validateClientAttr in https://github.com/valkey-io/valkey/blob/4e98093b208f956050fb441d89e1e2d7f91ac466/src/networking.c
@pytest.mark.parametrize("field_name", ["lib_name", "client_info_tag"])
@pytest.mark.parametrize(
    "invalid_character",
    [
        pytest.param(" ", id="space"),
        pytest.param("\t", id="tab"),
        pytest.param("\n", id="newline"),
        pytest.param("\r", id="carriage-return"),
        pytest.param("\x00", id="null-control-character"),
        pytest.param("\x1f", id="unit-separator-control-character"),
        pytest.param("(", id="opening-parenthesis"),
        pytest.param(")", id="closing-parenthesis"),
        pytest.param("\x7f", id="delete-control-character"),
        pytest.param("\u00a0", id="non-breaking-space"),
        pytest.param("\u2003", id="em-space"),
        pytest.param("\x80", id="non-ascii-boundary"),
        pytest.param("é", id="non-ascii-latin-character"),
        pytest.param("中", id="non-ascii-cjk-character"),
        pytest.param("😀", id="non-ascii-emoji"),
    ],
)
def test_client_library_metadata_rejects_invalid_characters(
    field_name, invalid_character
):
    value = f"valid{invalid_character}value"

    with pytest.raises(ValueError) as error:
        GlideClientConfiguration(addresses=[], **{field_name: value})

    assert str(error.value) == (
        f"{field_name} must contain only printable ASCII characters from '!' "
        "through '~', excluding '(' and ')'"
    )


def test_default_client_config():
    config = BaseClientConfiguration([])
    assert len(config.addresses) == 0
    assert config.read_from.value == ProtobufReadFrom.Primary
    assert config.use_tls is False
    assert config.client_name is None


def test_convert_to_protobuf():
    config = BaseClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=True,
        read_from=ReadFrom.PREFER_REPLICA,
        client_name="TEST_CLIENT_NAME",
    )
    request = config._create_a_protobuf_conn_request()
    assert isinstance(request, ConnectionRequest)
    assert request.addresses[0].host == "127.0.0.1"
    assert request.addresses[0].port == 6379
    assert request.tls_mode is TlsMode.SecureTls
    assert request.read_from == ProtobufReadFrom.PreferReplica
    assert request.client_name == "TEST_CLIENT_NAME"


@pytest.mark.parametrize(
    "socket_path", ["/run/valkey/valkey.sock", Path("/run/valkey/valkey.sock")]
)
def test_node_address_unix_socket_path(socket_path):
    address = NodeAddress(unix_socket_path=socket_path)
    assert address.unix_socket_path == os.fspath(socket_path)


@pytest.mark.parametrize(
    "request_factory",
    [_create_async_connection_request, _create_sync_connection_request],
)
def test_unix_socket_address_to_protobuf(request_factory):
    config = GlideClientConfiguration(
        [NodeAddress(unix_socket_path="/run/valkey/valkey.sock")]
    )
    request = request_factory(config)
    address = request.addresses[0]
    assert address.HasField("unix_socket_path")
    assert address.unix_socket_path == "/run/valkey/valkey.sock"
    # host and port are left unset so the core does not see a TCP address.
    assert address.host == ""
    assert address.port == 0


def test_tcp_address_to_protobuf_has_no_unix_socket_path():
    config = GlideClientConfiguration([NodeAddress("10.0.0.1", 6380)])
    address = config._create_a_protobuf_conn_request().addresses[0]
    assert not address.HasField("unix_socket_path")
    assert address.host == "10.0.0.1"
    assert address.port == 6380


def test_node_address_unix_socket_path_is_keyword_only():
    with pytest.raises(TypeError):
        NodeAddress("localhost", 6379, "/run/valkey/valkey.sock")  # type: ignore[misc]


def test_unix_socket_address_rejected_in_cluster_mode():
    config = GlideClusterClientConfiguration(
        [NodeAddress(unix_socket_path="/run/valkey/valkey.sock")]
    )
    with pytest.raises(ConfigurationError, match="cluster mode"):
        config._create_a_protobuf_conn_request(cluster_mode=True)


def test_unix_socket_address_rejected_with_tls():
    config = GlideClientConfiguration(
        [NodeAddress(unix_socket_path="/run/valkey/valkey.sock")], use_tls=True
    )
    with pytest.raises(ConfigurationError, match="TLS"):
        config._create_a_protobuf_conn_request()


def test_empty_unix_socket_path_is_sent_for_core_validation():
    # An explicitly empty path must reach the core (which rejects it) rather
    # than silently falling back to a TCP connection to localhost:6379.
    config = GlideClientConfiguration([NodeAddress(unix_socket_path="")])
    address = config._create_a_protobuf_conn_request().addresses[0]
    assert address.HasField("unix_socket_path")
    assert address.unix_socket_path == ""


def test_periodic_checks_interval_to_protobuf():
    config = GlideClusterClientConfiguration(
        [NodeAddress("127.0.0.1")],
    )
    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert not request.HasField("periodic_checks_disabled")
    assert not request.HasField("periodic_checks_manual_interval")

    config.periodic_checks = PeriodicChecksStatus.DISABLED
    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert request.HasField("periodic_checks_disabled")

    config.periodic_checks = PeriodicChecksManualInterval(30)
    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert request.periodic_checks_manual_interval.duration_in_sec == 30


def test_convert_config_with_azaffinity_to_protobuf():
    az = "us-east-1a"
    config = BaseClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=True,
        read_from=ReadFrom.AZ_AFFINITY,
        client_az=az,
    )
    request = config._create_a_protobuf_conn_request()
    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode is TlsMode.SecureTls
    assert request.read_from == ProtobufReadFrom.AZAffinity
    assert request.client_az == az


def test_convert_config_with_azaffinity_replicas_and_primary_to_protobuf():
    az = "us-east-1a"
    config = BaseClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=True,
        read_from=ReadFrom.AZ_AFFINITY_REPLICAS_AND_PRIMARY,
        client_az=az,
    )
    request = config._create_a_protobuf_conn_request()
    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode is TlsMode.SecureTls
    assert request.read_from == ProtobufReadFrom.AZAffinityReplicasAndPrimary
    assert request.client_az == az


def test_convert_config_with_azaffinity_all_nodes_to_protobuf():
    az = "us-east-1a"
    config = BaseClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=True,
        read_from=ReadFrom.AZ_AFFINITY_ALL_NODES,
        client_az=az,
    )
    request = config._create_a_protobuf_conn_request()
    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode is TlsMode.SecureTls
    assert request.read_from == ProtobufReadFrom.AZAffinityAllNodes
    assert request.client_az == az


@pytest.mark.parametrize(
    "read_from",
    [
        ReadFrom.AZ_AFFINITY,
        ReadFrom.AZ_AFFINITY_REPLICAS_AND_PRIMARY,
        ReadFrom.AZ_AFFINITY_ALL_NODES,
    ],
)
def test_whitespace_only_client_az_is_rejected_like_empty(read_from):
    def error_for(client_az):
        with pytest.raises(ValueError) as error:
            BaseClientConfiguration(
                [NodeAddress("127.0.0.1")], read_from=read_from, client_az=client_az
            )
        return str(error.value)

    assert error_for(" \t\n ") == error_for("")


def test_connection_timeout_in_protobuf_request():
    connection_timeout = 5000  # in milliseconds
    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")],
        advanced_config=AdvancedGlideClientConfiguration(connection_timeout),
    )
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.connection_timeout == connection_timeout

    config = GlideClusterClientConfiguration(
        [NodeAddress("127.0.0.1")],
        advanced_config=AdvancedGlideClusterClientConfiguration(connection_timeout),
    )
    request = config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(request, ConnectionRequest)
    assert request.connection_timeout == connection_timeout


def test_reconnect_strategy_in_protobuf_request():
    reconnect_strategy = BackoffStrategy(7, 69, 3, 18)
    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")],
        reconnect_strategy=reconnect_strategy,
    )
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert (
        request.connection_retry_strategy.number_of_retries
        == reconnect_strategy.num_of_retries
    )
    assert request.connection_retry_strategy.factor == reconnect_strategy.factor
    assert (
        request.connection_retry_strategy.exponent_base
        == reconnect_strategy.exponent_base
    )
    assert (
        request.connection_retry_strategy.jitter_percent
        == reconnect_strategy.jitter_percent
    )

    config = GlideClusterClientConfiguration(
        [NodeAddress("127.0.0.1")],
        reconnect_strategy=reconnect_strategy,
    )
    request = config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(request, ConnectionRequest)
    assert (
        request.connection_retry_strategy.number_of_retries
        == reconnect_strategy.num_of_retries
    )
    assert request.connection_retry_strategy.factor == reconnect_strategy.factor
    assert (
        request.connection_retry_strategy.exponent_base
        == reconnect_strategy.exponent_base
    )
    assert (
        request.connection_retry_strategy.jitter_percent
        == reconnect_strategy.jitter_percent
    )


def test_tls_insecure_in_protobuf_request():
    tls_conf = TlsAdvancedConfiguration(use_insecure_tls=True)

    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=False,
        advanced_config=AdvancedGlideClientConfiguration(tls_config=tls_conf),
    )
    with pytest.raises(ConfigurationError):
        config._create_a_protobuf_conn_request()

    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=True,
        advanced_config=AdvancedGlideClientConfiguration(tls_config=tls_conf),
    )
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode is TlsMode.InsecureTls

    config = GlideClusterClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=False,
        advanced_config=AdvancedGlideClusterClientConfiguration(tls_config=tls_conf),
    )
    with pytest.raises(ConfigurationError):
        config._create_a_protobuf_conn_request(cluster_mode=True)

    config = GlideClusterClientConfiguration(
        [NodeAddress("127.0.0.1")],
        use_tls=True,
        advanced_config=AdvancedGlideClusterClientConfiguration(tls_config=tls_conf),
    )
    request = config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode is TlsMode.InsecureTls


# Database ID configuration tests
def test_database_id_validation_in_base_config():
    """Test database_id validation in BaseClientConfiguration."""
    # Valid database_id values
    config = BaseClientConfiguration([NodeAddress("127.0.0.1")], database_id=0)
    assert config.database_id == 0

    config = BaseClientConfiguration([NodeAddress("127.0.0.1")], database_id=5)
    assert config.database_id == 5

    config = BaseClientConfiguration([NodeAddress("127.0.0.1")], database_id=15)
    assert config.database_id == 15

    # Test broader range of database IDs
    config = BaseClientConfiguration([NodeAddress("127.0.0.1")], database_id=100)
    assert config.database_id == 100

    config = BaseClientConfiguration([NodeAddress("127.0.0.1")], database_id=1000)
    assert config.database_id == 1000

    # None should be allowed (defaults to 0)
    config = BaseClientConfiguration([NodeAddress("127.0.0.1")], database_id=None)
    assert config.database_id is None


def test_database_id_in_standalone_config():
    """Test database_id configuration in GlideClientConfiguration."""
    config = GlideClientConfiguration([NodeAddress("127.0.0.1")], database_id=5)
    assert config.database_id == 5

    request = config._create_a_protobuf_conn_request()
    assert request.database_id == 5
    assert request.cluster_mode_enabled is False


def test_database_id_in_cluster_config():
    """Test database_id configuration in GlideClusterClientConfiguration."""
    config = GlideClusterClientConfiguration([NodeAddress("127.0.0.1")], database_id=3)
    assert config.database_id == 3

    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert request.database_id == 3
    assert request.cluster_mode_enabled is True


def test_database_id_default_behavior():
    """Test default database_id behavior (None/0)."""
    # Standalone config without database_id
    config = GlideClientConfiguration([NodeAddress("127.0.0.1")])
    assert config.database_id is None

    request = config._create_a_protobuf_conn_request()
    # When database_id is None, it should be 0 in protobuf (default value)
    assert request.database_id == 0

    # Cluster config without database_id
    config = GlideClusterClientConfiguration([NodeAddress("127.0.0.1")])
    assert config.database_id is None

    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    # When database_id is None, it should be 0 in protobuf (default value)
    assert request.database_id == 0


def test_database_id_protobuf_inclusion():
    """Test that database_id is properly included in protobuf when set."""
    # Test with database_id = 0 (should be included)
    config = GlideClientConfiguration([NodeAddress("127.0.0.1")], database_id=0)
    request = config._create_a_protobuf_conn_request()
    assert request.database_id == 0

    # Test with database_id = 5 (should be included)
    config = GlideClientConfiguration([NodeAddress("127.0.0.1")], database_id=5)
    request = config._create_a_protobuf_conn_request()
    assert request.database_id == 5

    # Test with database_id = None (should default to 0)
    config = GlideClientConfiguration([NodeAddress("127.0.0.1")])
    request = config._create_a_protobuf_conn_request()
    assert request.database_id == 0


def test_refresh_topology_from_initial_nodes_in_cluster_config():
    """Test refresh_topology_from_initial_nodes configuration in GlideClusterClientConfiguration."""
    config = GlideClusterClientConfiguration(
        [NodeAddress("127.0.0.1")],
        advanced_config=AdvancedGlideClusterClientConfiguration(
            refresh_topology_from_initial_nodes=True
        ),
    )
    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert request.refresh_topology_from_initial_nodes is True


# Test constants
TEST_ADDRESSES = [NodeAddress("127.0.0.1")]
TEST_CERT_DATA_1 = b"-----BEGIN CERTIFICATE-----\nMIIC1...\n-----END CERTIFICATE-----"
TEST_CERT_DATA_2 = b"-----BEGIN CERTIFICATE-----\nMIIC2...\n-----END CERTIFICATE-----"
TEST_CLIENT_CERT_DATA = (
    b"-----BEGIN CERTIFICATE-----\nMIIC3...\n-----END CERTIFICATE-----"
)
TEST_CLIENT_KEY_DATA = (
    b"-----BEGIN PRIVATE KEY-----\nMIIC4...\n-----END PRIVATE KEY-----"
)


def _build_standalone_config(tls_config=None):
    """Helper to build standalone client configuration."""
    return GlideClientConfiguration(
        TEST_ADDRESSES,
        use_tls=True,
        advanced_config=AdvancedGlideClientConfiguration(tls_config=tls_config),
    )


def _build_cluster_config(tls_config=None):
    """Helper to build cluster client configuration."""
    return GlideClusterClientConfiguration(
        TEST_ADDRESSES,
        use_tls=True,
        advanced_config=AdvancedGlideClusterClientConfiguration(tls_config=tls_config),
    )


# TLS Root Certificate Configuration Tests
def test_tls_root_certificates_with_custom_certs():
    """Test TLS configuration with custom root certificates."""
    tls_config = TlsAdvancedConfiguration(root_pem_cacerts=TEST_CERT_DATA_1)

    # Test standalone client
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.SecureTls
    assert len(request.root_certs) == 1
    assert request.root_certs[0] == TEST_CERT_DATA_1

    # Test cluster client
    cluster_config = _build_cluster_config(tls_config)
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(cluster_request, ConnectionRequest)
    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert len(cluster_request.root_certs) == 1
    assert cluster_request.root_certs[0] == TEST_CERT_DATA_1


def test_tls_root_certificates_with_none():
    """Test TLS configuration with None root certificates (uses platform verifier)."""
    tls_config = TlsAdvancedConfiguration(root_pem_cacerts=None)

    # Test standalone client
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.SecureTls
    assert len(request.root_certs) == 0  # Should not be set

    # Test cluster client
    cluster_config = _build_cluster_config(tls_config)
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(cluster_request, ConnectionRequest)
    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert len(cluster_request.root_certs) == 0  # Should not be set


def test_tls_root_certificates_with_empty_bytes():
    """Test that empty bytes (non-None but length 0) raises ConfigurationError."""
    empty_certs = b""
    tls_config = TlsAdvancedConfiguration(root_pem_cacerts=empty_certs)

    # Test standalone client
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "root_pem_cacerts cannot be an empty bytes object" in str(exc_info.value)

    # Test cluster client
    cluster_config = _build_cluster_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        cluster_config._create_a_protobuf_conn_request(cluster_mode=True)
    assert "root_pem_cacerts cannot be an empty bytes object" in str(exc_info.value)


def test_tls_root_certificates_without_advanced_config():
    """Test that TLS works without advanced config (uses platform verifier)."""
    # Test standalone client
    config = GlideClientConfiguration(
        TEST_ADDRESSES,
        use_tls=True,
    )
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.SecureTls
    assert len(request.root_certs) == 0  # Should use platform verifier

    # Test cluster client
    cluster_config = GlideClusterClientConfiguration(
        TEST_ADDRESSES,
        use_tls=True,
    )
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(cluster_request, ConnectionRequest)
    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert len(cluster_request.root_certs) == 0  # Should use platform verifier


def test_tls_root_certificates_with_multiple_certs():
    """Test TLS configuration with multiple certificates (concatenated PEM)."""
    multi_cert_data = TEST_CERT_DATA_1 + TEST_CERT_DATA_2

    tls_config = TlsAdvancedConfiguration(root_pem_cacerts=multi_cert_data)

    # Test standalone client
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.SecureTls
    assert len(request.root_certs) == 1
    assert request.root_certs[0] == multi_cert_data

    # Test cluster client
    cluster_config = _build_cluster_config(tls_config)
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(cluster_request, ConnectionRequest)
    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert len(cluster_request.root_certs) == 1
    assert cluster_request.root_certs[0] == multi_cert_data


def test_tls_root_certificates_with_insecure_tls():
    """Test that root certificates can be combined with insecure TLS."""
    tls_config = TlsAdvancedConfiguration(
        use_insecure_tls=True, root_pem_cacerts=TEST_CERT_DATA_1
    )

    # Test standalone client
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.InsecureTls
    assert len(request.root_certs) == 1
    assert request.root_certs[0] == TEST_CERT_DATA_1


def test_load_root_certificates_from_file_success(tmp_path):
    """Test loading certificates from a file successfully."""
    from glide_shared.config import load_root_certificates_from_file

    # Create a temporary certificate file
    cert_path = tmp_path / "test-cert.pem"
    cert_content = b"-----BEGIN CERTIFICATE-----\nMIIC...\n-----END CERTIFICATE-----"
    cert_path.write_bytes(cert_content)

    # Load the certificate
    loaded_cert = load_root_certificates_from_file(str(cert_path))
    assert loaded_cert == cert_content


def test_load_root_certificates_from_file_not_found():
    """Test loading certificates from a non-existent file."""
    from glide_shared.config import load_root_certificates_from_file

    with pytest.raises(FileNotFoundError) as exc_info:
        load_root_certificates_from_file("/nonexistent/path/cert.pem")
    assert "Certificate file not found" in str(exc_info.value)


def test_load_root_certificates_from_file_empty(tmp_path):
    """Test loading certificates from an empty file."""
    from glide_shared.config import load_root_certificates_from_file

    # Create an empty certificate file
    cert_path = tmp_path / "empty-cert.pem"
    cert_path.write_bytes(b"")

    with pytest.raises(ConfigurationError) as exc_info:
        load_root_certificates_from_file(str(cert_path))
    assert "Certificate file is empty" in str(exc_info.value)


def test_load_root_certificates_from_file_multiple_certs(tmp_path):
    """Test loading multiple certificates from a file."""
    from glide_shared.config import load_root_certificates_from_file

    # Create a file with multiple certificates
    cert_path = tmp_path / "multi-cert.pem"
    multi_cert_content = TEST_CERT_DATA_1 + TEST_CERT_DATA_2
    cert_path.write_bytes(multi_cert_content)

    # Load the certificates
    loaded_certs = load_root_certificates_from_file(str(cert_path))
    assert loaded_certs == multi_cert_content


def test_load_root_certificates_integration(tmp_path):
    """Integration test: Load certificate and use it in configuration."""
    from glide_shared.config import load_root_certificates_from_file

    # Create a temporary certificate file
    cert_path = tmp_path / "ca-cert.pem"
    cert_path.write_bytes(TEST_CERT_DATA_1)

    # Load certificate
    certs = load_root_certificates_from_file(str(cert_path))

    # Use in standalone configuration
    tls_config = TlsAdvancedConfiguration(root_pem_cacerts=certs)
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert request.tls_mode == TlsMode.SecureTls
    assert len(request.root_certs) == 1
    assert request.root_certs[0] == TEST_CERT_DATA_1

    # Use in cluster configuration
    cluster_tls_config = TlsAdvancedConfiguration(root_pem_cacerts=certs)
    cluster_config = _build_cluster_config(cluster_tls_config)
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert len(cluster_request.root_certs) == 1
    assert cluster_request.root_certs[0] == TEST_CERT_DATA_1


def test_tls_client_auth():
    """Test TLS configuration with custom client certificates."""
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
    )

    # Test standalone client
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.SecureTls
    assert request.client_cert == TEST_CLIENT_CERT_DATA
    assert request.client_key == TEST_CLIENT_KEY_DATA

    # Test cluster client
    cluster_config = _build_cluster_config(tls_config)
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(cluster_request, ConnectionRequest)
    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert cluster_request.client_cert == TEST_CLIENT_CERT_DATA
    assert cluster_request.client_key == TEST_CLIENT_KEY_DATA


def test_tls_client_auth_none():
    """Test TLS configuration with custom client certificates."""
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=None,
        client_key_pem=None,
    )

    # Test standalone client
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert isinstance(request, ConnectionRequest)
    assert request.tls_mode == TlsMode.SecureTls
    assert request.client_cert == b""
    assert request.client_key == b""

    # Test cluster client
    cluster_config = _build_cluster_config(tls_config)
    cluster_request = cluster_config._create_a_protobuf_conn_request(cluster_mode=True)

    assert isinstance(cluster_request, ConnectionRequest)
    assert cluster_request.tls_mode == TlsMode.SecureTls
    assert cluster_request.client_cert == b""
    assert cluster_request.client_key == b""


def test_load_client_certificate_from_file_success(tmp_path):
    """Test loading certificates from a file successfully."""
    from glide_shared.config import load_client_certificate_from_file

    # Create a temporary certificate file
    cert_path = tmp_path / "test-cert.pem"
    cert_content = TEST_CLIENT_CERT_DATA
    cert_path.write_bytes(cert_content)

    # Load the certificate
    loaded_cert = load_client_certificate_from_file(str(cert_path))
    assert loaded_cert == cert_content


def test_load_client_certificate_from_file_not_found():
    """Test loading certificates from a non-existent file."""
    from glide_shared.config import load_client_certificate_from_file

    with pytest.raises(FileNotFoundError) as exc_info:
        load_client_certificate_from_file("/nonexistent/path/cert.pem")
    assert "Client certificate file not found" in str(exc_info.value)


def test_load_client_certificate_from_file_empty(tmp_path):
    """Test loading certificates from an empty file."""
    from glide_shared.config import load_client_certificate_from_file

    # Create an empty certificate file
    cert_path = tmp_path / "empty-cert.pem"
    cert_path.write_bytes(b"")

    with pytest.raises(ConfigurationError) as exc_info:
        load_client_certificate_from_file(str(cert_path))
    assert "Client certificate file is empty" in str(exc_info.value)


def test_load_client_key_from_file_success(tmp_path):
    """Test loading certificates from a file successfully."""
    from glide_shared.config import load_client_key_from_file

    # Create a temporary key file
    cert_path = tmp_path / "test-key.pem"
    cert_content = TEST_CLIENT_KEY_DATA
    cert_path.write_bytes(cert_content)

    # Load the key
    loaded_cert = load_client_key_from_file(str(cert_path))
    assert loaded_cert == cert_content


def test_load_client_key_from_file_not_found():
    """Test loading certificates from a non-existent file."""
    from glide_shared.config import load_client_key_from_file

    with pytest.raises(FileNotFoundError) as exc_info:
        load_client_key_from_file("/nonexistent/path/key.pem")
    assert "Client key file not found" in str(exc_info.value)


def test_load_client_key_from_file_empty(tmp_path):
    """Test loading certificates from an empty file."""
    from glide_shared.config import load_client_key_from_file

    # Create an empty key file
    cert_path = tmp_path / "empty-key.pem"
    cert_path.write_bytes(b"")

    with pytest.raises(ConfigurationError) as exc_info:
        load_client_key_from_file(str(cert_path))
    assert "Client key file is empty" in str(exc_info.value)


def test_tls_configuration_client_cert_key_consistency():
    # No cert/key: construction succeeds.
    AdvancedBaseClientConfiguration(tls_config=TlsAdvancedConfiguration())

    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=b"nonempty", client_key_pem=None
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "client_cert_pem and client_key_pem must be provided together" in str(
        exc_info.value
    )

    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=None, client_key_pem=b"nonempty"
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "client_cert_pem and client_key_pem must be provided together" in str(
        exc_info.value
    )


# -------- Path-based mTLS with automatic client cert/key reload --------


def _write_cert_key(tmp_path):
    cert_path = tmp_path / "client-cert.pem"
    key_path = tmp_path / "client-key.pem"
    cert_path.write_bytes(TEST_CLIENT_CERT_DATA)
    key_path.write_bytes(TEST_CLIENT_KEY_DATA)
    return cert_path, key_path


def test_tls_path_based_mtls_defaults_to_core_reload(tmp_path):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=str(cert_path),
        client_key_path=str(key_path),
    )

    for build in (_build_standalone_config, _build_cluster_config):
        config = build(tls_config)
        request = (
            config._create_a_protobuf_conn_request(cluster_mode=True)
            if build is _build_cluster_config
            else config._create_a_protobuf_conn_request()
        )
        assert request.client_cert_path == str(cert_path)
        assert request.client_key_path == str(key_path)
        assert request.HasField("cert_reload")
        assert request.cert_reload.enabled is True
        assert not request.cert_reload.HasField("interval_seconds")
        # Path-based must NOT populate byte-based fields.
        assert request.client_cert == b""
        assert request.client_key == b""


def test_tls_path_based_mtls_with_explicit_interval(tmp_path):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=str(cert_path),
        client_key_path=str(key_path),
        cert_reload_interval_seconds=120,
    )
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert request.HasField("cert_reload")
    assert request.cert_reload.enabled is True
    assert request.cert_reload.HasField("interval_seconds")
    assert request.cert_reload.interval_seconds == 120


def test_tls_path_based_mtls_accepts_pathlib_and_preserves_input(tmp_path):
    from pathlib import Path

    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=Path(cert_path),
        client_key_path=Path(key_path),
    )
    # Normalization is deferred to protobuf creation, so the public attributes
    # reflect exactly what the user passed in.
    assert tls_config.client_cert_path == Path(cert_path)
    assert tls_config.client_key_path == Path(key_path)

    # The built request normalizes the paths to `str`.
    request = _build_standalone_config(tls_config)._create_a_protobuf_conn_request()
    assert request.client_cert_path == str(cert_path)
    assert request.client_key_path == str(key_path)


def test_tls_path_based_mtls_missing_key_path(tmp_path):
    cert_path, _ = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(client_cert_path=str(cert_path))
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "must be provided together" in str(exc_info.value)


def test_tls_path_based_mtls_missing_cert_path(tmp_path):
    _, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(client_key_path=str(key_path))
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "must be provided together" in str(exc_info.value)


def test_tls_path_based_and_byte_based_mutually_exclusive(tmp_path):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
        client_cert_path=str(cert_path),
        client_key_path=str(key_path),
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "mutually exclusive" in str(exc_info.value)


def test_tls_cert_reload_interval_requires_paths():
    tls_config = TlsAdvancedConfiguration(cert_reload_interval_seconds=60)
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "may only be set when path-based mTLS is configured" in str(exc_info.value)


def test_tls_cert_reload_interval_rejected_with_byte_based_mtls():
    # Byte-based mTLS never reloads, so an interval here is an error rather than
    # something to drop silently.
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
        cert_reload_interval_seconds=60,
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "may only be set when path-based mTLS is configured" in str(exc_info.value)


@pytest.mark.parametrize("interval", [0, -1])
def test_tls_cert_reload_interval_rejects_non_positive_with_paths(tmp_path, interval):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=str(cert_path),
        client_key_path=str(key_path),
        cert_reload_interval_seconds=interval,
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "must be positive" in str(exc_info.value)


@pytest.mark.parametrize("interval", [2**32])
def test_tls_cert_reload_interval_out_of_range(tmp_path, interval):
    # A value too large for a uint32 never reaches the core, so reject it here.
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=str(cert_path),
        client_key_path=str(key_path),
        cert_reload_interval_seconds=interval,
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError) as exc_info:
        config._create_a_protobuf_conn_request()
    assert "must be a positive integer no greater than" in str(exc_info.value)


def test_tls_cert_reload_interval_accepts_max_uint32(tmp_path):
    # The bound is inclusive: max uint32 is accepted, max+1 is not.
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=str(cert_path),
        client_key_path=str(key_path),
        cert_reload_interval_seconds=2**32 - 1,
    )
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()
    assert request.HasField("cert_reload")
    assert request.cert_reload.enabled is True
    assert request.cert_reload.HasField("interval_seconds")
    assert request.cert_reload.interval_seconds == 2**32 - 1


def test_tls_byte_based_mtls_ok():
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
        root_pem_cacerts=TEST_CERT_DATA_1,
    )
    assert tls_config.client_cert_pem == TEST_CLIENT_CERT_DATA
    assert tls_config.client_key_pem == TEST_CLIENT_KEY_DATA
    assert tls_config.root_pem_cacerts == TEST_CERT_DATA_1
    assert tls_config.client_cert_path is None
    assert tls_config.client_key_path is None
    assert tls_config.cert_reload_interval_seconds is None

    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()
    assert request.client_cert == TEST_CLIENT_CERT_DATA
    assert request.client_key == TEST_CLIENT_KEY_DATA
    assert not request.HasField("cert_reload")


def test_tls_path_based_mtls_reload_ok(tmp_path):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=cert_path,
        client_key_path=key_path,
        cert_reload_interval_seconds=90,
        root_pem_cacerts=TEST_CERT_DATA_1,
    )
    # Deferred normalization: the public attributes preserve the user's input.
    assert tls_config.client_cert_path == cert_path
    assert tls_config.client_key_path == key_path
    assert tls_config.cert_reload_interval_seconds == 90
    assert tls_config.root_pem_cacerts == TEST_CERT_DATA_1
    assert tls_config.client_cert_pem is None
    assert tls_config.client_key_pem is None

    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()
    assert request.client_cert_path == str(cert_path)
    assert request.client_key_path == str(key_path)
    assert request.cert_reload.enabled is True
    assert request.cert_reload.interval_seconds == 90


def test_tls_path_based_mtls_omitted_interval_defaults_to_core_reload(tmp_path):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=cert_path,
        client_key_path=key_path,
    )
    assert tls_config.cert_reload_interval_seconds is None

    request = _build_standalone_config(tls_config)._create_a_protobuf_conn_request()
    assert request.cert_reload.enabled is True
    assert not request.cert_reload.HasField("interval_seconds")


def test_load_client_certificate_and_key_from_file_success(tmp_path):
    from glide_shared.config import load_client_certificate_and_key_from_file

    cert_path = tmp_path / "client-cert.pem"
    key_path = tmp_path / "client-key.pem"
    cert_path.write_bytes(TEST_CLIENT_CERT_DATA)
    key_path.write_bytes(TEST_CLIENT_KEY_DATA)

    cert, key = load_client_certificate_and_key_from_file(cert_path, key_path)
    assert cert == TEST_CLIENT_CERT_DATA
    assert key == TEST_CLIENT_KEY_DATA


def test_load_client_certificate_and_key_from_file_missing_cert(tmp_path):
    from glide_shared.config import load_client_certificate_and_key_from_file

    key_path = tmp_path / "client-key.pem"
    key_path.write_bytes(TEST_CLIENT_KEY_DATA)
    with pytest.raises(FileNotFoundError) as exc_info:
        load_client_certificate_and_key_from_file(
            tmp_path / "missing-cert.pem", key_path
        )
    assert "Client certificate file not found" in str(exc_info.value)


def test_load_client_certificate_and_key_from_file_empty_key(tmp_path):
    from glide_shared.config import load_client_certificate_and_key_from_file

    cert_path = tmp_path / "client-cert.pem"
    cert_path.write_bytes(TEST_CLIENT_CERT_DATA)
    key_path = tmp_path / "client-key.pem"
    key_path.write_bytes(b"")
    with pytest.raises(ConfigurationError) as exc_info:
        load_client_certificate_and_key_from_file(cert_path, key_path)
    assert "Client key file is empty" in str(exc_info.value)


def test_tls_byte_based_still_emits_no_reload_config():
    """Byte-based mTLS remains static: no cert_reload field on the request."""
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
    )
    config = _build_standalone_config(tls_config)
    request = config._create_a_protobuf_conn_request()

    assert request.client_cert == TEST_CLIENT_CERT_DATA
    assert request.client_key == TEST_CLIENT_KEY_DATA
    assert not request.HasField("cert_reload")
    assert request.client_cert_path == ""
    assert request.client_key_path == ""


# -------- byte-based mTLS: negative cases + forwarding --------


def test_tls_byte_based_mtls_empty_cert():
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=b"",
        client_key_pem=TEST_CLIENT_KEY_DATA,
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError, match="client_cert_pem"):
        config._create_a_protobuf_conn_request()


def test_tls_byte_based_mtls_empty_key():
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=b"",
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError, match="client_key_pem"):
        config._create_a_protobuf_conn_request()


def test_tls_byte_based_mtls_forwards_use_insecure_tls():
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
        use_insecure_tls=True,
    )
    assert tls_config.use_insecure_tls is True

    request = _build_standalone_config(tls_config)._create_a_protobuf_conn_request()
    assert request.tls_mode == TlsMode.InsecureTls
    assert request.client_cert == TEST_CLIENT_CERT_DATA
    assert request.client_key == TEST_CLIENT_KEY_DATA


# -------- path-based mTLS reload: negative cases + forwarding --------


def test_tls_path_based_mtls_forwards_root_pem_cacerts(tmp_path):
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_path=cert_path,
        client_key_path=key_path,
        root_pem_cacerts=TEST_CERT_DATA_1,
    )
    assert tls_config.root_pem_cacerts == TEST_CERT_DATA_1

    request = _build_standalone_config(tls_config)._create_a_protobuf_conn_request()
    assert len(request.root_certs) == 1
    assert request.root_certs[0] == TEST_CERT_DATA_1


# -------- load_client_certificate_and_key_from_file: negative cases --------


def test_load_client_certificate_and_key_from_file_missing_key(tmp_path):
    from glide_shared.config import load_client_certificate_and_key_from_file

    cert_path = tmp_path / "client-cert.pem"
    cert_path.write_bytes(TEST_CLIENT_CERT_DATA)
    missing_key = tmp_path / "missing-key.pem"
    with pytest.raises(FileNotFoundError) as exc_info:
        load_client_certificate_and_key_from_file(cert_path, missing_key)
    assert "Client key file not found" in str(exc_info.value)
    assert str(missing_key) in str(exc_info.value)


def test_load_client_certificate_and_key_from_file_empty_cert(tmp_path):
    from glide_shared.config import load_client_certificate_and_key_from_file

    cert_path = tmp_path / "client-cert.pem"
    cert_path.write_bytes(b"")
    key_path = tmp_path / "client-key.pem"
    key_path.write_bytes(TEST_CLIENT_KEY_DATA)
    with pytest.raises(ConfigurationError) as exc_info:
        load_client_certificate_and_key_from_file(cert_path, key_path)
    assert "Client certificate file is empty" in str(exc_info.value)
    assert str(cert_path) in str(exc_info.value)


@pytest.mark.skipif(
    os.name == "nt" or os.geteuid() == 0,
    reason="chmod 0o000 does not restrict root or Windows",
)
def test_load_client_certificate_and_key_from_file_unreadable_key(tmp_path):
    from glide_shared.config import load_client_certificate_and_key_from_file

    cert_path = tmp_path / "client-cert.pem"
    cert_path.write_bytes(TEST_CLIENT_CERT_DATA)
    key_path = tmp_path / "client-key.pem"
    key_path.write_bytes(TEST_CLIENT_KEY_DATA)
    os.chmod(key_path, 0o000)
    try:
        with pytest.raises(ConfigurationError) as exc_info:
            load_client_certificate_and_key_from_file(cert_path, key_path)
        assert "client key" in str(exc_info.value).lower()
        assert str(key_path) in str(exc_info.value)
    finally:
        os.chmod(key_path, 0o600)


# -------- recovered pre-reshape coverage: empty byte PEM inputs --------


def test_tls_client_cert_pem_empty_bytes_rejected():
    """Empty client_cert_pem bytes must be rejected when the request is built."""
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=b"",
        client_key_pem=TEST_CLIENT_KEY_DATA,
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError, match="client_cert_pem must not be empty"):
        config._create_a_protobuf_conn_request()


def test_tls_client_key_pem_empty_bytes_rejected():
    """Empty client_key_pem bytes must be rejected when the request is built."""
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=b"",
    )
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError, match="client_key_pem must not be empty"):
        config._create_a_protobuf_conn_request()


def test_tls_mutation_after_construction_rejected(tmp_path):
    """Post-construction mutation is caught the next time the request is built."""
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
    )
    # Break the pairing invariant after construction.
    tls_config.client_key_pem = None
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError, match="client_cert_pem and client_key_pem"):
        config._create_a_protobuf_conn_request()


def test_tls_mixed_mode_after_construction_rejected(tmp_path):
    """Post-construction mutation into a mixed byte/path config is caught the next time the request is built."""
    cert_path, key_path = _write_cert_key(tmp_path)
    tls_config = TlsAdvancedConfiguration(
        client_cert_pem=TEST_CLIENT_CERT_DATA,
        client_key_pem=TEST_CLIENT_KEY_DATA,
    )
    tls_config.client_cert_path = str(cert_path)
    tls_config.client_key_path = str(key_path)
    config = _build_standalone_config(tls_config)
    with pytest.raises(ConfigurationError, match="mutually exclusive"):
        config._create_a_protobuf_conn_request()


def test_tcp_nodelay_default_value():
    """Test that tcp_nodelay defaults to None (not set)."""
    standalone_config = AdvancedGlideClientConfiguration()
    assert standalone_config.tcp_nodelay is None

    cluster_config = AdvancedGlideClusterClientConfiguration()
    assert cluster_config.tcp_nodelay is None


def test_tcp_nodelay_in_protobuf_request():
    """Test that tcp_nodelay is correctly set in protobuf request."""
    # Test with True
    config_true = GlideClientConfiguration(
        addresses=[NodeAddress("localhost", 6379)],
        advanced_config=AdvancedGlideClientConfiguration(tcp_nodelay=True),
    )
    request_true = config_true._create_a_protobuf_conn_request()
    assert request_true.tcp_nodelay is True

    # Test with False
    config_false = GlideClientConfiguration(
        addresses=[NodeAddress("localhost", 6379)],
        advanced_config=AdvancedGlideClientConfiguration(tcp_nodelay=False),
    )
    request_false = config_false._create_a_protobuf_conn_request()
    assert request_false.tcp_nodelay is False

    # Test default (None - not set in protobuf)
    config_default = GlideClientConfiguration(
        addresses=[NodeAddress("localhost", 6379)],
        advanced_config=AdvancedGlideClientConfiguration(),
    )
    request_default = config_default._create_a_protobuf_conn_request()
    assert not request_default.HasField("tcp_nodelay")


def test_recovery_requests_queue_size_in_proto():
    """Verify recovery_requests_queue_size is accepted and mapped to the proto request."""
    # Default: not set — field should be absent (HasField returns False)
    config = GlideClusterClientConfiguration([NodeAddress("localhost", 6379)])
    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert not request.HasField("recovery_requests_queue_size")

    # Custom value
    config_custom = GlideClusterClientConfiguration(
        [NodeAddress("localhost", 6379)],
        recovery_requests_queue_size=500,
    )
    request_custom = config_custom._create_a_protobuf_conn_request(cluster_mode=True)
    assert request_custom.recovery_requests_queue_size == 500


# Client-side cache tracking prefix tests
def test_client_side_cache_in_protobuf_request_without_tracking_prefix():
    """Without a prefix the protobuf field is left unset, not sent as empty."""
    cache = ClientSideCache.create(
        max_cache_kb=1024, entry_ttl_ms=0, server_assisted=True
    )
    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")], client_side_cache=cache
    )
    request = config._create_a_protobuf_conn_request()

    assert request.client_side_cache.cache_id == cache.cache_id
    assert request.client_side_cache.server_assisted is True
    assert request.client_side_cache.HasField("tracking_prefix") is False


@pytest.mark.parametrize(
    "prefix, encoded",
    [
        ("xxx:", b"xxx:"),
        (b"xxx:", b"xxx:"),
        ("é:", b"\xc3\xa9:"),
        (b"\xff\xfe:", b"\xff\xfe:"),
    ],
    ids=["str", "bytes", "non_ascii_str", "non_utf8_bytes"],
)
def test_client_side_cache_tracking_prefix_in_protobuf_request(prefix, encoded):
    """A str prefix is sent UTF-8 encoded and a bytes prefix is sent unchanged."""
    cache = ClientSideCache.create(
        max_cache_kb=1024, entry_ttl_ms=0, server_assisted=True, tracking_prefix=prefix
    )
    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")], client_side_cache=cache
    )
    request = config._create_a_protobuf_conn_request()

    assert request.client_side_cache.HasField("tracking_prefix")
    assert request.client_side_cache.tracking_prefix == encoded


def test_client_side_cache_tracking_prefix_rules_are_left_to_the_core():
    """Python forwards an empty prefix, or one without ``server_assisted``, untouched:
    the core owns those rules and rejects them when the client is created."""
    empty = ClientSideCache.create(
        max_cache_kb=1024, entry_ttl_ms=0, server_assisted=True, tracking_prefix=""
    )
    request = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")], client_side_cache=empty
    )._create_a_protobuf_conn_request()
    assert request.client_side_cache.HasField("tracking_prefix")
    assert request.client_side_cache.tracking_prefix == b""

    unassisted = ClientSideCache.create(
        max_cache_kb=1024, entry_ttl_ms=0, tracking_prefix="xxx:"
    )
    request = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")], client_side_cache=unassisted
    )._create_a_protobuf_conn_request()
    assert request.client_side_cache.server_assisted is False
    assert request.client_side_cache.tracking_prefix == b"xxx:"


def test_client_side_cache_tracking_prefix_rejects_other_types():
    """Only str and bytes are accepted, on construction and when set afterwards."""
    with pytest.raises(TypeError, match="tracking_prefix must be a str or bytes"):
        ClientSideCache.create(
            max_cache_kb=1024,
            entry_ttl_ms=0,
            server_assisted=True,
            tracking_prefix=123,  # type: ignore[arg-type]
        )

    # The dataclass is mutable, so the type is checked again when the request is built.
    cache = ClientSideCache.create(
        max_cache_kb=1024, entry_ttl_ms=0, server_assisted=True
    )
    cache.tracking_prefix = bytearray(b"xxx:")  # type: ignore[assignment]
    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1")], client_side_cache=cache
    )
    with pytest.raises(TypeError, match="tracking_prefix must be a str or bytes"):
        config._create_a_protobuf_conn_request()


def test_client_tracking_info_parser_keeps_non_utf8_prefix():
    """A non-UTF-8 prefix is decoded with surrogateescape and round-trips to bytes."""
    prefix = b"\xff\xfe:"
    info = _parse_client_tracking_info(
        {b"flags": [b"on", b"bcast"], b"redirect": 0, b"prefixes": [prefix, b"xxx:"]}
    )
    assert info.flags == {"on", "bcast"}
    assert info.redirect == 0
    assert "xxx:" in info.prefixes
    (raw,) = info.prefixes - {"xxx:"}
    assert raw.encode("utf-8", "surrogateescape") == prefix


def test_connection_error_class_maps_only_configuration_type():
    # 1 is ConnectionErrorType::Configuration in ffi/src/lib.rs.
    assert get_connection_error_class(1) is ConfigurationError
    assert get_connection_error_class(0) is ClosingError
    assert get_connection_error_class(0, default=RuntimeError) is RuntimeError
    assert get_connection_error_class(1, default=RuntimeError) is ConfigurationError


@pytest.mark.parametrize(
    "configured,expected",
    [(None, False), (False, False), (True, True)],
)
def test_search_coordinator_in_protobuf_request(configured, expected):
    addresses = [NodeAddress("127.0.0.1")]
    config = (
        GlideClusterClientConfiguration(addresses)
        if configured is None
        else GlideClusterClientConfiguration(addresses, search_coordinator=configured)
    )
    request = config._create_a_protobuf_conn_request(cluster_mode=True)
    assert request.search_coordinator is expected
