# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

from __future__ import annotations

import os
from dataclasses import dataclass
from enum import Enum, IntEnum
from typing import (
    Any,
    Awaitable,
    Callable,
    Dict,
    List,
    Optional,
    Protocol,
    Set,
    Tuple,
    Union,
)

from glide_shared.cache import ClientSideCache
from glide_shared.commands.core_options import PubSubMsg
from glide_shared.exceptions import ConfigurationError
from glide_shared.protobuf.connection_request_pb2 import (
    ClientCertReloadConfig as ProtobufClientCertReloadConfig,
)
from glide_shared.protobuf.connection_request_pb2 import (
    CompressionBackend as ProtobufCompressionBackend,
)
from glide_shared.protobuf.connection_request_pb2 import (
    CompressionConfig as ProtobufCompressionConfig,
)
from glide_shared.protobuf.connection_request_pb2 import (
    ConnectionRequest,
)
from glide_shared.protobuf.connection_request_pb2 import (
    NodeDiscoveryMode as ProtobufNodeDiscoveryMode,
)
from glide_shared.protobuf.connection_request_pb2 import (
    ProtocolVersion as SentProtocolVersion,
)
from glide_shared.protobuf.connection_request_pb2 import (
    RdmaConfig as ProtobufRdmaConfig,
)
from glide_shared.protobuf.connection_request_pb2 import ReadFrom as ProtobufReadFrom
from glide_shared.protobuf.connection_request_pb2 import (
    TlsMode,
)

# A filesystem path argument: a plain ``str`` or any ``os.PathLike[str]``
# (for example ``pathlib.Path``).
StrPath = Union[str, os.PathLike[str]]

# Largest value that fits in an unsigned 32-bit protobuf field. Reused by
# validators that need to bound a value to the uint32 wire range.
MAX_UINT32 = 2**32 - 1


class NodeAddress:
    """
    Represents the address of a node, either a TCP host and port or a Unix domain socket.

    Attributes:
        host (str): The server host. Defaults to "localhost".
        port (int): The server port. Defaults to 6379.
        unix_socket_path (Optional[StrPath]): Absolute path of the server's Unix domain socket.
            When set, ``host`` and ``port`` are ignored. Standalone clients only, without TLS.
            For example::

                NodeAddress(unix_socket_path="/run/valkey/valkey.sock")
    """

    def __init__(
        self,
        host: str = "localhost",
        port: int = 6379,
        *,
        unix_socket_path: Optional[StrPath] = None,
    ):
        self.host = host
        self.port = port
        self.unix_socket_path = (
            None if unix_socket_path is None else os.fspath(unix_socket_path)
        )


class AddressResolver(Protocol):
    """
    A callback protocol for resolving server addresses before connection.

    When provided to a client configuration, this callback is invoked for each
    configured address during connection establishment and during cluster topology
    refreshes. The callback receives the configured host and port, and should return
    the actual host and port to use for the connection.

    Use cases:
        - Custom DNS resolution for service discovery
        - Address translation for proxy setups
        - Dynamic endpoint resolution for cloud environments

    Note:
        The resolver must be thread-safe and should avoid blocking operations,
        as it may be called from multiple threads during connection and topology refresh.
        If the resolver raises an exception, the original address will be used as a fallback.

    Example::

        def my_resolver(host: str, port: int) -> Tuple[str, int]:
            # Custom resolution logic
            resolved_host = my_dns_resolver.resolve(host)
            return (resolved_host, port)

        config = GlideClientConfiguration(
            addresses=[NodeAddress("my-service", 6379)],
            address_resolver=my_resolver,
        )
    """

    def __call__(self, host: str, port: int) -> Tuple[str, int]:
        """
        Resolve the given host and port to the actual connection address.

        Args:
            host (str): The configured host name or IP address.
            port (int): The configured port number.

        Returns:
            Tuple[str, int]: A tuple of (resolved_host, resolved_port) to use for connection.
        """
        ...


class ReadFrom(Enum):
    """
    Represents the client's read from strategy.
    """

    PRIMARY = ProtobufReadFrom.Primary
    """
    Always get from primary, in order to get the freshest data.
    """
    PREFER_REPLICA = ProtobufReadFrom.PreferReplica
    """
    Spread the requests between all replicas in a round robin manner.
    If no replica is available, route the requests to the primary.
    """
    AZ_AFFINITY = ProtobufReadFrom.AZAffinity
    """
    Spread the read requests between replicas in the same client's AZ (Aviliablity zone) in a round robin manner,
    falling back to other replicas or the primary if needed
    """
    AZ_AFFINITY_REPLICAS_AND_PRIMARY = ProtobufReadFrom.AZAffinityReplicasAndPrimary
    """
    Spread the read requests among nodes within the client's Availability Zone (AZ) in a round robin manner,
    prioritizing local replicas, then the local primary, and falling back to any replica or the primary if needed.
    """
    ALL_NODES = ProtobufReadFrom.AllNodes
    """
    Spread the read requests between all nodes (primary and replicas) in a round robin manner.
    """
    AZ_AFFINITY_ALL_NODES = ProtobufReadFrom.AZAffinityAllNodes
    """
    Spread the read requests equally among all nodes (primary and replicas) within the client's
    Availability Zone (AZ) in a round robin manner, falling back to a round robin across all
    nodes if no node in the client's AZ is available.
    """


class ProtocolVersion(Enum):
    """
    Represents the communication protocol with the server.
    """

    RESP2 = SentProtocolVersion.RESP2
    """
    Communicate using RESP2.
    """
    RESP3 = SentProtocolVersion.RESP3
    """
    Communicate using RESP3.
    """


class CompressionBackend(Enum):
    """
    Represents the compression backend to use for automatic compression.
    """

    ZSTD = ProtobufCompressionBackend.ZSTD
    """
    Use zstd compression backend.
    """
    LZ4 = ProtobufCompressionBackend.LZ4
    """
    Use lz4 compression backend.
    """


class NodeDiscoveryMode(Enum):
    """
    Controls how the client discovers node roles and topology in standalone mode.
    """

    STANDARD = ProtobufNodeDiscoveryMode.Standard
    """
    Default: verify node roles via INFO REPLICATION, use only provided addresses.
    The client connects to all provided addresses and identifies which is the primary.
    """
    STATIC = ProtobufNodeDiscoveryMode.Static
    """
    Skip role detection entirely. Trust provided addresses as-is; first address is primary.
    Use when connecting through a proxy (e.g., Envoy) or when the topology is known and static.

    Note: Do not set ``client_name`` when using this mode with a proxy.
    """
    DISCOVER_ALL = ProtobufNodeDiscoveryMode.DiscoverAll
    """
    Discover full topology (primary + all replicas) from any starting node.
    Provide any single node address and the client will find and connect to all other nodes.
    """


def _get_min_compressed_size() -> int:
    """Get the minimum compressed size from the Rust core via FFI."""
    from glide_shared._glide_ffi import GlideFFI

    return GlideFFI.lib.get_min_compressed_size()


# Lazy cache for minimum compression size to avoid circular import issues
_MIN_COMPRESSED_SIZE_CACHE: Optional[int] = None


def _get_min_compressed_size_cached() -> int:
    """
    Get the minimum compressed size with caching.
    Uses lazy initialization to avoid circular import issues.
    """
    global _MIN_COMPRESSED_SIZE_CACHE
    if _MIN_COMPRESSED_SIZE_CACHE is None:
        _MIN_COMPRESSED_SIZE_CACHE = _get_min_compressed_size()
    return _MIN_COMPRESSED_SIZE_CACHE


@dataclass
class CompressionConfiguration:
    """
    Represents the compression configuration for automatic compression of values.

    For supported commands, see `compression_behavior() <https://github.com/valkey-io/valkey-glide/blob/main/glide-core/src/request_type.rs>`_.

    For incompatible commands, see `compression_incompatibility_reason() <https://github.com/valkey-io/valkey-glide/blob/main/glide-core/src/request_type.rs>`_.

    Attributes:
        enabled (bool): Whether compression is enabled. Defaults to False.
        backend (CompressionBackend): The compression backend to use. Defaults to CompressionBackend.ZSTD.
        compression_level (Optional[int]): The compression level to use. If not set, the backend's default level will be used.
            Valid ranges are backend-specific and validated by the Rust core.
            ZSTD: -131072 to 22 (default 3)
            LZ4: -128 to 12 (default 0)
        min_compression_size (int): The minimum size in bytes for values to be compressed. Values smaller than this will not be compressed. Defaults to 64 bytes.
        max_decompressed_size (Optional[int]): Maximum allowed size in bytes for decompressed data.
            This limit prevents decompression bombs (maliciously crafted compressed data that expands to huge sizes).
            If not set, defaults to 512MB (matching Valkey's proto-max-bulk-len).
    """

    enabled: bool = False
    backend: CompressionBackend = CompressionBackend.ZSTD
    compression_level: Optional[int] = None
    min_compression_size: int = 64
    max_decompressed_size: Optional[int] = None  # Use Rust default (512MB)

    def __post_init__(self) -> None:
        """Validate compression configuration parameters."""
        self._validate_configuration()

    def _validate_configuration(self) -> None:
        """
        Validates the compression configuration parameters.

        Raises:
            ConfigurationError: If any configuration parameter is invalid.
        """
        min_size = _get_min_compressed_size_cached()
        if self.min_compression_size < min_size:
            raise ConfigurationError(
                f"min_compression_size should be at least {min_size} bytes"
            )

        if self.max_decompressed_size is not None and self.max_decompressed_size <= 0:
            raise ConfigurationError("max_decompressed_size must be positive if set")

        # Note: compression_level validation is performed by the Rust core,
        # which uses the actual compression library's valid ranges.
        # This ensures the validation stays in sync with library updates.

    def _to_protobuf(self) -> ProtobufCompressionConfig:
        """
        Converts the compression configuration to protobuf format.

        Returns:
            ProtobufCompressionConfig: The protobuf compression configuration.

        Raises:
            ConfigurationError: If any configuration parameter is invalid.
        """
        # Validate configuration before converting to protobuf
        # This protects against modifications made after __post_init__
        self._validate_configuration()

        config = ProtobufCompressionConfig()
        config.enabled = self.enabled
        config.backend = self.backend.value
        config.min_compression_size = self.min_compression_size

        if self.compression_level is not None:
            config.compression_level = self.compression_level

        # Handle max_decompressed_size:
        # - None = don't set field, let Rust use its default (512MB)
        # - int > 0 = use that value
        if self.max_decompressed_size is not None:
            config.max_decompressed_size = self.max_decompressed_size

        return config


class RdmaProvider:
    """
    The fabric providers that can carry RDMA transfers.
    Pass one to ``RdmaConfiguration``.
    """

    @dataclass(frozen=True)
    class EfaDirect:
        """
        AWS Elastic Fabric Adapter, the provider RDMA is built for.
        Needs EFA hardware and libfabric on both the client and the server.
        """

    @dataclass(frozen=True)
    class Tcp:
        """
        Software-emulated RDMA transfers over TCP, for development and tests.

        Needs no hardware and offers no performance benefit over a normal ``GET`` or
        ``SET``: it exists so the RDMA path can be exercised on an ordinary machine.
        Only a client built with the ``rdma-tcp-dev`` feature (``dev.py build --rdma``
        in debug mode) honors it; release wheels refuse it when the client is created.

        Attributes:
            bind (Optional[str]): Source address to bind to. TCP binds an IP address
                where ``RdmaProvider.EfaDirect`` has none, so this has no counterpart there. If
                not set, the provider chooses.
        """

        bind: Optional[str] = None


class RdmaSetChecksum:
    """
    Whether ``rdma_set`` asks the server to check the bytes it read against a
    CRC-32c before storing them. With a checksum, the server refuses to store
    bytes whose CRC-32c differs, and the write raises ``RdmaError``.
    """

    @dataclass(frozen=True)
    class Skip:
        """Send no checksum. The server stores whatever it read."""

    @dataclass(frozen=True)
    class Compute:
        """
        Compute the CRC-32c of the window before sending. This reads every byte
        of the window once.
        """

    @dataclass(frozen=True)
    class Known:
        """
        Send a CRC-32c the caller already has for the window's bytes, for
        example from ``GlideClient.rdma_checksum``, so the window is not read
        again.

        Attributes:
            value (int): The CRC-32c, an unsigned 32-bit integer.
        """

        value: int


@dataclass
class RdmaConfiguration:
    """
    The configuration for enabling remote direct memory access (RDMA) transfers.

    RDMA moves values straight between server memory and host memory the caller
    registered, or GPU memory with ``device_memory``, instead of through the RESP
    reply. Only the synchronous client supports it and only on a machine with
    libfabric installed — check :meth:`BaseClient.rdma_usable` first. Leaving
    this unset means that no fabric is opened and libfabric is never loaded.

    Creating a client fails if RDMA is combined with enabled compression,
    ``lazy_connect``, read-only mode, or static node discovery.

    Attributes:
        provider (Union[RdmaProvider.EfaDirect, RdmaProvider.Tcp]): The fabric
            provider to open, ``RdmaProvider.EfaDirect()`` or ``RdmaProvider.Tcp()``.
        interface (Optional[str]): Fabric domain to pin to when a host has more
            than one card. If not set, the first domain the provider returns is
            used.
        device_memory (bool): Open the fabric so it can also register GPU
            memory, such as a CUDA ``torch.Tensor``. The provider must offer GPU
            memory (``FI_HMEM``) on this host: efa-direct does on a GPU host whose
            libfabric was built with CUDA. Creating the client fails otherwise,
            for example with ``RdmaProvider.Tcp()``. Defaults to False.

    Example::

        config = GlideClientConfiguration(
            addresses=[NodeAddress("localhost", 6379)],
            rdma=RdmaConfiguration(provider=RdmaProvider.EfaDirect()),
        )
    """

    provider: Union["RdmaProvider.EfaDirect", "RdmaProvider.Tcp"]
    interface: Optional[str] = None
    device_memory: bool = False

    def __post_init__(self) -> None:
        """Validate the RDMA configuration parameters."""
        if not isinstance(self.provider, (RdmaProvider.EfaDirect, RdmaProvider.Tcp)):
            raise ConfigurationError(
                "provider must be RdmaProvider.EfaDirect() or RdmaProvider.Tcp(), got "
                f"{type(self.provider).__name__}"
            )

        if (
            isinstance(self.provider, RdmaProvider.Tcp)
            and self.provider.bind is not None
        ):
            if not self.provider.bind:
                raise ConfigurationError("bind must not be empty if set")

        if self.interface is not None and not self.interface:
            raise ConfigurationError("interface must not be empty if set")

    def _to_protobuf(self) -> ProtobufRdmaConfig:
        """
        Converts the RDMA configuration to protobuf format.

        Returns:
            ProtobufRdmaConfig: The protobuf RDMA configuration.

        Raises:
            ConfigurationError: If any configuration parameter is invalid.
        """
        # Re-validate, in case the fields were reassigned after __post_init__.
        self.__post_init__()

        config = ProtobufRdmaConfig()
        if isinstance(self.provider, RdmaProvider.Tcp):
            # Reached through the field so the oneof is marked set even when
            # there is no bind address to carry.
            config.tcp.SetInParent()
            if self.provider.bind is not None:
                config.tcp.bind = self.provider.bind
        else:
            config.efa_direct.SetInParent()

        if self.interface is not None:
            config.interface = self.interface

        if self.device_memory:
            config.device_memory = True

        return config


class BackoffStrategy:
    """
    Represents the strategy used to determine how and when to reconnect, in case of connection failures.
    The time between attempts grows exponentially, to the formula rand(0 .. factor * (exponentBase ^ N)), where N
    is the number of failed attempts, and rand(...) applies a jitter of up to jitter_percent% to introduce randomness and reduce retry storms.
    Once the maximum value is reached, that will remain the time between retry attempts until a reconnect attempt is
    successful.
    The client will attempt to reconnect indefinitely.

    Attributes:
        num_of_retries (int): Number of retry attempts that the client should perform when disconnected from the server,
            where the time between retries increases. Once the retries have reached the maximum value, the time between
            retries will remain constant until a reconnect attempt is succesful.
        factor (int): The multiplier that will be applied to the waiting time between each retry.
            This value is specified in milliseconds. A value of 0 means the default (100) is used.
        exponent_base (int): The exponent base configured for the strategy. A value of 0 means the
            default (2) is used.
        jitter_percent (Optional[int]): The Jitter percent on the calculated duration, between 0 and 100.
            A value above 100 is rejected when the client is created. If not set, a default value will be used.
    """

    def __init__(
        self,
        num_of_retries: int,
        factor: int,
        exponent_base: int,
        jitter_percent: Optional[int] = None,
    ):
        self.num_of_retries = num_of_retries
        self.factor = factor
        self.exponent_base = exponent_base
        self.jitter_percent = jitter_percent


class ServiceType(Enum):
    """
    Represents the types of AWS services that can be used for IAM authentication.
    """

    ELASTICACHE = 0
    """Amazon ElastiCache service."""
    MEMORYDB = 1
    """Amazon MemoryDB service."""


class AwsCredentials:
    """AWS credentials used to sign IAM authentication tokens.

    ``access_key_id`` and ``secret_access_key`` must be nonblank strings.
    ``expires_at_epoch_millis``, when supplied, must be an integer that fits in
    a signed 64-bit value. Values less than or equal to 0 mean no expiry.

    Attributes:
        access_key_id (str): The AWS access key ID.
        secret_access_key (str): The AWS secret access key.
        session_token (Optional[str]): An optional AWS session token.
        expires_at_epoch_millis (Optional[int]): Optional expiration time as Unix
            epoch milliseconds. A nonpositive value is treated as no expiration
            by the core.
    """

    def __init__(
        self,
        access_key_id: str,
        secret_access_key: str,
        session_token: Optional[str] = None,
        expires_at_epoch_millis: Optional[int] = None,
    ):
        if not isinstance(access_key_id, str) or not access_key_id.strip():
            raise ValueError("access_key_id must be a nonblank string")
        if not isinstance(secret_access_key, str) or not secret_access_key.strip():
            raise ValueError("secret_access_key must be a nonblank string")
        if session_token is not None and not isinstance(session_token, str):
            raise ValueError("session_token must be a string or None")
        if expires_at_epoch_millis is not None and (
            not isinstance(expires_at_epoch_millis, int)
            or isinstance(expires_at_epoch_millis, bool)
            or expires_at_epoch_millis < -(2**63)
            or expires_at_epoch_millis > 2**63 - 1
        ):
            raise ValueError("expires_at_epoch_millis must be a signed 64-bit integer")

        self.access_key_id = access_key_id
        self.secret_access_key = secret_access_key
        self.session_token = session_token
        self.expires_at_epoch_millis = expires_at_epoch_millis


#: A thread-safe callable that returns AWS credentials for IAM token signing.
#:
#: Direct async clients accept synchronous and asynchronous providers. Direct
#: sync clients accept synchronous providers only. The native core admits one
#: logical fetch at a time per direct client/provider; separate providers have
#: independent admission. A provider may still be called twice sequentially
#: within one fetch when a field does not fit in the initial native buffers, so
#: each invocation must return a complete, coherent set of credentials.
#: Providers should return promptly and cooperate with any application
#: cancellation mechanism. The Python async bridge times out after 9 seconds,
#: before the Rust core's 10-second outer deadline. These deadlines bound how
#: long the client waits, but cannot forcibly stop synchronous user code; a
#: timed-out synchronous provider may finish on a detached background worker
#: after the request fails or the client closes. Close does not wait for or
#: retain ownership of that worker. Until the actual invocation returns, later
#: fetches for that direct provider fail immediately rather than queueing or
#: starting additional callback workers.
GlideCredentialProvider = Union[
    Callable[[], AwsCredentials], Callable[[], Awaitable[AwsCredentials]]
]


def _is_async_callable(provider: object) -> bool:
    """Return whether a function or callable object's ``__call__`` is async."""
    import inspect

    return inspect.iscoroutinefunction(provider) or inspect.iscoroutinefunction(
        getattr(provider, "__call__", None)
    )


class IamAuthConfig:
    """Configuration settings for IAM authentication.

    Attributes:
        cluster_name (str): The name of the ElastiCache/MemoryDB cluster.
        service (ServiceType): The service type (ElastiCache or MemoryDB).
        region (str): The AWS region containing the cluster.
        refresh_interval_seconds (Optional[int]): Optional token refresh interval.
            If omitted, the core uses 300 seconds (5 minutes).
        credential_provider (Optional[GlideCredentialProvider]): Optional custom
            AWS credential source. Direct clients use it instead of the default
            AWS credential chain. Python client pools do not support custom
            providers.
    """

    def __init__(
        self,
        cluster_name: str,
        service: ServiceType,
        region: str,
        refresh_interval_seconds: Optional[int] = None,
        credential_provider: Optional[GlideCredentialProvider] = None,
    ):
        if credential_provider is not None and not callable(credential_provider):
            raise ValueError("credential_provider must be callable")

        self.cluster_name = cluster_name
        self.service = service
        self.region = region
        self.refresh_interval_seconds = refresh_interval_seconds
        self.credential_provider = credential_provider
        self._credential_provider_is_async = (
            credential_provider is not None and _is_async_callable(credential_provider)
        )


class ServerCredentials:
    """
    Represents the credentials for connecting to a server.

    Exactly one of the following authentication modes must be provided:
        - Password-based authentication: Use password (and optionally username)
        - IAM authentication: Use username (required) and iam_config

    These modes are mutually exclusive - you cannot use both simultaneously.

    Attributes:
        password (Optional[str]): The password that will be used for authenticating connections to the servers.
            Mutually exclusive with iam_config. Either password or iam_config must be provided.
        username (Optional[str]): The username that will be used for authenticating connections to the servers.
            If not supplied for password-based authentication, "default" will be used.
            Required for IAM authentication.
        iam_config (Optional[IamAuthConfig]): IAM authentication configuration. Mutually exclusive with password.
            Either password or iam_config must be provided.
            The client will automatically generate and refresh the authentication token based on the provided configuration.
    """

    def __init__(
        self,
        password: Optional[str] = None,
        username: Optional[str] = None,
        iam_config: Optional[IamAuthConfig] = None,
    ):
        # Validate mutual exclusivity
        if password is not None and iam_config is not None:
            raise ConfigurationError(
                "password and iam_config are mutually exclusive. Use either password-based or IAM authentication, not both."
            )

        # Validate IAM requires username
        if iam_config is not None and not username:
            raise ConfigurationError("username is required for IAM authentication.")

        # At least one authentication method must be provided
        if password is None and iam_config is None:
            raise ConfigurationError(
                "Either password or iam_config must be provided for authentication."
            )

        self.password = password
        self.username = username
        self.iam_config = iam_config

    def is_iam_auth(self) -> bool:
        """Returns True if this credential is configured for IAM authentication."""
        return self.iam_config is not None


class PeriodicChecksManualInterval:
    """
    Represents a manually configured interval for periodic checks.

    Attributes:
        duration_in_sec (int): The duration in seconds for the interval between periodic checks.
    """

    def __init__(self, duration_in_sec: int) -> None:
        self.duration_in_sec = duration_in_sec


class PeriodicChecksStatus(Enum):
    """
    Represents the cluster's periodic checks status.
    To configure specific interval, see PeriodicChecksManualInterval.
    """

    ENABLED_DEFAULT_CONFIGS = 0
    """
    Enables the periodic checks with the default configurations.
    """
    DISABLED = 1
    """
    Disables the periodic checks.
    """


class TlsAdvancedConfiguration:
    """
    Advanced TLS configuration for standalone and cluster clients.

    Mutual TLS (mTLS) is configured through the keyword-only constructor
    parameters in one of two mutually-exclusive modes: static bytes
    (``client_cert_pem`` + ``client_key_pem``) or path-based with automatic
    reload (``client_cert_path`` + ``client_key_path``).

    Attributes:
        use_insecure_tls (Optional[bool]): Whether to bypass TLS certificate verification.

            - When set to True, the client skips certificate validation.
              This is useful when connecting to servers or clusters using self-signed certificates,
              or when DNS entries (e.g., CNAMEs) don't match certificate hostnames.

            - This setting is typically used in development or testing environments. **It is
              strongly discouraged in production**, as it introduces security risks such as man-in-the-middle attacks.

            - Only valid if TLS is already enabled in the base client configuration.
              Enabling it without TLS will result in a `ConfigurationError`.

            - Default: False (verification is enforced).

        root_pem_cacerts (Optional[bytes]): Custom root certificate data for TLS connections in PEM format.

            - When provided, these certificates will be used instead of the system's default trust store.
              This is useful for connecting to servers with self-signed certificates or corporate
              certificate authorities.

            - If set to an empty bytes object (non-None but length 0), a `ConfigurationError` will be raised.

            - If None (default), the system's default certificate trust store will be used (platform verifier).

            - The certificate data should be in PEM format as a bytes object.

            - Multiple certificates can be provided by concatenating them in PEM format.

            Example usage::

                # Load from file
                with open('/path/to/ca-cert.pem', 'rb') as f:
                    cert_data = f.read()
                tls_config = TlsAdvancedConfiguration(root_pem_cacerts=cert_data)

                # Or provide directly
                cert_data = b"-----BEGIN CERTIFICATE-----\\n...\\n-----END CERTIFICATE-----"
                tls_config = TlsAdvancedConfiguration(root_pem_cacerts=cert_data)

        client_cert_pem (Optional[bytes]): Client certificate data for mutual TLS authentication in PEM format.

            - When provided along with client_key_pem, enables mutual TLS (mTLS) authentication
              so that the client presents its certificate to the server.

            - This is to be used when the server requires client certificate authentication.

            - If set to an empty bytes object (non-None but length 0), a `ConfigurationError` will be raised.

            - If None (default), no client certificate will be presented.

            - The certificate data should be in PEM format as a bytes object.

            - Must be used together with client_key_pem.

            Example usage::

                # Load from file
                with open('/path/to/client-cert.pem', 'rb') as f:
                    client_cert = f.read()
                with open('/path/to/client-key.pem', 'rb') as f:
                    client_key = f.read()
                tls_config = TlsAdvancedConfiguration(
                    client_cert_pem=client_cert,
                    client_key_pem=client_key
                )

        client_key_pem (Optional[bytes]): Client private key data for mutual TLS authentication in PEM format.

            - When provided along with client_cert_pem, enables mutual TLS (mTLS) authentication.

            - This private key corresponds to the certificate provided in client_cert_pem.

            - If set to an empty bytes object (non-None but length 0), a `ConfigurationError` will be raised.

            - If None (default), no client key will be used.

            - The key data should be in PEM format as a bytes object.

            - Must be used together with client_cert_pem.

        client_cert_path (Optional[StrPath]): Path to the PEM-encoded client certificate for mutual TLS authentication.

            - When provided along with ``client_key_path``, enables path-based mutual TLS (mTLS)
              with automatic reload: the GLIDE core re-reads both files on a cadence, so a rotated
              certificate is adopted on the next reconnect while existing open connections keep
              their current material. A read failure keeps the last-known-good material with no
              application-level exception.

            - Must be used together with ``client_key_path``, and cannot be combined with
              byte-based mTLS (``client_cert_pem`` / ``client_key_pem``). Invalid combinations
              raise ``ConfigurationError`` when the connection request is built.

            - Accepts a ``str`` or any ``os.PathLike`` (including ``pathlib.Path``). The file is
              read and validated by the GLIDE core when the connection is established; a missing,
              empty, or unreadable file surfaces as a connection error at that point.

            - If None (default), no path-based client certificate is used.

        client_key_path (Optional[StrPath]): Path to the PEM-encoded client private key for mutual TLS authentication.

            - When provided along with ``client_cert_path``, completes the path-based mTLS pair
              and participates in the same automatic reload described above.

            - Same rules as ``client_cert_path``: must be paired with it, cannot be combined with
              byte-based mTLS, and accepts a ``str`` or any ``os.PathLike``. The file is read and
              validated by the GLIDE core at connection time.

            - If None (default), no path-based client key is used.

        cert_reload_interval_seconds (Optional[int]): Override for the path-based mTLS reload cadence, in seconds.

            - Only meaningful with path-based mTLS. Setting it without both ``client_cert_path``
              and ``client_key_path`` raises ``ConfigurationError`` when the connection request
              is built.

            - Must be a positive integer no greater than ``MAX_UINT32``.
              Values outside that range raise ``ConfigurationError`` when the connection
              request is built.

            - If None (default), the GLIDE core applies its default reload cadence (see
              ``DEFAULT_RELOAD_INTERVAL_SECONDS`` in glide-core's ``tls_reload`` module for the
              authoritative value).
    """

    def __init__(
        self,
        use_insecure_tls: Optional[bool] = None,
        root_pem_cacerts: Optional[bytes] = None,
        client_cert_pem: Optional[bytes] = None,
        client_key_pem: Optional[bytes] = None,
        *,
        client_cert_path: Optional[StrPath] = None,
        client_key_path: Optional[StrPath] = None,
        cert_reload_interval_seconds: Optional[int] = None,
    ):
        # TODO #7707: Document that root certificates or IAM authentication with use_insecure_tls is rejected.
        self.use_insecure_tls = use_insecure_tls
        self.root_pem_cacerts = root_pem_cacerts
        self.client_cert_pem = client_cert_pem
        self.client_key_pem = client_key_pem
        # Store the paths as provided; normalization to ``str`` is deferred to
        # protobuf creation so these public attributes reflect the user's input.
        self.client_cert_path = client_cert_path
        self.client_key_path = client_key_path
        self.cert_reload_interval_seconds = cert_reload_interval_seconds


class ClientCircuitBreakerConfiguration:
    """
    Configuration for the client-wide circuit breaker.

    The circuit breaker detects when the GLIDE core is unhealthy (sustained error rate)
    and rejects requests at the FFI boundary before threads park. Disabled by default.

    Attributes:
        window_size_ms (int): Sliding window duration in milliseconds for error rate calculation. Default: 10000.
        failure_rate_threshold (float): Error rate (0.0-1.0) within the window to trip. Default: 0.5.
        min_errors (int): Minimum errors within window before rate is evaluated. Default: 50.
        open_timeout_ms (int): Time in milliseconds in Open state before allowing a probe. Default: 5000.
        count_timeouts (bool): Whether timeouts count toward tripping. Default: False.
        consecutive_successes (int): Successful probes needed before closing. Default: 3.
    """

    def __init__(
        self,
        window_size_ms: int = 10000,
        failure_rate_threshold: float = 0.5,
        min_errors: int = 50,
        open_timeout_ms: int = 5000,
        count_timeouts: bool = False,
        consecutive_successes: int = 3,
    ):
        if window_size_ms <= 0:
            raise ValueError("window_size_ms must be positive")
        if not (0.0 < failure_rate_threshold <= 1.0):
            raise ValueError(
                "failure_rate_threshold must be between 0.0 (exclusive) and 1.0 (inclusive)"
            )
        if min_errors <= 0:
            raise ValueError("min_errors must be positive")
        if open_timeout_ms <= 0:
            raise ValueError("open_timeout_ms must be positive")
        if consecutive_successes <= 0:
            raise ValueError("consecutive_successes must be positive")
        self.window_size_ms = window_size_ms
        self.failure_rate_threshold = failure_rate_threshold
        self.min_errors = min_errors
        self.open_timeout_ms = open_timeout_ms
        self.count_timeouts = count_timeouts
        self.consecutive_successes = consecutive_successes


class AdvancedBaseClientConfiguration:
    """
    Represents the advanced configuration settings for a base Glide client.

    Attributes:
        connection_timeout (Optional[int]): The duration in milliseconds to wait for a TCP/TLS connection to complete.
            This applies both during initial client creation and any reconnection that may occur during request processing.
            **Note**: A high connection timeout may lead to prolonged blocking of the entire command pipeline.
            If not explicitly set, a default value of 2000 milliseconds will be used.
        tls_config (Optional[TlsAdvancedConfiguration]): The advanced TLS configuration settings.
            This allows for more granular control of TLS behavior, such as enabling an insecure mode
            that bypasses certificate validation.
        tcp_nodelay (Optional[bool]): Controls TCP_NODELAY socket option (Nagle's algorithm).
            When True, disables Nagle's algorithm for lower latency by sending packets immediately without buffering.
            When False, enables Nagle's algorithm to reduce network overhead by buffering small packets.
            If not explicitly set, defaults to True.
        pubsub_reconciliation_interval (Optional[int]): The interval in milliseconds between PubSub subscription
            reconciliation attempts. The reconciliation process ensures that the client's desired subscriptions
            match the actual subscriptions on the server.
        submission_order (Optional[bool]): Async clients only; the sync client ignores it. When True, the client
            starts its commands in the order they were submitted, for callers that submit commands without awaiting
            earlier replies (for example with `asyncio.gather`). When False, commands may start in any order.
            If not set, the `GLIDE_SUBMISSION_ORDER` environment variable decides: "1" turns it on, anything else
            leaves it off (the default). The order is kept only with one runtime worker thread (the default
            `GLIDE_TOKIO_WORKER_THREADS`). Under load a request that finds its node connection's queue full can
            still be sent after a later request, and on a cluster client a single-node command can be sent ahead of
            a batch or multi-node command submitted before it. Keeping the order costs some throughput when the
            client's worker thread is saturated. With `lazy_connect=True`, commands submitted while the client is
            still connecting can start in any order: await one command before relying on the order.
    """

    def __init__(
        self,
        connection_timeout: Optional[int] = None,
        tls_config: Optional[TlsAdvancedConfiguration] = None,
        tcp_nodelay: Optional[bool] = None,
        pubsub_reconciliation_interval: Optional[int] = None,
        submission_order: Optional[bool] = None,
    ):
        if (
            pubsub_reconciliation_interval is not None
            and pubsub_reconciliation_interval <= 0
        ):
            raise ValueError(
                f"pubsub_reconciliation_interval must be positive, got: {pubsub_reconciliation_interval}"
            )
        self.connection_timeout = connection_timeout
        self.tls_config = tls_config
        self.tcp_nodelay = tcp_nodelay
        self.pubsub_reconciliation_interval = pubsub_reconciliation_interval
        self.submission_order = submission_order

    def _create_a_protobuf_conn_request(
        self, request: ConnectionRequest
    ) -> ConnectionRequest:
        if self.connection_timeout is not None:
            request.connection_timeout = self.connection_timeout

        if self.tcp_nodelay is not None:
            request.tcp_nodelay = self.tcp_nodelay

        if self.submission_order is not None:
            request.submission_order = self.submission_order

        if self.pubsub_reconciliation_interval is not None:
            request.pubsub_reconciliation_interval_ms = (
                self.pubsub_reconciliation_interval
            )

        if self.tls_config is not None:
            self._apply_tls_config(request, self.tls_config)

        return request

    def _validate_mtls_config(self, tls_config: TlsAdvancedConfiguration) -> None:
        """Validate the both-or-neither pairing and mode exclusivity for mTLS on the given tls_config when the request is built.

        Covers presence, pairing, and the reload interval's range. The GLIDE core
        checks file contents and path readability at connection time.
        """
        has_cert_path = tls_config.client_cert_path is not None
        has_key_path = tls_config.client_key_path is not None
        has_cert_pem = tls_config.client_cert_pem is not None
        has_key_pem = tls_config.client_key_pem is not None

        if has_cert_path != has_key_path:
            raise ConfigurationError(
                "client_cert_path and client_key_path must be provided together; "
                "provide both to enable path-based mTLS or neither."
            )

        if has_cert_pem != has_key_pem:
            raise ConfigurationError(
                "client_cert_pem and client_key_pem must be provided together; "
                "provide both to enable byte-based mTLS or neither."
            )

        if has_cert_path and has_cert_pem:
            raise ConfigurationError(
                "path-based and byte-based mTLS are mutually exclusive; choose one."
            )

        if has_cert_pem:
            if not tls_config.client_cert_pem:
                raise ConfigurationError(
                    "client_cert_pem must not be empty; got zero-length bytes."
                )
            if not tls_config.client_key_pem:
                raise ConfigurationError(
                    "client_key_pem must not be empty; got zero-length bytes."
                )

        interval = tls_config.cert_reload_interval_seconds

        # Only the path-based branch emits `cert_reload`.
        if not has_cert_path and interval is not None:
            raise ConfigurationError(
                "cert_reload_interval_seconds may only be set when path-based mTLS is "
                "configured (both client_cert_path and client_key_path)."
            )

        # The core silently maps `0` to unset and applies its default cadence, so
        # reject it here instead of leaving callers with a surprising fallback.
        if interval is not None and interval <= 0:
            raise ConfigurationError(
                "cert_reload_interval_seconds must be positive; omit it (None) to defer "
                "to the GLIDE core's default reload cadence."
            )

        # The core cannot catch values above the uint32 wire field; it never
        # sees them.
        if interval is not None and interval > MAX_UINT32:
            raise ConfigurationError(
                "cert_reload_interval_seconds must be a positive integer no greater "
                f"than {MAX_UINT32}; got {interval}. Omit it to defer "
                "to the GLIDE core's default reload cadence."
            )

    def _apply_tls_config(
        self, request: ConnectionRequest, tls_config: TlsAdvancedConfiguration
    ) -> None:
        self._validate_mtls_config(tls_config)

        # Validate and handle insecure TLS
        if tls_config.use_insecure_tls:
            # Validate that TLS is enabled before allowing insecure mode
            if request.tls_mode == TlsMode.NoTls:
                raise ConfigurationError(
                    "use_insecure_tls cannot be enabled when use_tls is disabled."
                )

            # Override the default SecureTls mode to InsecureTls when user explicitly requests it
            request.tls_mode = TlsMode.InsecureTls

        # Handle root certificates
        root_certs = tls_config.root_pem_cacerts
        if root_certs is not None:
            if len(root_certs) == 0:
                raise ConfigurationError(
                    "root_pem_cacerts cannot be an empty bytes object; use None to use platform verifier"
                )
            request.root_certs.append(root_certs)

        # Byte-mode mTLS. Pairing is enforced by `_validate_mtls_config` above.
        # We emit each byte field under its own presence check so an unset value
        # stays at protobuf's default `b""` (proto3 scalar bytes) rather than
        # being coerced to `None`, which would raise `TypeError` at assignment.
        if tls_config.client_cert_pem is not None:
            request.client_cert = tls_config.client_cert_pem
        if tls_config.client_key_pem is not None:
            request.client_key = tls_config.client_key_pem

        # Path-based mTLS with automatic reload; the byte and path branches
        # never both apply (enforced by `_validate_mtls_config` above). The two paths are
        # validated as a pair, so they are either both set or both unset. Paths
        # are normalized to `str` here (deferred from construction) so the
        # public attributes keep the user's original input.
        cert_path = tls_config.client_cert_path
        key_path = tls_config.client_key_path
        if cert_path is not None and key_path is not None:
            request.client_cert_path = os.fspath(cert_path)
            request.client_key_path = os.fspath(key_path)
            reload_config = ProtobufClientCertReloadConfig()
            reload_config.enabled = True
            if tls_config.cert_reload_interval_seconds is not None:
                reload_config.interval_seconds = tls_config.cert_reload_interval_seconds
            request.cert_reload.CopyFrom(reload_config)


class BaseClientConfiguration:
    """
    Represents the configuration settings for a Glide client.

    Attributes:
        addresses (List[NodeAddress]): DNS Addresses and ports of known nodes in the cluster.
            If the server is in cluster mode the list can be partial, as the client will attempt to map out
            the cluster and find all nodes.
            If the server is in standalone mode, only nodes whose addresses were provided will be used by the
            client.
            For example::

                [
                    NodeAddress("sample-address-0001.use1.cache.amazonaws.com", 6379),
                    NodeAddress("sample-address-0002.use1.cache.amazonaws.com", 6379)
                ]

        use_tls (bool): True if communication with the cluster should use Transport Level Security.
            Should match the TLS configuration of the server/cluster, otherwise the connection attempt will fail.
            For advanced tls configuration, please use `AdvancedBaseClientConfiguration`.
        credentials (ServerCredentials): Credentials for authentication process.
            If none are set, the client will not authenticate itself with the server.
        read_from (ReadFrom): If not set, `PRIMARY` will be used.
        request_timeout (Optional[int]): The duration in milliseconds that the client should wait for a request to
            complete.
            This duration encompasses sending the request, awaiting for a response from the server, and any required
            reconnection or retries.
            If the specified timeout is exceeded for a pending request, it will result in a timeout error. If not
            explicitly set, a default value of 250 milliseconds will be used.
        reconnect_strategy (Optional[BackoffStrategy]): Strategy used to determine how and when to reconnect, in case of
            connection failures.
            If not set, a default backoff strategy will be used.
        database_id (Optional[int]): Index of the logical database to connect to.
            Must be a non-negative integer.If not set, the client will connect to database 0.
        client_name (Optional[str]): Client name to be used for the client. Will be used with CLIENT SETNAME command
            during connection establishment.
        protocol (ProtocolVersion): Serialization protocol to be used. If not set, `RESP3` will be used.
        inflight_requests_limit (Optional[int]): The maximum number of concurrent requests allowed to be in-flight
            (sent but not yet completed).
            This limit is used to control the memory usage and prevent the client from overwhelming the server or getting
            stuck in case of a queue backlog.
            If not set, a default value will be used.
        client_az (Optional[str]): Availability Zone of the client.
            If ReadFrom strategy is AZAffinity, this setting ensures that readonly commands are directed to replicas
            within the specified AZ if exits.
            If ReadFrom strategy is AZAffinityReplicasAndPrimary, this setting ensures that readonly commands are directed
            to nodes (first replicas then primary) within the specified AZ if they exist.
            If ReadFrom strategy is AZAffinityAllNodes, this setting ensures that readonly commands are spread equally
            among all nodes (primary and replicas) within the specified AZ if they exist.
        advanced_config (Optional[AdvancedBaseClientConfiguration]): Advanced configuration settings for the client.

        lazy_connect (Optional[bool]): Enables lazy connection mode, where physical connections to the server(s)
            are deferred until the first command is sent. This can reduce startup latency and allow for client
            creation in disconnected environments.

            When set to `True`, the client will not attempt to connect to the specified nodes during
            initialization. Instead, connections will be established only when a command is actually executed.

            Note that the first command executed with lazy connections may experience additional latency
            as it needs to establish the connection first. During this initial connection, the standard
            request timeout does not apply yet - instead, the connection establishment is governed by
            `AdvancedBaseClientConfiguration.connection_timeout`. The request timeout (`request_timeout`)
            only begins counting after the connection has been successfully established. This behavior
            can effectively increase the total time needed for the first command to complete.

            This setting applies to both standalone and cluster modes. Note that if an operation is
            attempted and connection fails (e.g., unreachable nodes), errors will surface at that point.

            If not set, connections are established immediately during client creation (equivalent to `False`).

        compression (Optional[CompressionConfiguration]): Configuration for automatic compression of values.
            When enabled, the client will automatically compress values for set-type commands and decompress
            values for get-type commands. This can reduce bandwidth usage and storage requirements.
            Commands that manipulate or compare string data on the server (APPEND, INCR, GETRANGE, bit commands
            and others) are rejected with an error; see `CompressionConfiguration` for the full list.
            If not set, compression is disabled.

        client_side_cache (Optional[ClientSideCache]): Configuration for client-side caching.
            See `ClientSideCache` for caching behavior details, supported commands, and expiration semantics.

            In order for 2 clients to share the same cache, they must be
            created with the same ``ClientSideCache`` instance.

            - Clients with different ``ClientSideCache`` instances will have separate caches,
              even if the configurations are identical.
            - Clients using different DBs cannot share the same cache.
            - Clients using different ACL users cannot share the same cache.

        address_resolver (Optional[AddressResolver]): Optional callback for resolving server addresses
            before connection. When provided, this callback will be invoked for each configured address
            during connection establishment and during cluster topology refreshes.
            The callback receives the configured host and port, and should return the actual
            host and port to use for the connection.

            This is useful for:
                - Custom DNS resolution for service discovery
                - Address translation for proxy setups
                - Dynamic endpoint resolution for cloud environments

            If not set, addresses are used as configured without modification.

            Example::

                def my_resolver(host: str, port: int) -> Tuple[str, int]:
                    resolved_host = my_dns_resolver.resolve(host)
                    return (resolved_host, port)

                config = GlideClientConfiguration(
                    addresses=[NodeAddress("my-service", 6379)],
                    address_resolver=my_resolver,
                )
        client_circuit_breaker (Optional[ClientCircuitBreakerConfiguration]): Configuration for the client-wide circuit
            breaker. If not set, the circuit breaker is disabled.
        lib_name (Optional[str]): Library name to be used for the client. Will be used with CLIENT SETINFO LIB-NAME
            command during connection establishment. Useful for identifying a wrapping library or framework in
            ``CLIENT INFO``/``CLIENT LIST`` output. Every character in a non-empty value must be printable ASCII
            from ``!`` (U+0021) through ``~`` (U+007E), inclusive, excluding ``(`` and ``)``.
            An empty value is treated as unset.
            If not set, a client-specific default (e.g. ``GlidePy`` for the async client,
            ``GlidePySync`` for the sync client) is used.
        client_info_tag (Optional[str]): Optional tag appended to the library name in parentheses
            (e.g. ``GlidePy(my-framework:1.2.3)``), preserving the underlying GLIDE library identity while
            attributing a wrapping library or framework in ``CLIENT INFO``/``CLIENT LIST`` output. Applied on top of
            the default library name or a configured ``lib_name``. Every character in a non-empty value must be
            printable ASCII from ``!`` (U+0021) through ``~`` (U+007E), inclusive, excluding ``(`` and ``)``.
            An empty value is treated as unset.
        rdma (Optional[RdmaConfiguration]): Configuration for remote direct memory access (RDMA) transfers.
            ⚠️ WARNING: This feature is experimental and its API may change in a future release.
            When set, the client opens a fabric endpoint, so ``rdma_get`` and ``rdma_set`` can move
            values directly between server memory and memory the caller registered. Only the synchronous
            client compiled with the RDMA feature supports this. Transfers always run against a primary,
            so a ``ReadFrom`` that prefers a replica does not apply to them. If not set, RDMA is disabled.
    """

    def __init__(
        self,
        addresses: List[NodeAddress],
        use_tls: bool = False,
        credentials: Optional[ServerCredentials] = None,
        read_from: ReadFrom = ReadFrom.PRIMARY,
        request_timeout: Optional[int] = None,
        reconnect_strategy: Optional[BackoffStrategy] = None,
        database_id: Optional[int] = None,
        client_name: Optional[str] = None,
        protocol: ProtocolVersion = ProtocolVersion.RESP3,
        inflight_requests_limit: Optional[int] = None,
        client_az: Optional[str] = None,
        advanced_config: Optional[AdvancedBaseClientConfiguration] = None,
        lazy_connect: Optional[bool] = None,
        compression: Optional[CompressionConfiguration] = None,
        client_side_cache: Optional[ClientSideCache] = None,
        address_resolver: Optional[Callable[[str, int], Tuple[str, int]]] = None,
        client_circuit_breaker: Optional[ClientCircuitBreakerConfiguration] = None,
        lib_name: Optional[str] = None,
        client_info_tag: Optional[str] = None,
        rdma: Optional[RdmaConfiguration] = None,
    ):
        self.addresses = addresses
        self.use_tls = use_tls
        self.credentials = credentials
        self.read_from = read_from
        self.request_timeout = request_timeout
        self.reconnect_strategy = reconnect_strategy
        self.database_id = database_id
        self.client_name = client_name
        self.lib_name = lib_name
        self.client_info_tag = client_info_tag
        self.protocol = protocol
        self.inflight_requests_limit = inflight_requests_limit
        # A whitespace-only AZ is rejected below like an empty one.
        client_az = client_az.strip() if client_az is not None else None
        self.client_az = client_az
        self.advanced_config = advanced_config
        self.lazy_connect = lazy_connect
        self.compression = compression
        self.rdma = rdma
        self.client_side_cache = client_side_cache
        self.address_resolver = address_resolver
        self.client_circuit_breaker = client_circuit_breaker

        if client_info_tag is not None and any(
            not "!" <= character <= "~" or character in "()"
            for character in client_info_tag
        ):
            raise ValueError(
                "client_info_tag must contain only printable ASCII characters from '!' through '~', excluding '(' and ')'"
            )

        if lib_name is not None and any(
            not "!" <= character <= "~" or character in "()" for character in lib_name
        ):
            raise ValueError(
                "lib_name must contain only printable ASCII characters from '!' through '~', excluding '(' and ')'"
            )

        if read_from == ReadFrom.AZ_AFFINITY and not client_az:
            raise ValueError(
                "client_az must be set when read_from is set to AZ_AFFINITY"
            )

        if read_from == ReadFrom.AZ_AFFINITY_REPLICAS_AND_PRIMARY and not client_az:
            raise ValueError(
                "client_az must be set when read_from is set to AZ_AFFINITY_REPLICAS_AND_PRIMARY"
            )

        if read_from == ReadFrom.AZ_AFFINITY_ALL_NODES and not client_az:
            raise ValueError(
                "client_az must be set when read_from is set to AZ_AFFINITY_ALL_NODES"
            )

    def _validate_unix_socket_addresses(self, cluster_mode: bool) -> None:
        """Reject common Unix domain socket misconfigurations; the core checks the rest."""
        if all(address.unix_socket_path is None for address in self.addresses):
            return
        if cluster_mode:
            raise ConfigurationError(
                "Unix domain socket addresses are not supported in cluster mode"
            )
        if self.use_tls:
            raise ConfigurationError("TLS is not supported over Unix domain sockets")

    def _set_addresses_in_request(self, request: ConnectionRequest) -> None:
        """Set addresses in the protobuf request. An empty socket path is still sent so the core rejects it."""
        for address in self.addresses:
            address_info = request.addresses.add()
            if address.unix_socket_path is not None:
                address_info.unix_socket_path = address.unix_socket_path
            else:
                address_info.host = address.host
                address_info.port = address.port

    def _set_reconnect_strategy_in_request(self, request: ConnectionRequest) -> None:
        """Set reconnect strategy in the protobuf request."""
        if not self.reconnect_strategy:
            return

        request.connection_retry_strategy.number_of_retries = (
            self.reconnect_strategy.num_of_retries
        )
        request.connection_retry_strategy.factor = self.reconnect_strategy.factor
        request.connection_retry_strategy.exponent_base = (
            self.reconnect_strategy.exponent_base
        )
        if self.reconnect_strategy.jitter_percent is not None:
            request.connection_retry_strategy.jitter_percent = (
                self.reconnect_strategy.jitter_percent
            )

    def _set_credentials_in_request(self, request: ConnectionRequest) -> None:
        """Set credentials in the protobuf request."""
        if not self.credentials:
            return

        if self.credentials.username:
            request.authentication_info.username = self.credentials.username

        if self.credentials.password:
            request.authentication_info.password = self.credentials.password

        # Set IAM credentials if present
        if self.credentials.iam_config:
            iam_config = self.credentials.iam_config
            request.authentication_info.iam_credentials.cluster_name = (
                iam_config.cluster_name
            )
            request.authentication_info.iam_credentials.region = iam_config.region

            # Map ServiceType enum to protobuf ServiceType
            if iam_config.service == ServiceType.ELASTICACHE:
                from glide_shared.protobuf.connection_request_pb2 import (
                    ServiceType as ProtobufServiceType,
                )

                request.authentication_info.iam_credentials.service_type = (
                    ProtobufServiceType.ELASTICACHE
                )
            elif iam_config.service == ServiceType.MEMORYDB:
                from glide_shared.protobuf.connection_request_pb2 import (
                    ServiceType as ProtobufServiceType,
                )

                request.authentication_info.iam_credentials.service_type = (
                    ProtobufServiceType.MEMORYDB
                )

            # Set optional refresh interval
            if iam_config.refresh_interval_seconds is not None:
                request.authentication_info.iam_credentials.refresh_interval_seconds = (
                    iam_config.refresh_interval_seconds
                )

    def _set_client_side_cache_in_request(self, request: ConnectionRequest) -> None:
        """Set client-side cache in the protobuf request."""
        if not self.client_side_cache:
            return

        cache_config = self.client_side_cache
        cache_request = request.client_side_cache

        cache_request.cache_id = cache_config.cache_id
        cache_request.max_cache_kb = cache_config.max_cache_kb
        cache_request.entry_ttl_ms = cache_config.entry_ttl_ms
        cache_request.enable_metrics = cache_config.enable_metrics
        cache_request.server_assisted = cache_config.server_assisted

        if cache_config.eviction_policy:
            cache_request.eviction_policy = cache_config.eviction_policy.value

    def _create_a_protobuf_conn_request(
        self, cluster_mode: bool = False
    ) -> ConnectionRequest:
        """
        Generates a Protobuf ConnectionRequest using the values from this ClientConfiguration.

        Args:
            cluster_mode (bool): The cluster mode of the client. Defaults to False.

        Returns:
            ConnectionRequest: Protobuf ConnectionRequest.
        """
        request = ConnectionRequest()

        # Set basic configuration
        self._validate_unix_socket_addresses(cluster_mode)
        self._set_addresses_in_request(request)
        request.tls_mode = TlsMode.SecureTls if self.use_tls else TlsMode.NoTls
        request.read_from = self.read_from.value
        request.cluster_mode_enabled = cluster_mode
        request.protocol = self.protocol.value

        # Set optional configuration
        if self.request_timeout:
            request.request_timeout = self.request_timeout

        self._set_reconnect_strategy_in_request(request)
        self._set_credentials_in_request(request)
        self._set_client_side_cache_in_request(request)

        if self.client_name:
            request.client_name = self.client_name
        if self.lib_name:
            request.lib_name = self.lib_name
        if self.inflight_requests_limit:
            request.inflight_requests_limit = self.inflight_requests_limit
        if self.client_circuit_breaker:
            cb = self.client_circuit_breaker
            request.client_circuit_breaker.window_size_ms = cb.window_size_ms
            request.client_circuit_breaker.failure_rate_threshold = (
                cb.failure_rate_threshold
            )
            request.client_circuit_breaker.min_errors = cb.min_errors
            request.client_circuit_breaker.open_timeout_ms = cb.open_timeout_ms
            request.client_circuit_breaker.count_timeouts = cb.count_timeouts
            request.client_circuit_breaker.consecutive_successes = (
                cb.consecutive_successes
            )
        if self.client_az:
            request.client_az = self.client_az
        if self.database_id is not None:
            request.database_id = self.database_id
        if self.advanced_config:
            self.advanced_config._create_a_protobuf_conn_request(request)
        if self.lazy_connect is not None:
            request.lazy_connect = self.lazy_connect
        if self.compression is not None:
            request.compression_config.CopyFrom(self.compression._to_protobuf())
        if self.rdma is not None:
            request.rdma_config.CopyFrom(self.rdma._to_protobuf())
        return request

    def _get_pubsub_callback_and_context(
        self,
    ) -> Tuple[Optional[Callable[[PubSubMsg, Any], None]], Any]:
        return None, None


class AdvancedGlideClientConfiguration(AdvancedBaseClientConfiguration):
    """
    Represents the advanced configuration settings for a Standalone Glide client.
    """

    def __init__(
        self,
        connection_timeout: Optional[int] = None,
        tls_config: Optional[TlsAdvancedConfiguration] = None,
        tcp_nodelay: Optional[bool] = None,
        pubsub_reconciliation_interval: Optional[int] = None,
        submission_order: Optional[bool] = None,
    ):

        super().__init__(
            connection_timeout,
            tls_config,
            tcp_nodelay,
            pubsub_reconciliation_interval,
            submission_order,
        )


class GlideClientConfiguration(BaseClientConfiguration):
    """
    Represents the configuration settings for a Standalone Glide client.

    Attributes:
        addresses (List[NodeAddress]): DNS Addresses and ports of known nodes in the cluster.
            Only nodes whose addresses were provided will be used by the client.
            For example::

                [
                    NodeAddress("sample-address-0001.use1.cache.amazonaws.com", 6379),
                    NodeAddress("sample-address-0002.use1.cache.amazonaws.com", 6379)
                ]

        use_tls (bool): True if communication with the cluster should use Transport Level Security.
                Please use `AdvancedGlideClusterClientConfiguration`.
        credentials (ServerCredentials): Credentials for authentication process.
                If none are set, the client will not authenticate itself with the server.
        read_from (ReadFrom): If not set, `PRIMARY` will be used.
        request_timeout (Optional[int]):  The duration in milliseconds that the client should wait for a request to complete.
                This duration encompasses sending the request, awaiting for a response from the server, and any required
                reconnection or retries.
                If the specified timeout is exceeded for a pending request, it will result in a timeout error.
                If not explicitly set, a default value of 250 milliseconds will be used.
        reconnect_strategy (Optional[BackoffStrategy]): Strategy used to determine how and when to reconnect, in case of
            connection failures.
            If not set, a default backoff strategy will be used.
        database_id (Optional[int]): Index of the logical database to connect to.
        client_name (Optional[str]): Client name to be used for the client. Will be used with CLIENT SETNAME command during
            connection establishment.
        lib_name (Optional[str]): Library name to be used for the client. Will be used with CLIENT SETINFO LIB-NAME command
            during connection establishment. Useful for identifying a wrapping library or framework in
            ``CLIENT INFO``/``CLIENT LIST`` output. Every character in a non-empty value must be printable ASCII
            from ``!`` (U+0021) through ``~`` (U+007E), inclusive, excluding ``(`` and ``)``.
            An empty value is treated as unset.
            If not set, a client-specific default is used.
        client_info_tag (Optional[str]): Optional tag appended to the library name in parentheses
            (e.g. ``GlidePy(my-framework:1.2.3)``), preserving the underlying GLIDE library identity while
            attributing a wrapping library or framework in ``CLIENT INFO``/``CLIENT LIST`` output. Applied on top of
            the default library name or a configured ``lib_name``. Every character in a non-empty value must be
            printable ASCII from ``!`` (U+0021) through ``~`` (U+007E), inclusive, excluding ``(`` and ``)``.
            An empty value is treated as unset.
        protocol (ProtocolVersion): The version of the RESP protocol to communicate with the server.
        pubsub_subscriptions (Optional[GlideClientConfiguration.PubSubSubscriptions]): Pubsub subscriptions to be used for the
                client.
                Will be applied via SUBSCRIBE/PSUBSCRIBE commands during connection establishment.
        inflight_requests_limit (Optional[int]): The maximum number of concurrent requests allowed to be in-flight
            (sent but not yet completed).
            This limit is used to control the memory usage and prevent the client from overwhelming the server or getting
            stuck in case of a queue backlog.
            If not set, a default value will be used.
        client_az (Optional[str]): Availability Zone of the client.
            If ReadFrom strategy is AZAffinity, this setting ensures that readonly commands are directed to replicas within
            the specified AZ if exits.
            If ReadFrom strategy is AZAffinityReplicasAndPrimary, this setting ensures that readonly commands are directed to
            nodes (first replicas then primary) within the specified AZ if they exist.
            If ReadFrom strategy is AZAffinityAllNodes, this setting ensures that readonly commands are spread equally
            among all nodes (primary and replicas) within the specified AZ if they exist.
        advanced_config (Optional[AdvancedGlideClientConfiguration]): Advanced configuration settings for the client,
            see `AdvancedGlideClientConfiguration`.
        compression (Optional[CompressionConfiguration]): Configuration for automatic compression of values.
            When enabled, the client will automatically compress values for set-type commands and decompress
            values for get-type commands. This can reduce bandwidth usage and storage requirements.
            Commands that manipulate or compare string data on the server (APPEND, INCR, GETRANGE, bit commands
            and others) are rejected with an error; see `CompressionConfiguration` for the full list.
            If not set, compression is disabled.
        read_only (bool): When True, enables read-only mode for the standalone client.
            In read-only mode:
            - The client skips primary node detection (INFO REPLICATION command)
            - Write commands are blocked and will return an error
            - All connected nodes are treated as valid read targets
            - If no ReadFrom strategy is specified, defaults to PreferReplica
            This is useful for connecting to replica-only deployments or when you want to
            prevent accidental write operations.
            Note: read_only mode is not compatible with AZAffinity, AZAffinityReplicasAndPrimary, or
            AZAffinityAllNodes read strategies.
            Defaults to False.
        client_side_cache (Optional[ClientSideCache]): Configuration for client-side caching.
            See `ClientSideCache` for caching behavior details, supported commands, and expiration semantics.

            In order for 2 clients to share the same cache, they must be
            created with the same ``ClientSideCache`` instance.

            - Clients with different ``ClientSideCache`` instances will have separate caches,
              even if the configurations are identical.
            - Clients using different DBs cannot share the same cache.
            - Clients using different ACL users cannot share the same cache.
        node_discovery_mode (NodeDiscoveryMode): Controls how the client discovers node roles
            and topology in standalone mode. If not set, `STANDARD` will be used.
    """

    class PubSubChannelModes(IntEnum):
        """
        Describes pubsub subsciption modes.
        See [valkey.io](https://valkey.io/docs/topics/pubsub/) for more details
        """

        Exact = 0
        """ Use exact channel names """
        Pattern = 1
        """ Use channel name patterns """

    @dataclass
    class PubSubSubscriptions:
        """Describes pubsub configuration for standalone mode client.

        Attributes:
            channels_and_patterns (Dict[GlideClientConfiguration.PubSubChannelModes, Set[str]]):
                Channels and patterns by modes.
            callback (Optional[Callable[[PubSubMsg, Any], None]]):
                Optional callback to accept the incomming messages.
            context (Any):
                Arbitrary context to pass to the callback.
        """

        channels_and_patterns: Dict[
            GlideClientConfiguration.PubSubChannelModes, Set[str]
        ]
        callback: Optional[Callable[[PubSubMsg, Any], None]]
        context: Any

    @dataclass
    class PubSubState:
        desired_subscriptions: Dict[
            GlideClientConfiguration.PubSubChannelModes, Set[str]
        ]
        actual_subscriptions: Dict[
            GlideClientConfiguration.PubSubChannelModes, Set[str]
        ]

    def __init__(
        self,
        addresses: List[NodeAddress],
        use_tls: bool = False,
        credentials: Optional[ServerCredentials] = None,
        read_from: ReadFrom = ReadFrom.PRIMARY,
        request_timeout: Optional[int] = None,
        reconnect_strategy: Optional[BackoffStrategy] = None,
        database_id: Optional[int] = None,
        client_name: Optional[str] = None,
        protocol: ProtocolVersion = ProtocolVersion.RESP3,
        pubsub_subscriptions: Optional[PubSubSubscriptions] = None,
        inflight_requests_limit: Optional[int] = None,
        client_az: Optional[str] = None,
        advanced_config: Optional[AdvancedGlideClientConfiguration] = None,
        lazy_connect: Optional[bool] = None,
        compression: Optional[CompressionConfiguration] = None,
        read_only: bool = False,
        client_side_cache: Optional[ClientSideCache] = None,
        node_discovery_mode: NodeDiscoveryMode = NodeDiscoveryMode.STANDARD,
        address_resolver: Optional[Callable[[str, int], Tuple[str, int]]] = None,
        client_circuit_breaker: Optional[ClientCircuitBreakerConfiguration] = None,
        lib_name: Optional[str] = None,
        client_info_tag: Optional[str] = None,
        rdma: Optional[RdmaConfiguration] = None,
    ):
        super().__init__(
            addresses=addresses,
            use_tls=use_tls,
            credentials=credentials,
            read_from=read_from,
            request_timeout=request_timeout,
            reconnect_strategy=reconnect_strategy,
            database_id=database_id,
            client_name=client_name,
            lib_name=lib_name,
            client_info_tag=client_info_tag,
            protocol=protocol,
            inflight_requests_limit=inflight_requests_limit,
            client_az=client_az,
            advanced_config=advanced_config,
            lazy_connect=lazy_connect,
            compression=compression,
            rdma=rdma,
            client_side_cache=client_side_cache,
            address_resolver=address_resolver,
            client_circuit_breaker=client_circuit_breaker,
        )
        self.pubsub_subscriptions = pubsub_subscriptions
        self.read_only = read_only
        self.node_discovery_mode = node_discovery_mode

    def _create_a_protobuf_conn_request(
        self, cluster_mode: bool = False
    ) -> ConnectionRequest:
        assert cluster_mode is False
        request = super()._create_a_protobuf_conn_request(cluster_mode)

        # Set read_only mode
        request.read_only = self.read_only

        # Set node discovery mode
        request.node_discovery_mode = self.node_discovery_mode.value

        if self.pubsub_subscriptions:
            # TODO #7683: Remove if redundant once glide-core rejects Pub/Sub with RESP2.
            if self.protocol == ProtocolVersion.RESP2:
                raise ConfigurationError(
                    "PubSub subscriptions require RESP3 protocol, but RESP2 was configured."
                )
            if (
                self.pubsub_subscriptions.context is not None
                and not self.pubsub_subscriptions.callback
            ):
                raise ConfigurationError(
                    "PubSub subscriptions with a context require a callback function to be configured."
                )
            for (
                channel_type,
                channels_patterns,
            ) in self.pubsub_subscriptions.channels_and_patterns.items():
                entry = request.pubsub_subscriptions.channels_or_patterns_by_type[
                    int(channel_type)
                ]
                for channel_pattern in channels_patterns:
                    entry.channels_or_patterns.append(str.encode(channel_pattern))

        return request

    def _get_pubsub_callback_and_context(
        self,
    ) -> Tuple[Optional[Callable[[PubSubMsg, Any], None]], Any]:
        if self.pubsub_subscriptions:
            return self.pubsub_subscriptions.callback, self.pubsub_subscriptions.context
        return None, None


class AdvancedGlideClusterClientConfiguration(AdvancedBaseClientConfiguration):
    """
    Represents the advanced configuration settings for a Glide Cluster client.

    Attributes:
        connection_timeout (Optional[int]): The duration in milliseconds to wait for a TCP/TLS connection to complete.
            This applies both during initial client creation and any reconnection that may occur during request processing.
            **Note**: A high connection timeout may lead to prolonged blocking of the entire command pipeline.
            If not explicitly set, a default value of 2000 milliseconds will be used.
        tls_config (Optional[TlsAdvancedConfiguration]): The advanced TLS configuration settings.
            This allows for more granular control of TLS behavior, such as enabling an insecure mode
            that bypasses certificate validation.
        refresh_topology_from_initial_nodes (bool): Enables refreshing the cluster topology using only the initial nodes.
            When this option is enabled, all topology updates (both the periodic checks and on-demand refreshes
            triggered by topology changes) will query only the initial nodes provided when creating the client, rather than using the internal cluster view.
        pubsub_reconciliation_interval (Optional[int]): The interval in milliseconds between PubSub subscription
            reconciliation attempts. The reconciliation process ensures that the client's desired subscriptions
            match the actual subscriptions on the server.
        submission_order (Optional[bool]): Async clients only; the sync client ignores it. When True, the client
            starts its commands in the order they were submitted, for callers that submit commands without awaiting
            earlier replies (for example with `asyncio.gather`). When False, commands may start in any order.
            If not set, the `GLIDE_SUBMISSION_ORDER` environment variable decides: "1" turns it on, anything else
            leaves it off (the default). The order is kept only with one runtime worker thread (the default
            `GLIDE_TOKIO_WORKER_THREADS`). Under load a request that finds its node connection's queue full can
            still be sent after a later request, and on a cluster client a single-node command can be sent ahead of
            a batch or multi-node command submitted before it. Keeping the order costs some throughput when the
            client's worker thread is saturated. With `lazy_connect=True`, commands submitted while the client is
            still connecting can start in any order: await one command before relying on the order.
    """

    def __init__(
        self,
        connection_timeout: Optional[int] = None,
        tls_config: Optional[TlsAdvancedConfiguration] = None,
        refresh_topology_from_initial_nodes: bool = False,
        tcp_nodelay: Optional[bool] = None,
        pubsub_reconciliation_interval: Optional[int] = None,
        submission_order: Optional[bool] = None,
    ):
        super().__init__(
            connection_timeout,
            tls_config,
            tcp_nodelay,
            pubsub_reconciliation_interval,
            submission_order,
        )
        self.refresh_topology_from_initial_nodes = refresh_topology_from_initial_nodes

    def _create_a_protobuf_conn_request(
        self, request: ConnectionRequest
    ) -> ConnectionRequest:
        super()._create_a_protobuf_conn_request(request)

        request.refresh_topology_from_initial_nodes = (
            self.refresh_topology_from_initial_nodes
        )
        return request


class GlideClusterClientConfiguration(BaseClientConfiguration):
    """
    Represents the configuration settings for a Cluster Glide client.

    Attributes:
        addresses (List[NodeAddress]): DNS Addresses and ports of known nodes in the cluster.
            The list can be partial, as the client will attempt to map out the cluster and find all nodes.
            Unix domain socket addresses are not supported in cluster mode.
            For example::

                [
                    NodeAddress("sample-address-0001.use1.cache.amazonaws.com", 6379),
                ]

        use_tls (bool): True if communication with the cluster should use Transport Level Security.
                For advanced tls configuration, please use `AdvancedGlideClusterClientConfiguration`.
        credentials (ServerCredentials): Credentials for authentication process.
                If none are set, the client will not authenticate itself with the server.
        read_from (ReadFrom): If not set, `PRIMARY` will be used.
        request_timeout (Optional[int]):  The duration in milliseconds that the client should wait for a request to complete.
            This duration encompasses sending the request, awaiting for a response from the server, and any required
            reconnection or retries.
            If the specified timeout is exceeded for a pending request, it will result in a timeout error. If not explicitly
            set, a default value of 250 milliseconds will be used.
        reconnect_strategy (Optional[BackoffStrategy]): Strategy used to determine how and when to reconnect, in case of
            connection failures.
            If not set, a default backoff strategy will be used.
        database_id (Optional[int]): Index of the logical database to connect to.
        client_name (Optional[str]): Client name to be used for the client. Will be used with CLIENT SETNAME command during
            connection establishment.
        lib_name (Optional[str]): Library name to be used for the client. Will be used with CLIENT SETINFO LIB-NAME command
            during connection establishment. Useful for identifying a wrapping library or framework in
            ``CLIENT INFO``/``CLIENT LIST`` output. Every character in a non-empty value must be printable ASCII
            from ``!`` (U+0021) through ``~`` (U+007E), inclusive, excluding ``(`` and ``)``.
            An empty value is treated as unset.
            If not set, a client-specific default is used.
        client_info_tag (Optional[str]): Optional tag appended to the library name in parentheses
            (e.g. ``GlidePy(my-framework:1.2.3)``), preserving the underlying GLIDE library identity while
            attributing a wrapping library or framework in ``CLIENT INFO``/``CLIENT LIST`` output. Applied on top of
            the default library name or a configured ``lib_name``. Every character in a non-empty value must be
            printable ASCII from ``!`` (U+0021) through ``~`` (U+007E), inclusive, excluding ``(`` and ``)``.
            An empty value is treated as unset.
        protocol (ProtocolVersion): The version of the RESP protocol to communicate with the server.
        periodic_checks (Union[PeriodicChecksStatus, PeriodicChecksManualInterval]): Configure the periodic topology checks.
            These checks evaluate changes in the cluster's topology, triggering a slot refresh when detected.
            Periodic checks ensure a quick and efficient process by querying a limited number of nodes.
            Defaults to PeriodicChecksStatus.ENABLED_DEFAULT_CONFIGS.
        pubsub_subscriptions (Optional[GlideClusterClientConfiguration.PubSubSubscriptions]): Pubsub subscriptions to be used
            for the client.
            Will be applied via SUBSCRIBE/PSUBSCRIBE/SSUBSCRIBE commands during connection establishment.
        inflight_requests_limit (Optional[int]): The maximum number of concurrent requests allowed to be in-flight
            (sent but not yet completed).
            This limit is used to control the memory usage and prevent the client from overwhelming the server or getting
            stuck in case of a queue backlog.
            If not set, a default value will be used.
        recovery_requests_queue_size (Optional[int]): The maximum number of requests to buffer in the
            recovery queue when a cluster reconnect is in progress. Buffered requests are retried
            transparently after reconnection. Requests beyond this limit are failed immediately to
            provide bounded memory usage.
            Set to 0 to disable the recovery queue and use fail-fast behavior.
            If not set, a default value of 1000 will be used.
        client_az (Optional[str]): Availability Zone of the client.
            If ReadFrom strategy is AZAffinity, this setting ensures that readonly commands are directed to replicas within
            the specified AZ if exits.
            If ReadFrom strategy is AZAffinityReplicasAndPrimary, this setting ensures that readonly commands are directed to
            nodes (first replicas then primary) within the specified AZ if they exist.
            If ReadFrom strategy is AZAffinityAllNodes, this setting ensures that readonly commands are spread equally
            among all nodes (primary and replicas) within the specified AZ if they exist.
        advanced_config (Optional[AdvancedGlideClusterClientConfiguration]) : Advanced configuration settings for the client,
            see `AdvancedGlideClusterClientConfiguration`.
        compression (Optional[CompressionConfiguration]): Configuration for automatic compression of values.
            When enabled, the client will automatically compress values for set-type commands and decompress
            values for get-type commands. This can reduce bandwidth usage and storage requirements.
            Commands that manipulate or compare string data on the server (APPEND, INCR, GETRANGE, bit commands
            and others) are rejected with an error; see `CompressionConfiguration` for the full list.
            If not set, compression is disabled.
        client_side_cache (Optional[ClientSideCache]): Configuration for client-side caching.
            See `ClientSideCache` for caching behavior details, supported commands, and expiration semantics.

            In order for 2 clients to share the same cache, they must be
            created with the same ``ClientSideCache`` instance.

            - Clients with different ``ClientSideCache`` instances will have separate caches,
              even if the configurations are identical.
            - Clients using different DBs cannot share the same cache.
            - Clients using different ACL users cannot share the same cache.
        search_coordinator (Optional[bool]): Opt-in routing mode for the valkey-search commands `FT.SEARCH`,
            `FT.AGGREGATE` and `FT.PROFILE`. Cluster mode only.

            When set to `True`, these commands (without `WITHCURSOR` or `LOCALONLY`) are routed to a random slot,
            which spreads queries across the shards of the cluster. Only the slot changes; `read_from` still picks
            the node within that shard.

            Requires the valkey-search coordinator (the module loaded with `--use-coordinator`) to be running on
            every shard. Without it, queries fail with `Index not found` on shards that do not hold the index,
            or, when the index exists on every primary, return only the documents of the shard they reach.

            If not set, the commands are routed by the slot of the index name (equivalent to `False`).

    Note:
        Currently, the reconnection strategy in cluster mode is not configurable, and exponential backoff
        with fixed values is used.
    """

    class PubSubChannelModes(IntEnum):
        """
        Describes pubsub subsciption modes.
        See [valkey.io](https://valkey.io/docs/topics/pubsub/) for more details
        """

        Exact = 0
        """ Use exact channel names """
        Pattern = 1
        """ Use channel name patterns """
        Sharded = 2
        """ Use sharded pubsub. Available since Valkey 7.0.0. """

    @dataclass
    class PubSubSubscriptions:
        """Describes pubsub configuration for cluster mode client.

        Attributes:
            channels_and_patterns (Dict[GlideClusterClientConfiguration.PubSubChannelModes, Set[str]]):
                Channels and patterns by modes.
            callback (Optional[Callable[[PubSubMsg, Any], None]]):
                Optional callback to accept the incoming messages.
            context (Any):
                Arbitrary context to pass to the callback.
        """

        channels_and_patterns: Dict[
            GlideClusterClientConfiguration.PubSubChannelModes, Set[str]
        ]
        callback: Optional[Callable[[PubSubMsg, Any], None]]
        context: Any

    @dataclass
    class PubSubState:
        desired_subscriptions: Dict[
            GlideClusterClientConfiguration.PubSubChannelModes, Set[str]
        ]
        actual_subscriptions: Dict[
            GlideClusterClientConfiguration.PubSubChannelModes, Set[str]
        ]

    def __init__(
        self,
        addresses: List[NodeAddress],
        use_tls: bool = False,
        credentials: Optional[ServerCredentials] = None,
        read_from: ReadFrom = ReadFrom.PRIMARY,
        request_timeout: Optional[int] = None,
        reconnect_strategy: Optional[BackoffStrategy] = None,
        database_id: Optional[int] = None,
        client_name: Optional[str] = None,
        protocol: ProtocolVersion = ProtocolVersion.RESP3,
        periodic_checks: Union[
            PeriodicChecksStatus, PeriodicChecksManualInterval
        ] = PeriodicChecksStatus.ENABLED_DEFAULT_CONFIGS,
        pubsub_subscriptions: Optional[PubSubSubscriptions] = None,
        inflight_requests_limit: Optional[int] = None,
        recovery_requests_queue_size: Optional[int] = None,
        client_az: Optional[str] = None,
        advanced_config: Optional[AdvancedGlideClusterClientConfiguration] = None,
        lazy_connect: Optional[bool] = None,
        compression: Optional[CompressionConfiguration] = None,
        client_side_cache: Optional[ClientSideCache] = None,
        address_resolver: Optional[Callable[[str, int], Tuple[str, int]]] = None,
        client_circuit_breaker: Optional[ClientCircuitBreakerConfiguration] = None,
        lib_name: Optional[str] = None,
        client_info_tag: Optional[str] = None,
        rdma: Optional[RdmaConfiguration] = None,
        search_coordinator: Optional[bool] = None,
    ):
        super().__init__(
            addresses=addresses,
            use_tls=use_tls,
            credentials=credentials,
            read_from=read_from,
            request_timeout=request_timeout,
            reconnect_strategy=reconnect_strategy,
            database_id=database_id,
            client_name=client_name,
            lib_name=lib_name,
            client_info_tag=client_info_tag,
            protocol=protocol,
            inflight_requests_limit=inflight_requests_limit,
            client_az=client_az,
            advanced_config=advanced_config,
            lazy_connect=lazy_connect,
            compression=compression,
            rdma=rdma,
            client_side_cache=client_side_cache,
            address_resolver=address_resolver,
            client_circuit_breaker=client_circuit_breaker,
        )
        self.periodic_checks = periodic_checks
        self.pubsub_subscriptions = pubsub_subscriptions
        self.recovery_requests_queue_size = recovery_requests_queue_size
        self.search_coordinator = search_coordinator

    def _create_a_protobuf_conn_request(
        self, cluster_mode: bool = False
    ) -> ConnectionRequest:
        assert cluster_mode is True
        request = super()._create_a_protobuf_conn_request(cluster_mode)
        if type(self.periodic_checks) is PeriodicChecksManualInterval:
            request.periodic_checks_manual_interval.duration_in_sec = (
                self.periodic_checks.duration_in_sec
            )
        elif self.periodic_checks == PeriodicChecksStatus.DISABLED:
            request.periodic_checks_disabled.SetInParent()

        if self.pubsub_subscriptions:
            # TODO #7683: Remove if redundant once glide-core rejects Pub/Sub with RESP2.
            if self.protocol == ProtocolVersion.RESP2:
                raise ConfigurationError(
                    "PubSub subscriptions require RESP3 protocol, but RESP2 was configured."
                )
            if (
                self.pubsub_subscriptions.context is not None
                and not self.pubsub_subscriptions.callback
            ):
                raise ConfigurationError(
                    "PubSub subscriptions with a context require a callback function to be configured."
                )
            for (
                channel_type,
                channels_patterns,
            ) in self.pubsub_subscriptions.channels_and_patterns.items():
                entry = request.pubsub_subscriptions.channels_or_patterns_by_type[
                    int(channel_type)
                ]
                for channel_pattern in channels_patterns:
                    entry.channels_or_patterns.append(str.encode(channel_pattern))

        if self.lazy_connect is not None:
            request.lazy_connect = self.lazy_connect
        if self.recovery_requests_queue_size is not None:
            request.recovery_requests_queue_size = self.recovery_requests_queue_size
        if self.search_coordinator is not None:
            request.search_coordinator = self.search_coordinator
        return request

    def _get_pubsub_callback_and_context(
        self,
    ) -> Tuple[Optional[Callable[[PubSubMsg, Any], None]], Any]:
        if self.pubsub_subscriptions:
            return self.pubsub_subscriptions.callback, self.pubsub_subscriptions.context
        return None, None


def _load_pem_file(path: str, label: str) -> bytes:
    """Read a PEM file and return its contents.

    ``label`` is embedded verbatim in error messages ("Certificate",
    "Client certificate", "Client key") so callers can report which
    file failed. Missing files raise ``FileNotFoundError``;
    empty or unreadable files raise ``ConfigurationError``.
    """
    try:
        with open(path, "rb") as f:
            data = f.read()
    except FileNotFoundError:
        raise FileNotFoundError(f"{label} file not found: {path}")
    except PermissionError as exc:
        raise ConfigurationError(
            f"{label} file is not readable ({path}): {exc}"
        ) from exc
    except OSError as exc:
        raise ConfigurationError(
            f"Failed to read {label.lower()} file {path}: {exc}"
        ) from exc

    if len(data) == 0:
        raise ConfigurationError(f"{label} file is empty: {path}")

    return data


def load_root_certificates_from_file(path: str) -> bytes:
    """
    Load PEM-encoded root certificates from a file.

    This is a convenience function for loading custom root certificates from disk
    to be used with TlsAdvancedConfiguration.

    Args:
        path (str): The file path to the PEM-encoded certificate file.

    Returns:
        bytes: The certificate data in PEM format.

    Raises:
        FileNotFoundError: If the certificate file does not exist.
        ConfigurationError: If the certificate file is empty.

    Example usage::

        from glide import load_root_certificates_from_file, TlsAdvancedConfiguration

        certs = load_root_certificates_from_file('/path/to/ca-cert.pem')
        tls_config = TlsAdvancedConfiguration(root_pem_cacerts=certs)
    """
    return _load_pem_file(path, "Certificate")


def load_client_certificate_from_file(path: str) -> bytes:
    """
    Load PEM-encoded client certificate from a file for mTLS authentication.

    This is a convenience function for loading client certificates from disk
    to be used with TlsAdvancedConfiguration for mutual TLS (mTLS).

    Args:
        path (str): The file path to the PEM-encoded client certificate file.

    Returns:
        bytes: The client certificate data in PEM format.

    Raises:
        FileNotFoundError: If the certificate file does not exist.
        ConfigurationError: If the certificate file is empty.
    """
    return _load_pem_file(path, "Client certificate")


def load_client_key_from_file(path: str) -> bytes:
    """
    Load PEM-encoded client private key from a file for mutual TLS authentication.

    This is a convenience function for loading client private keys from disk
    to be used with TlsAdvancedConfiguration for mutual TLS (mTLS).

    Args:
        path (str): The file path to the PEM-encoded client private key file.

    Returns:
        bytes: The client private key data in PEM format.

    Raises:
        FileNotFoundError: If the key file does not exist.
        ConfigurationError: If the key file is empty.
    """
    return _load_pem_file(path, "Client key")


def load_client_certificate_and_key_from_file(
    cert_path: StrPath,
    key_path: StrPath,
) -> Tuple[bytes, bytes]:
    """
    Load a PEM-encoded client certificate and its private key from disk
    for byte-based mutual TLS (mTLS).

    Both paths must exist and be non-empty. Use this helper when static,
    byte-based mTLS is desired; for automatic reload from disk, pass
    ``client_cert_path`` / ``client_key_path`` to
    ``TlsAdvancedConfiguration`` instead.

    Args:
        cert_path: Path to the PEM-encoded client certificate file.
        key_path: Path to the PEM-encoded client private key file.

    Returns:
        Tuple of ``(cert_bytes, key_bytes)`` in PEM format.

    Raises:
        FileNotFoundError: If either file does not exist.
        ConfigurationError: If either file is empty or unreadable.

    Example::

        from glide import (
            TlsAdvancedConfiguration,
            load_client_certificate_and_key_from_file,
        )

        cert, key = load_client_certificate_and_key_from_file(
            "/etc/mtls/client-cert.pem",
            "/etc/mtls/client-key.pem",
        )
        tls_config = TlsAdvancedConfiguration(
            client_cert_pem=cert,
            client_key_pem=key,
        )
    """
    cert = load_client_certificate_from_file(os.fspath(cert_path))
    key = load_client_key_from_file(os.fspath(key_path))
    return cert, key
