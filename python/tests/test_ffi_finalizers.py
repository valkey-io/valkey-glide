# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import gc
import threading
import warnings
from contextlib import ExitStack
from types import SimpleNamespace

import pytest
from cffi import cparser, model
from glide.isolated_scope import AsyncIsolatedScope
from glide_shared._glide_ffi import _GlideFFI
from glide_shared.cluster_scan_cursor import ClusterScanCursor
from glide_shared.logger import Level, Logger
from glide_shared.script import Script
from glide_sync.glide_client import GlideClient
from glide_sync.isolated_scope import IsolatedScope


class _TestLibrary:
    def __init__(self, library, **overrides):
        self._library = library
        self._overrides = overrides

    def __getattr__(self, name):
        # Resolve the real CFFI symbol before substituting the native call.
        function = getattr(self._library, name)
        return self._overrides.get(name, function)


def _collect_with_cffi_locked(create, *ffis):
    cycle = [create()]
    cycle.append(cycle)

    def collect():
        nonlocal cycle
        with ExitStack() as stack:
            for ffi in ffis:
                stack.enter_context(ffi._lock)
            del cycle
            gc.collect()

    collector = threading.Thread(target=collect, daemon=True)
    # Hold the shared locks here so they can be released even if the
    # collector deadlocks while holding an instance lock.
    with cparser.lock, model.global_lock:
        collector.start()
        collector.join(5)
        assert not collector.is_alive(), "the finalizer waited on a CFFI lock"


@pytest.fixture
def logger_ffi(monkeypatch):
    glide_ffi = _GlideFFI()
    ffi = glide_ffi.ffi
    result = ffi.new("LogResult *", {"level": Level.DEBUG.value})
    messages = []

    def log(level, identifier, message):
        messages.append((level, ffi.string(identifier), ffi.string(message)))
        return result

    library = _TestLibrary(
        glide_ffi.lib,
        init=lambda *_: result,
        glide_log=log,
        free_log_result=lambda _: None,
    )
    monkeypatch.setattr(Logger, "_instance", None)
    monkeypatch.setattr(Logger, "_ffi", ffi)
    monkeypatch.setattr(Logger, "_lib", library)
    # Leave the "char[]" string cache entry empty to exercise the parsed type.
    monkeypatch.setattr(Logger, "_char_array_type", ffi.typeof("char []"))
    monkeypatch.setattr(Logger, "logger_level", Level.DEBUG)
    return ffi, messages


@pytest.mark.parametrize("scope_class", [IsolatedScope, AsyncIsolatedScope])
def test_scope_finalizer_releases_while_cffi_is_locked(scope_class):
    glide_ffi = _GlideFFI()
    released = []
    library = _TestLibrary(
        glide_ffi.lib, glide_scope_release=lambda *ids: released.append(ids)
    )
    manager = SimpleNamespace(ffi=glide_ffi.ffi, lib=library)

    _collect_with_cffi_locked(lambda: scope_class(10, 20, manager, None), glide_ffi.ffi)

    assert released == [(10, 20)]


@pytest.mark.parametrize("with_error", [False, True])
def test_script_finalizer_releases_while_cffi_is_locked(with_error, logger_ffi):
    glide_ffi = _GlideFFI()
    ffi = glide_ffi.ffi
    log_ffi, messages = logger_ffi
    hash_bytes = b"test-hash"
    hash_storage = ffi.new("uint8_t[]", hash_bytes)
    hash_buffer = ffi.new(
        "ScriptHashBuffer*", {"ptr": hash_storage, "len": len(hash_bytes)}
    )
    error = ffi.new("char[]", b"drop failed") if with_error else ffi.NULL
    dropped = []
    freed_errors = []

    def drop_script(buffer, length):
        dropped.append(ffi.buffer(buffer, length)[:])
        return error

    library = _TestLibrary(
        glide_ffi.lib,
        store_script=lambda *_: hash_buffer,
        free_script_hash_buffer=lambda _: None,
        drop_script=drop_script,
        free_drop_script_error=freed_errors.append,
    )
    _collect_with_cffi_locked(lambda: Script("return 1", ffi, library), ffi, log_ffi)

    assert dropped == [hash_bytes]
    assert freed_errors == ([error] if with_error else [])
    assert messages == (
        [(Level.WARN.value, b"script", b"Error dropping script: drop failed")]
        if with_error
        else []
    )


@pytest.mark.parametrize("with_error", [False, True])
def test_cursor_finalizer_removes_while_cffi_is_locked(with_error, logger_ffi):
    glide_ffi = _GlideFFI()
    ffi = glide_ffi.ffi
    log_ffi, messages = logger_ffi
    removed = []

    def remove_cursor(buffer):
        removed.append(ffi.string(buffer))
        if with_error:
            raise RuntimeError("remove failed")

    library = _TestLibrary(glide_ffi.lib, remove_cluster_scan_cursor=remove_cursor)
    _collect_with_cffi_locked(
        lambda: ClusterScanCursor("123", _ffi=ffi, _lib=library), ffi, log_ffi
    )

    assert removed == [b"123"]
    assert messages == (
        [
            (
                Level.ERROR.value,
                b"cluster_scan_cursor",
                b"Error during cluster scan cursor cleanup: remove failed",
            )
        ]
        if with_error
        else []
    )


def test_sync_client_finalizer_closes_while_cffi_is_locked():
    glide_ffi = _GlideFFI()
    closed = []
    library = _TestLibrary(glide_ffi.lib, close_client=closed.append)

    def dropped_client():
        client = GlideClient.__new__(GlideClient)
        client._lib = library
        client._core_client = "core-client"
        client._close_when_collected()
        return client

    with warnings.catch_warnings():
        warnings.simplefilter("ignore", ResourceWarning)
        _collect_with_cffi_locked(dropped_client, glide_ffi.ffi)
    for thread in threading.enumerate():
        if thread.name == "glide-client-cleanup":
            thread.join(timeout=10)

    assert closed == ["core-client"]
