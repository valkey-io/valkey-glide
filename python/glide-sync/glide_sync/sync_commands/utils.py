# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

from glide_sync.glide_client import _SYNC_FFI


def get_min_compressed_size() -> int:
    """
    Get the minimum compression size in bytes.

    Returns the smallest value accepted for `CompressionConfiguration.min_compression_size`
    (the 5-byte compression header plus one byte). The default threshold is 64 bytes.

    Returns:
        int: The smallest accepted `min_compression_size` in bytes (currently 6 bytes: 5-byte header + 1 byte data)
    """
    _glide_ffi = _SYNC_FFI
    return _glide_ffi.lib.get_min_compressed_size()
