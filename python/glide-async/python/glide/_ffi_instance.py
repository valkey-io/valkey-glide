# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""The async package's FFI instance: the glide_shared ``GlideFFI`` singleton, so
importing glide parses the cdef once. Kept as its own module so glide_client and
_ffi_wrappers stay decoupled (no circular imports)."""

from glide_shared._glide_ffi import GlideFFI

_ASYNC_FFI = GlideFFI
