# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

from __future__ import annotations

import base64
import json
import os
import random
from typing import Any, List, Optional, Union, cast

import pytest
from glide_shared.commands.batch import Batch, ClusterBatch
from glide_shared.commands.core_options import (
    OnlyIfEqual,
    OnlyIfNotEqual,
    ValueComparison,
)
from glide_shared.config import (
    CompressionBackend,
    CompressionConfiguration,
    GlideClientConfiguration,
    NodeAddress,
    ProtocolVersion,
)
from glide_shared.constants import OK, TEncodable
from glide_shared.exceptions import ClosingError, RequestError
from glide_sync import GlideClient, GlideClusterClient, TGlideClient
from pytest import param

from tests.sync_tests.conftest import create_sync_client
from tests.utils.utils import (
    create_sync_client_config,
    get_random_string,
    sync_check_if_server_version_lt,
)


# Data Generation Functions
def generate_compressible_text(size_bytes: int) -> str:
    """Generate highly compressible text (repeated patterns)."""
    pattern = "A" * 10 + "B" * 10 + "C" * 10
    return (pattern * (size_bytes // len(pattern) + 1))[:size_bytes]


def generate_json_data(size_bytes: int) -> str:
    """Generate JSON-like structured data."""
    base_obj = {
        "id": 12345,
        "name": "Test User",
        "email": "test@example.com",
        "description": "A" * 100,
        "metadata": {"key": "value"},
        "tags": ["tag1", "tag2", "tag3"],
    }
    json_str = json.dumps(base_obj)
    return (json_str * (size_bytes // len(json_str) + 1))[:size_bytes]


def generate_xml_data(size_bytes: int) -> str:
    """Generate XML-like structured data."""
    pattern = "<record><id>123</id><name>Test</name><value>Data</value></record>"
    return (pattern * (size_bytes // len(pattern) + 1))[:size_bytes]


def generate_base64_data(size_bytes: int) -> str:
    """Generate base64 encoded data (low compressibility)."""
    binary_data = os.urandom(size_bytes // 2)
    return base64.b64encode(binary_data).decode("ascii")[:size_bytes]


def generate_unicode_text(size_bytes: int) -> str:
    """Generate text with unicode characters."""
    chars = "Hello世界🌍Привет مرحبا"
    result = chars * (size_bytes // len(chars.encode("utf-8")) + 1)
    return result.encode("utf-8")[:size_bytes].decode("utf-8", errors="ignore")


# Names a real backend so the decoder runs, on a payload it rejects.
HEADER_SHAPED_PLAIN = b"\x00\x01\x02\x00\x01zzzz"


def exec_gets(
    client: TGlideClient, is_atomic: bool, keys: List[str]
) -> Optional[List[Any]]:
    if isinstance(client, GlideClient):
        batch = Batch(is_atomic=is_atomic)
        for key in keys:
            batch.get(key)
        return client.exec(batch, raise_on_error=True)
    cluster_batch = ClusterBatch(is_atomic=is_atomic)
    for key in keys:
        cluster_batch.get(key)
    return cast(GlideClusterClient, client).exec(cluster_batch, raise_on_error=True)


def exec_size_limit_batch(
    client: TGlideClient, is_atomic: bool, big_key: str, marker_key: str
) -> Optional[List[Any]]:
    """Runs SET marker, GET big, GET marker, MGET [marker, big] with raise_on_error=False."""
    if isinstance(client, GlideClient):
        batch = Batch(is_atomic=is_atomic)
        batch.set(marker_key, "written").get(big_key).get(marker_key).mget(
            [marker_key, big_key]
        )
        return client.exec(batch, raise_on_error=False)
    cluster_batch = ClusterBatch(is_atomic=is_atomic)
    cluster_batch.set(marker_key, "written").get(big_key).get(marker_key).mget(
        [marker_key, big_key]
    )
    return cast(GlideClusterClient, client).exec(cluster_batch, raise_on_error=False)


def generate_mixed_size_list(count: int, min_size: int, max_size: int) -> List[str]:
    """Generate list of strings with varying sizes."""
    return [
        generate_compressible_text(random.randint(min_size, max_size))
        for _ in range(count)
    ]


# Test Fixtures
@pytest.fixture
def compression_client(request, cluster_mode, protocol):
    """Create client with compression enabled using ZSTD backend."""
    client = create_sync_client(
        request,
        cluster_mode,
        protocol=protocol,
        enable_compression=True,
    )
    yield client
    client.close()


@pytest.fixture
def no_compression_client(request, cluster_mode, protocol):
    """Create client without compression (default behavior)."""
    client = create_sync_client(
        request,
        cluster_mode,
        protocol=protocol,
        enable_compression=False,
    )
    yield client
    client.close()


class TestBasicCompression:
    """Test basic compression functionality."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "data_size", [512, 1024, 10240, 102400, 1048576]
    )  # 512B, 1KB, 10KB, 100KB, 1MB
    def test_compression_basic_set_get(
        self, compression_client: TGlideClient, data_size: int
    ):
        """Verify basic SET/GET operations work with compression."""
        key = f"test_compression_{data_size}_{get_random_string(8)}"
        value = generate_compressible_text(data_size)

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Set value with compression
        assert compression_client.set(key, value) == OK

        # Get value and verify it matches
        retrieved = compression_client.get(key)
        assert retrieved == value.encode()

        # Verify compression was applied (all sizes are >= 64B threshold)
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), f"Compression should be applied for {data_size}B value"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Cleanup
        compression_client.delete([key])

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_min_size_threshold(self, compression_client: TGlideClient):
        """Verify min_compression_size threshold is respected."""
        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_skipped = initial_stats["compression_skipped_count"]
        initial_compressed = initial_stats["total_values_compressed"]

        # Test values below threshold (should be skipped)
        for size in [32, 48, 63]:
            key = f"below_threshold_{size}_{get_random_string(8)}"
            value = generate_compressible_text(size)

            # Set value
            compression_client.set(key, value)
            assert compression_client.get(key) == value.encode()

            # Check statistics: compression should have been skipped
            stats = compression_client.get_statistics()
            skipped_count = stats["compression_skipped_count"]
            compressed_count = stats["total_values_compressed"]

            assert skipped_count > initial_skipped, (
                f"Size {size}: Compression should be skipped below threshold. "
                f"Skipped: {skipped_count}, Initial: {initial_skipped}"
            )

            assert compressed_count == initial_compressed, (
                f"Size {size}: No values should be compressed below threshold. "
                f"Compressed: {compressed_count}, Initial: {initial_compressed}"
            )

            # Update baseline for next iteration
            initial_skipped = skipped_count

            compression_client.delete([key])

        # Test values at/above threshold (should be compressed)
        for size in [64, 128, 256]:
            key = f"above_threshold_{size}_{get_random_string(8)}"
            value = generate_compressible_text(size)

            # Set value
            compression_client.set(key, value)
            assert compression_client.get(key) == value.encode()

            # Check statistics: compression should have been applied
            stats = compression_client.get_statistics()
            compressed_count = stats["total_values_compressed"]

            assert compressed_count > initial_compressed, (
                f"Size {size}: Compression should be applied at/above threshold. "
                f"Compressed: {compressed_count}, Initial: {initial_compressed}"
            )

            # Update baseline for next iteration
            initial_compressed = compressed_count

            compression_client.delete([key])

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_disabled_by_default(self, no_compression_client: TGlideClient):
        """Verify operations work and compression is NOT applied when disabled."""
        sizes = [64, 1024, 10240, 102400]  # 64B, 1KB, 10KB, 100KB

        # Get initial statistics
        initial_stats = no_compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_skipped = initial_stats["compression_skipped_count"]

        for size in sizes:
            key = f"no_compression_{size}_{get_random_string(8)}"
            value = generate_compressible_text(size)

            # Set and get value
            assert no_compression_client.set(key, value) == OK
            assert no_compression_client.get(key) == value.encode()

            # Verify no compression was applied
            stats = no_compression_client.get_statistics()
            assert (
                stats["total_values_compressed"] == initial_compressed
            ), f"No compression should be applied when disabled. Size: {size}B"
            assert (
                stats["compression_skipped_count"] == initial_skipped
            ), f"Compression should not even be attempted when disabled. Size: {size}B"

            # Cleanup
            no_compression_client.delete([key])

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_mget_decompression(self, compression_client: TGlideClient):
        """Test MGET decompression of compressed values."""
        num_keys = 5
        keys_and_values = []

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Set multiple compressed values
        for i in range(num_keys):
            key = f"mget_test_{i}_{get_random_string(8)}"
            value = generate_compressible_text(1024)  # 1KB
            keys_and_values.append((key, value))
            compression_client.set(key, value)

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Values should be compressed"

        # Use MGET to retrieve all values
        keys = [k for k, _ in keys_and_values]
        retrieved_values = compression_client.mget(cast(List[Union[str, bytes]], keys))

        # Verify all values are properly decompressed
        for i, (key, expected_value) in enumerate(keys_and_values):
            retrieved = retrieved_values[i]
            assert isinstance(
                retrieved, bytes
            ), f"MGET should return bytes for key {key}"
            assert retrieved.decode() == expected_value, (
                f"MGET should return decompressed value for key {key}. "
                f"Expected: {expected_value[:50]}..., Got: {retrieved.decode()[:50]}..."
            )

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], keys))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_mget_keeps_header_shaped_neighbour(
        self, compression_client: TGlideClient, no_compression_client: TGlideClient
    ):
        compressed_key = f"{{mget_collision}}_compressed_{get_random_string(8)}"
        plain_key = f"{{mget_collision}}_plain_{get_random_string(8)}"
        value = generate_compressible_text(1024)
        assert compression_client.set(compressed_key, value) == OK
        assert no_compression_client.set(plain_key, HEADER_SHAPED_PLAIN) == OK

        for keys, expected in (
            ([compressed_key, plain_key], [value.encode(), HEADER_SHAPED_PLAIN]),
            ([plain_key, compressed_key], [HEADER_SHAPED_PLAIN, value.encode()]),
        ):
            assert (
                compression_client.mget(cast(List[Union[str, bytes]], keys)) == expected
            )

        no_compression_client.delete(
            cast(List[Union[str, bytes]], [compressed_key, plain_key])
        )

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_getex_decompression(self, compression_client: TGlideClient):
        """Test GETEX decompression of compressed values."""
        key = f"getex_test_{get_random_string(8)}"
        value = generate_compressible_text(1024)  # 1KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Set compressed value
        compression_client.set(key, value)

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Value should be compressed"

        # Use GETEX to retrieve (without setting expiration)
        retrieved = compression_client.getex(key, None)  # type: ignore[arg-type]

        # Verify value is properly decompressed
        assert isinstance(retrieved, bytes), "GETEX should return bytes"
        assert retrieved.decode() == value, (
            f"GETEX should return decompressed value. "
            f"Expected: {value[:50]}..., Got: {retrieved.decode()[:50]}..."
        )

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_getdel_decompression(self, compression_client: TGlideClient):
        """Test GETDEL decompression of compressed values."""
        key = f"getdel_test_{get_random_string(8)}"
        value = generate_compressible_text(1024)  # 1KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Set compressed value
        compression_client.set(key, value)

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Value should be compressed"

        # Use GETDEL to retrieve and delete
        retrieved = compression_client.getdel(key)

        # Verify value is properly decompressed
        assert isinstance(retrieved, bytes), "GETDEL should return bytes"
        assert retrieved.decode() == value, (
            f"GETDEL should return decompressed value. "
            f"Expected: {value[:50]}..., Got: {retrieved.decode()[:50]}..."
        )

        # Verify key was deleted
        assert compression_client.get(key) is None, "GETDEL should delete the key"

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_mset_compression(self, compression_client: TGlideClient):
        """Test MSET compression of values."""
        num_keys = 5
        key_value_map = {}

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Create key-value pairs
        for i in range(num_keys):
            key = f"mset_test_{i}_{get_random_string(8)}"
            value = generate_compressible_text(1024)  # 1KB
            key_value_map[key] = value

        # Use MSET to set all values
        compression_client.mset(
            cast(dict[Union[str, bytes], Union[str, bytes]], key_value_map)
        )

        # Verify compression was applied to all values
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count >= num_keys
        ), f"MSET should compress values above threshold. Compressed: {compressed_count}, Expected: >= {num_keys}"

        # Verify all values can be retrieved and decompressed
        for key, expected_value in key_value_map.items():
            retrieved = compression_client.get(key)
            assert retrieved == expected_value.encode(), f"Value mismatch for key {key}"

        # Cleanup
        keys_to_delete = cast(List[Union[str, bytes]], list(key_value_map.keys()))
        compression_client.delete(keys_to_delete)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_msetnx_compression(self, compression_client: TGlideClient):
        """Test MSETNX compression of values."""
        num_keys = 5
        key_value_map = {}

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Create key-value pairs with unique keys to ensure MSETNX succeeds
        for i in range(num_keys):
            key = f"{{msetnx_test}}_{i}_{get_random_string(8)}"
            value = generate_compressible_text(1024)  # 1KB
            key_value_map[key] = value

        # Use MSETNX to set all values
        result = compression_client.msetnx(
            cast(dict[Union[str, bytes], Union[str, bytes]], key_value_map)
        )
        assert result is True, "MSETNX should succeed for new keys"

        # Verify compression was applied to all values
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count >= num_keys
        ), f"MSETNX should compress values above threshold. Compressed: {compressed_count}, Expected: >= {num_keys}"

        # Verify all values can be retrieved and decompressed
        for key, expected_value in key_value_map.items():
            retrieved = compression_client.get(key)
            assert retrieved == expected_value.encode(), f"Value mismatch for key {key}"

        # Cleanup
        keys_to_delete = cast(List[Union[str, bytes]], list(key_value_map.keys()))
        compression_client.delete(keys_to_delete)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_setex_compression(self, compression_client: TGlideClient):
        """Test SETEX compression of values."""
        key = f"setex_test_{get_random_string(8)}"
        value = generate_compressible_text(1024)  # 1KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Use SETEX via custom command
        result = compression_client.custom_command(
            cast(List[Union[str, bytes]], ["SETEX", key, "10", value])
        )
        assert result == OK

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "SETEX should compress values above threshold"

        # Verify value can be retrieved and decompressed
        retrieved = compression_client.get(key)
        assert (
            retrieved == value.encode()
        ), "SETEX value should be decompressed correctly"

        # Verify expiration was set
        ttl = compression_client.ttl(key)
        assert ttl > 0 and ttl <= 10, "SETEX should set expiration"

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_psetex_compression(self, compression_client: TGlideClient):
        """Test PSETEX compression of values."""
        key = f"psetex_test_{get_random_string(8)}"
        value = generate_compressible_text(1024)  # 1KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Use PSETEX via custom command (10000ms = 10s)
        result = compression_client.custom_command(
            cast(List[Union[str, bytes]], ["PSETEX", key, "10000", value])
        )
        assert result == OK

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "PSETEX should compress values above threshold"

        # Verify value can be retrieved and decompressed
        retrieved = compression_client.get(key)
        assert (
            retrieved == value.encode()
        ), "PSETEX value should be decompressed correctly"

        # Verify expiration was set
        ttl = compression_client.ttl(key)
        assert ttl > 0 and ttl <= 10, "PSETEX should set expiration"

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_setnx_compression(self, compression_client: TGlideClient):
        """Test SETNX compression of values."""
        key = f"setnx_test_{get_random_string(8)}"
        value = generate_compressible_text(1024)  # 1KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Use SETNX via custom command
        result = compression_client.custom_command(
            cast(List[Union[str, bytes]], ["SETNX", key, value])
        )
        assert result == 1  # SETNX returns 1 when key is set

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "SETNX should compress values above threshold"

        # Verify value can be retrieved and decompressed
        retrieved = compression_client.get(key)
        assert (
            retrieved == value.encode()
        ), "SETNX value should be decompressed correctly"

        # Verify SETNX doesn't overwrite existing key
        result2 = compression_client.custom_command(
            cast(List[Union[str, bytes]], ["SETNX", key, "different_value"])
        )
        assert result2 == 0  # SETNX returns 0 when key already exists

        # Value should remain unchanged
        retrieved2 = compression_client.get(key)
        assert retrieved2 == value.encode(), "SETNX should not overwrite existing key"

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_custom_command_decompression(
        self, compression_client: TGlideClient
    ):
        """Test custom command decompression of compressed values."""
        key = f"custom_test_{get_random_string(8)}"
        value = generate_compressible_text(1024)  # 1KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Set compressed value using regular SET
        compression_client.set(key, value)

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Value should be compressed"

        # Use custom GET command to retrieve value
        retrieved = compression_client.custom_command(
            cast(List[Union[str, bytes]], ["GET", key])
        )

        # Verify value is properly decompressed
        assert isinstance(retrieved, bytes), "Custom GET should return bytes"
        assert retrieved.decode() == value, (
            f"Custom GET should return decompressed value. "
            f"Expected: {value[:50]}..., Got: {retrieved.decode()[:50]}..."
        )

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_custom_mget_decompression(
        self, compression_client: TGlideClient
    ):
        """Test custom MGET command decompression of compressed values."""
        num_keys = 3
        keys_and_values = []

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # Set multiple compressed values
        for i in range(num_keys):
            key = f"custom_mget_test_{i}_{get_random_string(8)}"
            value = generate_compressible_text(1024)  # 1KB
            keys_and_values.append((key, value))
            compression_client.set(key, value)

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Values should be compressed"

        # Use custom MGET command to retrieve all values
        keys = [k for k, _ in keys_and_values]
        retrieved_values = compression_client.custom_command(
            cast(List[Union[str, bytes]], ["MGET"] + keys)
        )

        # Verify all values are properly decompressed
        assert isinstance(retrieved_values, list), "Custom MGET should return a list"
        assert len(retrieved_values) == num_keys, f"Should return {num_keys} values"

        for i, (key, expected_value) in enumerate(keys_and_values):
            retrieved = retrieved_values[i]
            assert isinstance(
                retrieved, bytes
            ), f"Custom MGET should return bytes for key {key}"
            assert retrieved.decode() == expected_value, (
                f"Custom MGET should return decompressed value for key {key}. "
                f"Expected: {expected_value[:50]}..., Got: {retrieved.decode()[:50]}..."
            )

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], keys))


class TestCompressionDataTypes:
    """Test compression with different data types."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "data_type,generator",
        [
            ("compressible_text", generate_compressible_text),
            ("json", generate_json_data),
            ("xml", generate_xml_data),
            ("base64", generate_base64_data),
            ("unicode", generate_unicode_text),
        ],
    )
    @pytest.mark.parametrize("size", [1024, 10240, 102400])  # 1KB, 10KB, 100KB
    def test_compression_string_types(
        self, compression_client: TGlideClient, data_type: str, generator, size: int
    ):
        """Test compression with different string content types."""
        key = f"test_{data_type}_{size}_{get_random_string(8)}"
        value = generator(size)

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Set value
        assert compression_client.set(key, value) == OK

        # Get and verify value
        retrieved = compression_client.get(key)
        assert retrieved == value.encode()

        # Verify compression was applied (all sizes are >= 64B threshold)
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), f"Compression should be applied for {data_type} {size}B value"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"{data_type}: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Cleanup
        compression_client.delete([key])


class TestCompressionBatch:
    """Test compression in batch/pipeline operations."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_batch_set_get(
        self, compression_client: TGlideClient, cluster_mode: bool
    ):
        """Test compression in batch operations."""
        num_keys = 100
        key_prefix = f"batch_test_{get_random_string(8)}"

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Create batch
        batch = (
            Batch(is_atomic=False)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )

        # Add SET commands to batch
        keys_and_values = []
        for i in range(num_keys):
            key = f"{key_prefix}_{i}"
            size = random.randint(1024, 10240)  # 1KB to 10KB
            value = generate_compressible_text(size)
            keys_and_values.append((key, value))
            batch.set(key, value)

        # Execute batch
        if isinstance(compression_client, GlideClient):
            results = cast(GlideClient, compression_client).exec(
                cast(Batch, batch), raise_on_error=True
            )
        else:
            results = cast(GlideClusterClient, compression_client).exec(
                cast(ClusterBatch, batch), raise_on_error=True
            )
        assert results is not None
        assert all(r == OK for r in results)

        # Verify compression was applied to all values
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count == num_keys
        ), f"All {num_keys} values should be compressed, got {compressed_count}"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Batch: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Verify values
        for key, expected_value in keys_and_values:
            retrieved = compression_client.get(key)
            assert retrieved == expected_value.encode()

        # Cleanup
        keys_to_delete: list[str | bytes] = [k for k, _ in keys_and_values]
        compression_client.delete(keys_to_delete)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_batch_mixed_sizes(
        self, compression_client: TGlideClient, cluster_mode: bool
    ):
        """Test compression with mixed value sizes in batch."""
        key_prefix = f"mixed_batch_{get_random_string(8)}"

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_skipped = initial_stats["compression_skipped_count"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Create batch with mixed sizes
        batch = (
            Batch(is_atomic=False)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )

        keys_and_values = []
        # Small values (below threshold)
        for i in range(10):
            key = f"{key_prefix}_small_{i}"
            value = generate_compressible_text(32)
            keys_and_values.append((key, value))
            batch.set(key, value)

        # Medium values
        for i in range(10):
            key = f"{key_prefix}_medium_{i}"
            value = generate_compressible_text(5120)  # 5KB
            keys_and_values.append((key, value))
            batch.set(key, value)

        # Large values
        for i in range(10):
            key = f"{key_prefix}_large_{i}"
            value = generate_compressible_text(102400)  # 100KB
            keys_and_values.append((key, value))
            batch.set(key, value)

        # Execute batch
        if isinstance(compression_client, GlideClient):
            results = cast(GlideClient, compression_client).exec(
                cast(Batch, batch), raise_on_error=True
            )
        else:
            results = cast(GlideClusterClient, compression_client).exec(
                cast(ClusterBatch, batch), raise_on_error=True
            )
        assert results is not None
        assert all(r == OK for r in results)

        # Verify statistics: 10 small values skipped, 20 medium+large compressed
        stats = compression_client.get_statistics()
        skipped_count = stats["compression_skipped_count"] - initial_skipped
        compressed_count = stats["total_values_compressed"] - initial_compressed

        assert (
            skipped_count == 10
        ), f"10 small values should be skipped, got {skipped_count}"
        assert (
            compressed_count == 20
        ), f"20 medium+large values should be compressed, got {compressed_count}"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Mixed batch: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Verify all values
        for key, expected_value in keys_and_values:
            retrieved = compression_client.get(key)
            assert retrieved == expected_value.encode()

        # Cleanup
        keys_to_delete: list[str | bytes] = [k for k, _ in keys_and_values]
        compression_client.delete(keys_to_delete)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_batch_large_payload(
        self, compression_client: TGlideClient, cluster_mode: bool
    ):
        """Test batch operations with large total payload."""
        num_keys = 1000
        value_size = 10240  # 10KB each, ~10MB total
        key_prefix = f"large_batch_{get_random_string(8)}"

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Create batch
        batch = (
            Batch(is_atomic=False)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )

        keys: list[str | bytes] = []
        value = generate_compressible_text(value_size)
        for i in range(num_keys):
            key = f"{key_prefix}_{i}"
            keys.append(key)
            batch.set(key, value)

        # Execute batch
        if isinstance(compression_client, GlideClient):
            results = cast(GlideClient, compression_client).exec(
                cast(Batch, batch), raise_on_error=True
            )
        else:
            results = cast(GlideClusterClient, compression_client).exec(
                cast(ClusterBatch, batch), raise_on_error=True
            )
        assert results is not None
        assert len(results) == num_keys
        assert all(r == OK for r in results)

        # Verify compression was applied to all values
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count == num_keys
        ), f"All {num_keys} values should be compressed, got {compressed_count}"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Large batch: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Verify a sample of values
        for i in range(0, num_keys, 100):
            retrieved = compression_client.get(keys[i])
            assert retrieved == value.encode()

        # Cleanup
        compression_client.delete(keys)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_batch_mset_mget(
        self, compression_client: TGlideClient, cluster_mode: bool
    ):
        """Test MSET/MGET compression in batch operations."""
        num_keys = 50
        key_prefix = f"batch_mset_mget_{get_random_string(8)}"
        key_value_map = {}

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Create key-value pairs
        for i in range(num_keys):
            key = f"{key_prefix}_{i}"
            value = generate_compressible_text(2048)  # 2KB each
            key_value_map[key] = value

        # Create batch with MSET
        batch = (
            Batch(is_atomic=False)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )

        # Add MSET to batch
        batch.mset(cast(dict[Union[str, bytes], Union[str, bytes]], key_value_map))

        # Execute batch
        if isinstance(compression_client, GlideClient):
            results = cast(GlideClient, compression_client).exec(
                cast(Batch, batch), raise_on_error=True
            )
        else:
            results = cast(GlideClusterClient, compression_client).exec(
                cast(ClusterBatch, batch), raise_on_error=True
            )
        assert results is not None
        assert results[0] == OK  # MSET should return OK

        # Verify compression was applied to all values
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count >= num_keys
        ), f"MSET should compress all {num_keys} values, got {compressed_count}"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Batch MSET: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Use MGET to retrieve all values and verify decompression
        keys = list(key_value_map.keys())
        retrieved_values = compression_client.mget(cast(List[Union[str, bytes]], keys))

        # Verify all values are properly decompressed
        for i, (key, expected_value) in enumerate(key_value_map.items()):
            retrieved = retrieved_values[i]
            assert isinstance(
                retrieved, bytes
            ), f"MGET should return bytes for key {key}"
            assert (
                retrieved.decode() == expected_value
            ), f"MGET should return decompressed value for key {key}"

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], keys))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_batch_mset_mget_in_batch(
        self, compression_client: TGlideClient, cluster_mode: bool
    ):
        """Test MSET and MGET both inside a batch operation with compression."""
        key_prefix = f"{{batch_mset_mget}}_{get_random_string(8)}"
        key1 = f"{key_prefix}_1"
        key2 = f"{key_prefix}_2"
        key3 = f"{key_prefix}_3"
        value1 = generate_compressible_text(1024)
        value2 = generate_compressible_text(1024)
        value3 = generate_compressible_text(1024)

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_decompressed = initial_stats["total_values_decompressed"]

        # Create batch with MSET and MGET
        batch = (
            Batch(is_atomic=False)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )

        keys_and_values = {key1: value1, key2: value2, key3: value3}
        batch.mset(cast(dict[Union[str, bytes], Union[str, bytes]], keys_and_values))
        batch.mget(cast(List[Union[str, bytes]], [key1, key2, key3]))

        # Execute batch
        if isinstance(compression_client, GlideClient):
            results = cast(GlideClient, compression_client).exec(
                cast(Batch, batch), raise_on_error=True
            )
        else:
            results = cast(GlideClusterClient, compression_client).exec(
                cast(ClusterBatch, batch), raise_on_error=True
            )
        assert results is not None
        assert len(results) == 2

        # Verify MSET result
        assert results[0] == OK

        # Verify MGET results (decompressed)
        mget_results = cast(List[Optional[bytes]], results[1])
        assert len(mget_results) == 3
        assert mget_results[0] == value1.encode()
        assert mget_results[1] == value2.encode()
        assert mget_results[2] == value3.encode()

        # Verify compression was applied
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count >= 3
        ), f"Batch MSET should compress all 3 values, got {compressed_count}"

        # Verify decompression was applied
        decompressed_count = stats["total_values_decompressed"] - initial_decompressed
        assert (
            decompressed_count >= 3
        ), f"Batch MGET should decompress all 3 values, got {decompressed_count}"

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key1, key2, key3]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_transaction_mset_mget(
        self, compression_client: TGlideClient, cluster_mode: bool
    ):
        """Test MSET and MGET in an atomic transaction with compression."""
        key_prefix = f"{{tx_mset_mget}}_{get_random_string(8)}"
        key1 = f"{key_prefix}_1"
        key2 = f"{key_prefix}_2"
        key3 = f"{key_prefix}_3"
        value1 = generate_compressible_text(1024)
        value2 = generate_compressible_text(1024)
        value3 = generate_compressible_text(1024)

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_decompressed = initial_stats["total_values_decompressed"]

        # Create atomic batch (transaction) with MSET and MGET
        batch = (
            Batch(is_atomic=True)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )

        keys_and_values = {key1: value1, key2: value2, key3: value3}
        batch.mset(cast(dict[Union[str, bytes], Union[str, bytes]], keys_and_values))
        batch.mget(cast(List[Union[str, bytes]], [key1, key2, key3]))

        # Execute transaction
        if isinstance(compression_client, GlideClient):
            results = cast(GlideClient, compression_client).exec(
                cast(Batch, batch), raise_on_error=True
            )
        else:
            results = cast(GlideClusterClient, compression_client).exec(
                cast(ClusterBatch, batch), raise_on_error=True
            )
        assert results is not None
        assert len(results) == 2

        # Verify MSET result
        assert results[0] == OK

        # Verify MGET results (decompressed)
        mget_results = cast(List[Optional[bytes]], results[1])
        assert len(mget_results) == 3
        assert mget_results[0] == value1.encode()
        assert mget_results[1] == value2.encode()
        assert mget_results[2] == value3.encode()

        # Verify compression was applied
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count >= 3
        ), f"Transaction MSET should compress all 3 values, got {compressed_count}"

        # Verify decompression was applied
        decompressed_count = stats["total_values_decompressed"] - initial_decompressed
        assert (
            decompressed_count >= 3
        ), f"Transaction MGET should decompress all 3 values, got {decompressed_count}"

        # Cleanup
        compression_client.delete(cast(List[Union[str, bytes]], [key1, key2, key3]))

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    def test_compression_batch_keeps_header_shaped_neighbour(
        self,
        compression_client: TGlideClient,
        no_compression_client: TGlideClient,
        is_atomic: bool,
    ):
        compressed_key = f"{{batch_collision}}_compressed_{get_random_string(8)}"
        plain_key = f"{{batch_collision}}_plain_{get_random_string(8)}"
        value = generate_compressible_text(1024)
        assert compression_client.set(compressed_key, value) == OK
        assert no_compression_client.set(plain_key, HEADER_SHAPED_PLAIN) == OK

        results = exec_gets(compression_client, is_atomic, [compressed_key, plain_key])
        assert results == [value.encode(), HEADER_SHAPED_PLAIN]

        no_compression_client.delete(
            cast(List[Union[str, bytes]], [compressed_key, plain_key])
        )


class TestCompressionEdgeCases:
    """Test compression edge cases and error handling."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_empty_values(self, compression_client: TGlideClient):
        """Test compression with empty values."""
        key = f"empty_test_{get_random_string(8)}"

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_skipped = initial_stats["compression_skipped_count"]

        # Test empty string
        assert compression_client.set(key, "") == OK
        assert compression_client.get(key) == b""

        # Verify compression was skipped for empty value
        stats = compression_client.get_statistics()
        assert (
            stats["compression_skipped_count"] > initial_skipped
        ), "Empty value should be skipped"
        assert (
            stats["total_values_compressed"] == initial_compressed
        ), "Empty value should not be compressed"

        # Cleanup
        compression_client.delete([key])

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_very_large_values(self, compression_client: TGlideClient):
        """Test compression with very large values."""
        key = f"very_large_{get_random_string(8)}"
        # Use 10MB instead of 512MB for faster testing
        size = 10 * 1024 * 1024  # 10MB
        value = generate_compressible_text(size)

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Set large value
        assert compression_client.set(key, value) == OK

        # Get and verify
        retrieved = compression_client.get(key)
        assert retrieved == value.encode()

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Compression should be applied for 10MB value"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Large value: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Cleanup
        compression_client.delete([key])

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_backend_mismatch(
        self, request, cluster_mode: bool, protocol: ProtocolVersion
    ):
        """Verify data written with one backend can be read with another."""

        key = f"backend_test_{get_random_string(8)}"
        value = generate_compressible_text(10240)  # 10KB

        # Write with ZSTD
        zstd_client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=True,
        )

        try:
            zstd_client.set(key, value)

            # Read with LZ4 - data should still be readable
            # (compression is transparent to the application)
            lz4_config = create_sync_client_config(
                request,
                cluster_mode,
                protocol=protocol,
                enable_compression=False,  # We'll set it manually
            )

            # Set custom compression configuration with LZ4 backend
            lz4_config.compression = CompressionConfiguration(
                enabled=True,
                backend=CompressionBackend.LZ4,
                compression_level=0,
                min_compression_size=64,
            )

            lz4_client: GlideClient | GlideClusterClient
            if cluster_mode:
                lz4_client = GlideClusterClient.create(lz4_config)
            else:
                lz4_client = GlideClient.create(lz4_config)

            try:
                retrieved = lz4_client.get(key)
                assert retrieved == value.encode()
            finally:
                lz4_client.close()

            # Cleanup
            zstd_client.delete([key])
        finally:
            zstd_client.close()


class TestCompressionCluster:
    """Test compression in cluster mode."""

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_cluster_multislot(
        self, compression_client: GlideClusterClient
    ):
        """Test compression with keys in different slots."""
        num_keys = 100
        keys_and_values = []

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Create keys that will hash to different slots
        for i in range(num_keys):
            key = f"multislot_{i}_{get_random_string(8)}"
            value = generate_compressible_text(5120)  # 5KB
            keys_and_values.append((key, value))

            # Set value
            assert compression_client.set(key, value) == OK

        # Verify compression was applied to all values across all slots
        stats = compression_client.get_statistics()
        compressed_count = stats["total_values_compressed"] - initial_compressed
        assert (
            compressed_count == num_keys
        ), f"All {num_keys} values should be compressed across slots, got {compressed_count}"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"Cluster multislot: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Verify all values
        for key, expected_value in keys_and_values:
            retrieved = compression_client.get(key)
            assert retrieved == expected_value.encode()

        # Cleanup
        keys_to_delete: list[str | bytes] = [k for k, _ in keys_and_values]
        compression_client.delete(keys_to_delete)


class TestCompressionBackendLevels:
    """Test compression backend level validation."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "backend,level",
        [
            (CompressionBackend.ZSTD, 1),
            (CompressionBackend.ZSTD, 3),
            (CompressionBackend.ZSTD, 10),
            (CompressionBackend.ZSTD, 22),
            (CompressionBackend.ZSTD, -5),
            (CompressionBackend.LZ4, -128),
            (CompressionBackend.LZ4, -10),
            (CompressionBackend.LZ4, 0),
            (CompressionBackend.LZ4, 1),
            (CompressionBackend.LZ4, 6),
            (CompressionBackend.LZ4, 12),
        ],
    )
    def test_compression_valid_levels(
        self,
        request,
        cluster_mode: bool,
        protocol: ProtocolVersion,
        backend: CompressionBackend,
        level: int,
    ):
        """Test that valid compression levels work correctly for each backend."""
        # Create client with specific backend and level
        config = create_sync_client_config(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=False,  # We'll set it manually
        )

        # Set custom compression configuration
        config.compression = CompressionConfiguration(
            enabled=True,
            backend=backend,
            compression_level=level,
            min_compression_size=64,
        )

        # Create client - should not raise an error
        client: GlideClient | GlideClusterClient
        if cluster_mode:
            client = GlideClusterClient.create(config)
        else:
            client = GlideClient.create(config)

        try:
            # Test basic operation with this compression level
            key = f"level_test_{backend.name}_{level}_{get_random_string(8)}"
            value = generate_compressible_text(1024)  # 1KB

            # Get initial statistics
            initial_stats = client.get_statistics()
            initial_compressed = initial_stats["total_values_compressed"]

            # Set and get value
            assert client.set(key, value) == OK
            retrieved = client.get(key)
            assert retrieved == value.encode()

            stats = client.get_statistics()
            assert (
                stats["total_values_compressed"] > initial_compressed
            ), f"Compression should be applied for {backend.name} level {level}"

            # Cleanup
            client.delete([key])
        finally:
            client.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "backend,invalid_level",
        [
            (CompressionBackend.ZSTD, 23),  # Above max
            (CompressionBackend.ZSTD, 100),
            (CompressionBackend.ZSTD, -200000),  # Below min
            (CompressionBackend.LZ4, 13),  # Above max
            (CompressionBackend.LZ4, 100),
            (CompressionBackend.LZ4, -129),  # Below min
            (CompressionBackend.LZ4, -1000),
        ],
    )
    def test_compression_invalid_levels(
        self,
        request,
        cluster_mode: bool,
        protocol: ProtocolVersion,
        backend: CompressionBackend,
        invalid_level: int,
    ):
        """Test that invalid compression levels are rejected."""

        config = create_sync_client_config(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=False,
        )

        # Set custom compression configuration with invalid level
        config.compression = CompressionConfiguration(
            enabled=True,
            backend=backend,
            compression_level=invalid_level,
            min_compression_size=64,
        )

        # Creating client should raise an error due to invalid level
        with pytest.raises(Exception) as exc_info:
            if cluster_mode:
                GlideClusterClient.create(config)
            else:
                GlideClient.create(config)

        # Verify error message mentions compression level
        error_msg = str(exc_info.value).lower()
        assert (
            "compression" in error_msg or "level" in error_msg
        ), f"Error should mention compression level issue: {exc_info.value}"


class TestCompressionCompatibility:
    """Test compression compatibility with other features."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_compression_with_ttl(self, compression_client: TGlideClient):
        """Test compression with expiring keys."""
        key = f"ttl_test_{get_random_string(8)}"
        value = generate_compressible_text(10240)  # 10KB

        # Get initial statistics
        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]
        initial_original_bytes = initial_stats["total_original_bytes"]
        initial_bytes_compressed = initial_stats["total_bytes_compressed"]

        # Set with TTL
        assert compression_client.set(key, value) == OK
        assert compression_client.expire(key, 10) is True

        # Verify value and TTL
        assert compression_client.get(key) == value.encode()
        ttl = compression_client.ttl(key)
        assert ttl > 0 and ttl <= 10

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "Compression should be applied with TTL"

        # Verify invariant: compressed bytes <= original bytes
        bytes_added_original = stats["total_original_bytes"] - initial_original_bytes
        bytes_added_compressed = (
            stats["total_bytes_compressed"] - initial_bytes_compressed
        )
        assert (
            bytes_added_compressed <= bytes_added_original
        ), f"TTL: Compressed size ({bytes_added_compressed}) should be <= original size ({bytes_added_original})"

        # Cleanup
        compression_client.delete([key])


class TestCompressionIncompatibleCommands:
    """Test that incompatible commands error out when compression is enabled.

    These commands are incompatible with compression because they operate on
    the raw bytes stored in the server, which would be compressed data instead
    of the original values.
    """

    # Command name, arguments array, expected result, and minimum server version for
    # incompatible commands. Expected results and minimum versions are only used by
    # test_incompatible_commands_compression_disabled, which sends the commands to the
    # server. Expected results depend on the test key being populated with "10".
    INCOMPATIBLE_COMMANDS = [
        param("append", ["0"], 3, None, id="append"),
        param("bitcount", [], 5, None, id="bitcount"),
        param("bitpos", [1], 2, None, id="bitpos"),
        param("decr", [], 9, None, id="decr"),
        param("decrby", [5], 5, None, id="decrby"),
        param("getbit", [0], 0, None, id="getbit"),
        param("getrange", [0, 0], b"1", None, id="getrange"),
        param("incr", [], 11, None, id="incr"),
        param("incrby", [5], 15, None, id="incrby"),
        param("incrbyfloat", [0.5], 10.5, None, id="incrbyfloat"),
        param("setbit", [0, 1], 0, None, id="setbit"),
        param("setrange", [1, "5"], 2, None, id="setrange"),
        param("strlen", [], 2, None, id="strlen"),
        param("set", ["20", OnlyIfEqual("10")], OK, "8.1.0", id="set_ifeq"),
        param("delifeq", ["10"], True, "9.0.0", id="delifeq"),
        param("delex", [OnlyIfEqual("10")], True, "9.2.0", id="delex_ifeq"),
        param("set", ["20", OnlyIfNotEqual("20")], OK, "9.2.0", id="set_ifne"),
    ]

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "method, args, expected, min_version", INCOMPATIBLE_COMMANDS
    )
    def test_incompatible_commands(
        self,
        compression_client: TGlideClient,
        method: str,
        args: List[Any],
        expected: Any,
        min_version: Optional[str],
    ):
        with pytest.raises(Exception) as exc_info:
            getattr(compression_client, method)("key", *args)
        assert_incompatible(exc_info)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "method, args, expected, min_version", INCOMPATIBLE_COMMANDS
    )
    def test_incompatible_commands_custom(
        self,
        compression_client: TGlideClient,
        method: str,
        args: List[Any],
        expected: Any,
        min_version: Optional[str],
    ):
        command: List[TEncodable] = [method.upper(), "key"]
        for arg in args:
            if isinstance(arg, ValueComparison):
                command.extend(arg._to_args())
            else:
                command.append(str(arg))

        with pytest.raises(Exception) as exc_info:
            compression_client.custom_command(command)
        assert_incompatible(exc_info)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    @pytest.mark.parametrize(
        "method, args, expected, min_version", INCOMPATIBLE_COMMANDS
    )
    def test_incompatible_commands_batch(
        self,
        compression_client: TGlideClient,
        is_atomic: bool,
        method: str,
        args: List[Any],
        expected: Any,
        min_version: Optional[str],
    ):
        # Create batch with incompatible command
        batch = (
            Batch(is_atomic=is_atomic)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=is_atomic)
        )

        getattr(batch, method)("key", *args)

        # Execute batch - should fail due to incompatible command
        with pytest.raises(Exception) as exc_info:
            if isinstance(compression_client, GlideClient):
                cast(GlideClient, compression_client).exec(
                    cast(Batch, batch), raise_on_error=True
                )
            else:
                cast(GlideClusterClient, compression_client).exec(
                    cast(ClusterBatch, batch), raise_on_error=True
                )

        assert_incompatible(exc_info)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_increx_custom_command_rejected(
        self,
        compression_client: TGlideClient,
    ):
        # INCREX has no typed wrapper. The rejection is client-side, so no
        # minimum server version is required.
        with pytest.raises(Exception) as exc_info:
            compression_client.custom_command(["INCREX", "key"])
        assert_incompatible(exc_info)
        assert "INCREX" in str(exc_info.value)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    def test_increx_custom_command_batch_rejected(
        self,
        compression_client: TGlideClient,
        is_atomic: bool,
    ):
        batch = (
            Batch(is_atomic=is_atomic)
            if isinstance(compression_client, GlideClient)
            else ClusterBatch(is_atomic=is_atomic)
        )
        batch.custom_command(["INCREX", "key"])

        with pytest.raises(Exception) as exc_info:
            if isinstance(compression_client, GlideClient):
                cast(GlideClient, compression_client).exec(
                    cast(Batch, batch), raise_on_error=True
                )
            else:
                cast(GlideClusterClient, compression_client).exec(
                    cast(ClusterBatch, batch), raise_on_error=True
                )
        assert_incompatible(exc_info)
        assert "INCREX" in str(exc_info.value)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize(
        "method, args, expected, min_version", INCOMPATIBLE_COMMANDS
    )
    def test_incompatible_commands_compression_disabled(
        self,
        no_compression_client: TGlideClient,
        method: str,
        args: List[Any],
        expected: Any,
        min_version: Optional[str],
    ):
        """Test that incompatible commands work when compression is disabled."""
        if min_version and sync_check_if_server_version_lt(
            no_compression_client, min_version
        ):
            pytest.skip(f"Requires server version {min_version} or later")

        key = f"no_compression_test_{get_random_string(8)}"
        assert no_compression_client.set(key, "10") == OK

        result = getattr(no_compression_client, method)(key, *args)
        assert result == expected

        no_compression_client.delete([key])


class TestCompressionMaxDecompressedSize:
    """Test max_decompressed_size configuration for decompression bomb protection."""

    def test_compression_config_default_max_decompressed_size(self):
        """Test that CompressionConfiguration has default max_decompressed_size of None (uses Rust default)."""
        config = CompressionConfiguration(enabled=True)
        # Default is None (Rust will use 512MB)
        assert config.max_decompressed_size is None

    def test_compression_config_custom_max_decompressed_size(self):
        """Test that CompressionConfiguration accepts custom max_decompressed_size."""
        # 100MB limit
        config = CompressionConfiguration(
            enabled=True, max_decompressed_size=100 * 1024 * 1024
        )
        assert config.max_decompressed_size == 100 * 1024 * 1024

    def test_compression_config_protobuf_includes_max_decompressed_size(self):
        """Test that max_decompressed_size is included in protobuf conversion."""
        config = CompressionConfiguration(
            enabled=True, max_decompressed_size=100 * 1024 * 1024
        )
        protobuf = config._to_protobuf()
        assert protobuf.max_decompressed_size == 100 * 1024 * 1024

    def test_compression_config_protobuf_omits_none_max_decompressed_size(self):
        """Test that None max_decompressed_size is not set in protobuf (uses Rust default)."""
        config = CompressionConfiguration(enabled=True, max_decompressed_size=None)
        protobuf = config._to_protobuf()
        # When None, the field should not be set (will be 0 in protobuf, Rust uses default)
        assert protobuf.max_decompressed_size == 0

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_max_decompressed_size_enforced_on_get(
        self, request, cluster_mode: bool, protocol: ProtocolVersion
    ):
        """Test that maxDecompressedSize limit is enforced during decompression.

        When a client with a small maxDecompressedSize tries to decompress a value
        that exceeds the limit, it should raise an error with a clear message
        about the size limit being exceeded.
        """
        # Step 1: Create a client with compression enabled (default max size - 512MB)
        unlimited_client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=True,
        )

        try:
            # Step 2: Set a large compressible value (10KB)
            key = f"max_decomp_test_{get_random_string(8)}"
            large_value = generate_compressible_text(10000)  # 10KB

            unlimited_client.set(key, large_value)

            # Step 3: Create a client with a small maxDecompressedSize limit (100 bytes)
            limited_config = create_sync_client_config(
                request,
                cluster_mode,
                protocol=protocol,
                enable_compression=False,  # We'll set it manually
            )

            # Set custom compression configuration with small max size
            limited_config.compression = CompressionConfiguration(
                enabled=True,
                backend=CompressionBackend.ZSTD,
                compression_level=3,
                min_compression_size=64,
                max_decompressed_size=100,  # Only allow 100 bytes decompressed
            )

            limited_client: GlideClient | GlideClusterClient
            if cluster_mode:
                limited_client = GlideClusterClient.create(limited_config)
            else:
                limited_client = GlideClient.create(limited_config)

            try:
                # Step 4: GET should raise an error with size limit message
                with pytest.raises(Exception) as exc_info:
                    limited_client.get(key)

                error_msg = str(exc_info.value).lower()
                assert (
                    "decompressed" in error_msg
                    or "exceeds" in error_msg
                    or "size" in error_msg
                ), f"Error should mention decompression size limit: {exc_info.value}"
            finally:
                limited_client.close()

            # Cleanup
            unlimited_client.delete([key])
        finally:
            unlimited_client.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_max_decompressed_size_enforced_on_mget(
        self, request, cluster_mode: bool, protocol: ProtocolVersion
    ):
        """Test maxDecompressedSize with MGET command."""
        # Create unlimited client
        unlimited_client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=True,
        )

        try:
            # Set multiple large values
            keys = [f"{{mget_max}}_{i}_{get_random_string(8)}" for i in range(3)]
            large_value = generate_compressible_text(5000)  # 5KB each

            for key in keys:
                unlimited_client.set(key, large_value)

            # Create limited client
            limited_config = create_sync_client_config(
                request,
                cluster_mode,
                protocol=protocol,
                enable_compression=False,
            )

            limited_config.compression = CompressionConfiguration(
                enabled=True,
                backend=CompressionBackend.ZSTD,
                compression_level=3,
                min_compression_size=64,
                max_decompressed_size=100,
            )

            limited_client: GlideClient | GlideClusterClient
            if cluster_mode:
                limited_client = GlideClusterClient.create(limited_config)
            else:
                limited_client = GlideClient.create(limited_config)

            try:
                # MGET should raise an error with size limit message
                with pytest.raises(Exception) as exc_info:
                    limited_client.mget(cast(List[Union[str, bytes]], keys))

                error_msg = str(exc_info.value).lower()
                assert (
                    "decompressed" in error_msg
                    or "exceeds" in error_msg
                    or "size" in error_msg
                ), f"Error should mention decompression size limit: {exc_info.value}"
            finally:
                limited_client.close()

            # Cleanup
            unlimited_client.delete(cast(List[Union[str, bytes]], keys))
        finally:
            unlimited_client.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    def test_max_decompressed_size_enforced_on_batch(
        self, request, cluster_mode: bool, protocol: ProtocolVersion, is_atomic: bool
    ):
        unlimited_client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=True,
        )
        try:
            key = f"batch_max_test_{get_random_string(8)}"
            unlimited_client.set(key, generate_compressible_text(10000))

            limited_config = create_sync_client_config(
                request,
                cluster_mode,
                protocol=protocol,
                enable_compression=False,
            )
            limited_config.compression = CompressionConfiguration(
                enabled=True,
                backend=CompressionBackend.ZSTD,
                compression_level=3,
                min_compression_size=64,
                max_decompressed_size=100,
            )
            limited_client: GlideClient | GlideClusterClient
            if cluster_mode:
                limited_client = GlideClusterClient.create(limited_config)
            else:
                limited_client = GlideClient.create(limited_config)

            try:
                with pytest.raises(RequestError, match="size limit exceeded"):
                    exec_gets(limited_client, is_atomic, [key])
            finally:
                limited_client.close()

            unlimited_client.delete([key])
        finally:
            unlimited_client.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    def test_max_decompressed_size_batch_without_raise_on_error_returns_error_in_place(
        self, request, cluster_mode: bool, protocol: ProtocolVersion, is_atomic: bool
    ):
        """With raise_on_error=False, an oversized reply is a RequestError in its
        position and the other replies of the batch are kept."""
        unlimited_client = create_sync_client(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=True,
        )
        try:
            tag = f"{{batch_no_raise_{get_random_string(8)}}}"
            big_key = f"{tag}big"
            marker_key = f"{tag}marker"
            unlimited_client.set(big_key, generate_compressible_text(10000))

            limited_config = create_sync_client_config(
                request,
                cluster_mode,
                protocol=protocol,
                enable_compression=False,
            )
            limited_config.compression = CompressionConfiguration(
                enabled=True,
                backend=CompressionBackend.ZSTD,
                compression_level=3,
                min_compression_size=64,
                max_decompressed_size=100,
            )
            limited_client: GlideClient | GlideClusterClient
            if cluster_mode:
                limited_client = GlideClusterClient.create(limited_config)
            else:
                limited_client = GlideClient.create(limited_config)

            try:
                results = exec_size_limit_batch(
                    limited_client, is_atomic, big_key, marker_key
                )

                assert results is not None
                assert len(results) == 4
                assert results[0] == OK
                assert isinstance(results[1], RequestError)
                assert "size limit exceeded" in str(results[1])
                assert results[2] == b"written"
                # An MGET reply fails as a whole, as the same MGET does outside a batch.
                assert isinstance(results[3], RequestError)
                assert "size limit exceeded" in str(results[3])
            finally:
                limited_client.close()

            unlimited_client.delete([big_key, marker_key])
        finally:
            unlimited_client.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_max_decompressed_size_allows_values_within_limit(
        self, request, cluster_mode: bool, protocol: ProtocolVersion
    ):
        """Verify that values within the limit work correctly."""
        # Create client with 1KB limit
        config = create_sync_client_config(
            request,
            cluster_mode,
            protocol=protocol,
            enable_compression=False,
        )

        config.compression = CompressionConfiguration(
            enabled=True,
            backend=CompressionBackend.ZSTD,
            compression_level=3,
            min_compression_size=64,
            max_decompressed_size=1024,  # 1KB limit
        )

        client: GlideClient | GlideClusterClient
        if cluster_mode:
            client = GlideClusterClient.create(config)
        else:
            client = GlideClient.create(config)

        try:
            key = f"within_limit_test_{get_random_string(8)}"
            small_value = generate_compressible_text(500)  # 500 bytes, within limit

            client.set(key, small_value)
            retrieved = client.get(key)

            assert retrieved == small_value.encode()

            # Cleanup
            client.delete([key])
        finally:
            client.close()


class TestCompressionSetWithGetOption:
    """Test SET with GET option returns decompressed value."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_set_with_get_returns_decompressed_value(
        self, compression_client: TGlideClient
    ):
        key = f"set_with_get_test_{get_random_string(8)}"
        original_value = generate_compressible_text(1024)  # 1KB
        new_value = generate_compressible_text(2048)  # 2KB

        # First, set the original value
        assert compression_client.set(key, original_value) == OK

        # Verify compression was applied
        stats = compression_client.get_statistics()
        assert stats["total_values_compressed"] > 0, "Value should have been compressed"

        # Now use SET with return_old_value option to get the old value
        old_value = compression_client.set(key, new_value, return_old_value=True)

        # The old value should be the decompressed original value, not compressed bytes
        assert old_value == original_value.encode(), (
            f"SET with GET should return decompressed old value. "
            f"Expected {len(original_value)} bytes, got {len(old_value) if old_value else 0} bytes"
        )

        # Verify the new value was set correctly
        retrieved = compression_client.get(key)
        assert retrieved == new_value.encode()

        # Cleanup
        compression_client.delete([key])

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_set_with_get_returns_none_for_nonexistent_key(
        self, compression_client: TGlideClient
    ):
        key = f"set_with_get_nonexistent_{get_random_string(8)}"
        value = generate_compressible_text(1024)

        # SET with return_old_value on non-existent key should return None
        old_value = compression_client.set(key, value, return_old_value=True)

        assert old_value is None, "SET with GET on non-existent key should return None"

        # Cleanup
        compression_client.delete([key])


class TestCompressionGetSet:
    """Test GETSET compresses the new value and decompresses the returned value."""

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    def test_getset_compresses_value_and_returns_decompressed_value(
        self, compression_client: TGlideClient
    ):
        key = f"getset_test_{get_random_string(8)}"
        original_value = generate_compressible_text(1024)  # 1KB
        new_value = generate_compressible_text(2048)  # 2KB

        # First, set the original value
        assert compression_client.set(key, original_value) == OK

        initial_stats = compression_client.get_statistics()
        initial_compressed = initial_stats["total_values_compressed"]

        # GETSET should return the decompressed original value
        old_value = compression_client.custom_command(["GETSET", key, new_value])
        assert old_value == original_value.encode()

        # Verify the new value was compressed
        stats = compression_client.get_statistics()
        assert (
            stats["total_values_compressed"] > initial_compressed
        ), "GETSET value should have been compressed"

        # Verify the new value was set correctly
        assert compression_client.get(key) == new_value.encode()

        # Cleanup
        compression_client.delete([key])


# Assertion helpers ----------------------------------------------------------------


def assert_incompatible(exc_info: pytest.ExceptionInfo[Exception]) -> None:
    """Asserts that the command failed because it is incompatible with compression."""
    error_msg = str(exc_info.value).lower()
    assert (
        "incompatible with compression" in error_msg
    ), f"Error should mention incompatibility with compression: {exc_info.value}"


def test_invalid_compression_level_raises_closing_error():
    """
    The core rejects the level before connecting, so no server is needed. This error raised
    ClosingError before 2.6 and must keep that type, unlike the core's newer configuration
    checks, which raise ConfigurationError.
    """
    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1", 1)],
        compression=CompressionConfiguration(
            enabled=True, backend=CompressionBackend.ZSTD, compression_level=100
        ),
    )
    with pytest.raises(ClosingError, match="compression"):
        GlideClient.create(config)
