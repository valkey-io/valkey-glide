# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import asyncio
import gc
import json
import multiprocessing
import os
import queue
import select
import struct
import subprocess
import sys
import threading
import warnings
import weakref
from concurrent.futures import Future, ThreadPoolExecutor
from types import SimpleNamespace
from typing import Any, Callable, Optional
from unittest.mock import Mock

import anyio
import pytest
from glide import GlideClient
from glide import glide_client as pipe
from glide_shared._glide_ffi import _GlideFFI
from glide_shared.config import GlideClientConfiguration, NodeAddress


def test_direct_client_finalizer_can_run_while_cffi_is_locked(monkeypatch):
    glide_ffi = _GlideFFI()
    ffi = glide_ffi.ffi
    core_client = ffi.cast("void *", 1)
    closed = []

    class ClientLibrary:
        def __getattr__(self, name):
            function = getattr(glide_ffi.lib, name)
            return closed.append if name == "close_client" else function

    async def create_native(self, *_):
        return core_client

    monkeypatch.setattr(
        pipe, "_ASYNC_FFI", SimpleNamespace(ffi=ffi, lib=ClientLibrary())
    )
    monkeypatch.setattr(pipe.GlideClient, "_create_native", create_native)
    monkeypatch.setattr(pipe.GlideClient, "_setup_pipe", lambda self: None)
    config = GlideClientConfiguration(addresses=[NodeAddress("127.0.0.1")])
    client = asyncio.run(pipe.GlideClient.create(config))

    def collect_while_locked():
        nonlocal client
        with ffi._lock, warnings.catch_warnings():
            warnings.simplefilter("ignore", ResourceWarning)
            del client
            gc.collect()

    collector = threading.Thread(target=collect_while_locked, daemon=True)
    collector.start()
    collector.join(5)
    assert (
        not collector.is_alive()
    ), "the direct-client finalizer waited on its CFFI lock"
    assert closed == [core_client]


@pytest.fixture
def pipe_client(monkeypatch):
    client = SimpleNamespace(
        _is_closed=False,
        _ffi=Mock(),
        _lib=Mock(),
        _loop=None,
        _trio_token=None,
        _lock=threading.Lock(),
        _pending_futures={1: Future(), 2: Future()},
    )
    monkeypatch.setattr(pipe, "_client_registry", {7: client})
    monkeypatch.setattr(pipe, "_pipe_remainder", b"")
    monkeypatch.setattr(pipe, "_FREE_THREADED", False)
    monkeypatch.setattr(pipe, "_async_pipe_loop", None)
    monkeypatch.setattr(pipe, "_async_pipe_read_fd", 123)
    monkeypatch.setattr(pipe, "_c_parse_response", Mock(return_value=("OK", None)))
    monkeypatch.setattr(pipe.ClientLogger, "log", Mock())
    return client


@pytest.fixture
def pipe_read(monkeypatch):
    reader_os = SimpleNamespace(**vars(os))
    reader_os.read = Mock()
    monkeypatch.setattr(pipe, "os", reader_os)
    return reader_os.read


def test_pipe_read_mock_leaves_other_reads_alone(pipe_read, tmp_path):
    assert pipe.os.getpid() == os.getpid()
    pipe_read.side_effect = [b"frame"]
    path = tmp_path / "data"
    path.write_bytes(b"real")
    with path.open("rb") as stream:
        assert os.read(stream.fileno(), 4) == b"real"
    assert pipe.os.read(123, 5) == b"frame"


@pytest.mark.parametrize("workers", [False, True])
@pytest.mark.parametrize("require_lock", [False, True])
@pytest.mark.parametrize("split_frame", [False, True])
@pytest.mark.parametrize("failure", ["parse", "arena", "error_string", "error_type"])
def test_response_failure_preserves_later_frames(
    monkeypatch, pipe_client, pipe_read, failure, split_frame, require_lock, workers
):
    client = pipe_client
    first, second = client._pending_futures.values()
    error = RuntimeError("frame failed")
    response_ptr = 100
    if failure == "parse":
        pipe._c_parse_response.side_effect = [error, ("OK", None)]
    elif failure == "arena":
        client._lib.free_response_arena.side_effect = [error, None]
    else:
        response_ptr = 0
        client._ffi.string.return_value = b"request failed"
        if failure == "error_string":
            client._lib.free_pipe_error_string.side_effect = error
        else:
            monkeypatch.setattr(
                pipe, "get_request_error_class", Mock(side_effect=error)
            )
    first_frame = pipe._FRAME_STRUCT.pack(7, 1, response_ptr, 101)
    second_frame = pipe._FRAME_STRUCT.pack(7, 2, 200, 201)
    reads = (
        [first_frame + second_frame[:13], second_frame[13:]]
        if split_frame
        else [first_frame + second_frame]
    )
    pipe_read.side_effect = reads
    monkeypatch.setattr(pipe, "_PENDING_FUTURES_REQUIRE_LOCK", require_lock)
    with ThreadPoolExecutor(max_workers=1) as pool:
        monkeypatch.setattr(pipe, "_FREE_THREADED", workers)
        monkeypatch.setattr(pipe, "_response_thread_pool", pool)
        assert pipe._on_async_pipe_readable()
        if split_frame:
            assert pipe._pipe_remainder == second_frame[:13]
            assert pipe._on_async_pipe_readable()
    assert first.exception(timeout=1) is error
    assert second.result(timeout=1) == "OK"
    assert client._pending_futures == {}
    assert pipe._pipe_remainder == b""
    assert client._lib.free_response_arena.call_count == (2 if response_ptr else 1)
    assert client._lib.free_pipe_error_string.call_count == (0 if response_ptr else 1)


@pytest.mark.parametrize("pointer_mode", [False, True])
def test_push_failure_preserves_following_response(
    monkeypatch, pipe_client, pipe_read, pointer_mode
):
    first = pipe_client._pending_futures[1]
    payload = b"payload"
    if pointer_mode:
        frame = pipe._FRAME_STRUCT.pack(7, pipe._PUBSUB_SENTINEL, 100, (1 << 63) | 7)
        pipe_client._lib.free_pubsub_pointer_payload.side_effect = RuntimeError(
            "free failed"
        )
    else:
        frame = (
            pipe._FRAME_STRUCT.pack(7, pipe._PUBSUB_SENTINEL, len(payload), 0) + payload
        )
        monkeypatch.setattr(
            pipe, "_handle_inline_pubsub", Mock(side_effect=RuntimeError("push failed"))
        )
    pipe_read.return_value = frame + pipe._FRAME_STRUCT.pack(7, 1, 200, 201)
    assert pipe._on_async_pipe_readable()
    assert first.result(timeout=1) == "OK"
    if pointer_mode:
        pipe_client._lib.free_pubsub_pointer_payload.assert_called_once()
    assert pipe._pipe_remainder == b""
    pipe.ClientLogger.log.assert_called()


def test_incomplete_inline_payload_is_retained(monkeypatch, pipe_client, pipe_read):
    payload = b"payload"
    frame = pipe._FRAME_STRUCT.pack(7, pipe._PUBSUB_SENTINEL, len(payload), 0) + payload
    handler = Mock()
    monkeypatch.setattr(pipe, "_handle_inline_pubsub", handler)
    pipe_read.side_effect = [frame[:-3], frame[-3:]]
    assert pipe._on_async_pipe_readable()
    assert pipe._pipe_remainder == frame[:-3]
    handler.assert_not_called()
    assert pipe._on_async_pipe_readable()
    handler.assert_called_once_with(pipe_client, payload)
    assert pipe._pipe_remainder == b""


def test_worker_submission_failure_handles_frame_inline(
    monkeypatch, pipe_client, pipe_read
):
    first = pipe_client._pending_futures[1]
    monkeypatch.setattr(pipe, "_FREE_THREADED", True)
    monkeypatch.setattr(
        pipe,
        "_response_thread_pool",
        Mock(submit=Mock(side_effect=RuntimeError("closed pool"))),
    )
    pipe_read.return_value = pipe._FRAME_STRUCT.pack(7, 1, 100, 101)
    assert pipe._on_async_pipe_readable()
    assert first.result(timeout=1) == "OK"
    pipe_client._lib.free_response_arena.assert_called_once()
    pipe.ClientLogger.log.assert_called_once()


def test_failed_worker_start_does_not_process_frame_twice(
    monkeypatch, pipe_client, pipe_read
):
    first, second = pipe_client._pending_futures.values()
    start_thread = threading.Thread.start
    attempts = 0

    def fail_first_start(thread):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise RuntimeError("worker start failed")
        start_thread(thread)

    monkeypatch.setattr(threading.Thread, "start", fail_first_start)
    frames = pipe._FRAME_STRUCT.pack(7, 1, 100, 101) + pipe._FRAME_STRUCT.pack(
        7, 2, 200, 201
    )
    pipe_read.return_value = frames
    with ThreadPoolExecutor(max_workers=1) as pool:
        monkeypatch.setattr(pipe, "_FREE_THREADED", True)
        monkeypatch.setattr(pipe, "_response_thread_pool", pool)
        assert pipe._on_async_pipe_readable()
    assert first.result(timeout=1) == "OK"
    assert second.result(timeout=1) == "OK"
    assert [args[0] for args, _ in pipe._c_parse_response.call_args_list] == [100, 200]
    assert pipe_client._lib.free_response_arena.call_count == 2
    assert pipe_client._pending_futures == {}
    pipe.ClientLogger.log.assert_called_once()


def test_failed_future_dispatch_does_not_block_other_clients(pipe_client, pipe_read):
    closed_client = SimpleNamespace(
        **{**vars(pipe_client), "_pending_futures": {1: Future()}, "_loop": Mock()}
    )
    closed_client._loop.call_soon_threadsafe.side_effect = RuntimeError("closed loop")
    pipe._client_registry[8] = closed_client
    second = pipe_client._pending_futures[2]
    frames = pipe._FRAME_STRUCT.pack(8, 1, 100, 101) + pipe._FRAME_STRUCT.pack(
        7, 2, 200, 201
    )
    pipe_read.return_value = frames
    assert pipe._on_async_pipe_readable()
    assert closed_client._pending_futures == {}
    assert second.result(timeout=1) == "OK"
    assert pipe_client._lib.free_response_arena.call_count == 2


@pytest.mark.parametrize("closed", [False, True])
def test_completed_requests_still_free_native_response(pipe_client, closed):
    future = pipe_client._pending_futures.pop(1)
    future.cancel()
    pipe_client._is_closed = closed
    pipe._handle_pipe_frame(pipe_client, 1, 100, 101)
    pipe_client._lib.free_response_arena.assert_called_once()
    assert future.cancelled()


@pytest.mark.parametrize("frame_kind", ["success", "error", "pointer", "inline"])
@pytest.mark.parametrize("empty_registry", [False, True])
@pytest.mark.parametrize("split_frame", [False, True])
def test_orphaned_frames_free_native_memory(
    monkeypatch, pipe_client, pipe_read, frame_kind, empty_registry, split_frame
):
    monkeypatch.setattr(
        pipe, "_ASYNC_FFI", SimpleNamespace(ffi=pipe_client._ffi, lib=pipe_client._lib)
    )
    if empty_registry:
        pipe._client_registry.clear()
    if frame_kind == "pointer":
        frame = pipe._FRAME_STRUCT.pack(8, pipe._PUBSUB_SENTINEL, 100, (1 << 63) | 7)
    elif frame_kind == "inline":
        frame = pipe._FRAME_STRUCT.pack(8, pipe._PUBSUB_SENTINEL, 7, 0) + b"payload"
    else:
        response_ptr = 100 if frame_kind == "success" else 0
        arena_or_err = 101 if frame_kind == "success" else (1 << 56) | 101
        frame = pipe._FRAME_STRUCT.pack(8, 1, response_ptr, arena_or_err)
    pipe_read.side_effect = [frame[:-3], frame[-3:]] if split_frame else [frame]

    assert pipe._on_async_pipe_readable()
    if split_frame:
        assert pipe._pipe_remainder == frame[:-3]
        assert pipe_client._lib.mock_calls == []
        assert pipe._on_async_pipe_readable()

    pointer = pipe_client._ffi.cast.return_value
    if frame_kind == "pointer":
        pipe_client._ffi.cast.assert_called_once_with("uint8_t*", 100)
        pipe_client._lib.free_pubsub_pointer_payload.assert_called_once_with(pointer, 7)
    elif frame_kind == "success":
        pipe_client._ffi.cast.assert_called_once_with("void*", 101)
        pipe_client._lib.free_response_arena.assert_called_once_with(pointer)
    elif frame_kind == "error":
        pipe_client._ffi.cast.assert_called_once_with("char*", 101)
        pipe_client._lib.free_pipe_error_string.assert_called_once_with(pointer)
    else:
        pipe_client._ffi.cast.assert_not_called()
    assert len(pipe_client._lib.mock_calls) == (0 if frame_kind == "inline" else 1)
    assert pipe._pipe_remainder == b""
    pipe._c_parse_response.assert_not_called()


_FFI_USERS_PROBE = """
import json
from unittest.mock import Mock

import cffi

opened = []
_dlopen = cffi.FFI.dlopen


def _recording_dlopen(self, name, *args, **kwargs):
    opened.append(name)
    return _dlopen(self, name, *args, **kwargs)


cffi.FFI.dlopen = _recording_dlopen

import glide
from glide.glide_client import BaseClient
from glide_shared._glide_ffi import LIB_FILE

glide.get_min_compressed_size()
users = {
    "client": BaseClient(Mock(rdma=None))._ffi,
    "script": glide.Script("return 1")._ffi,
    "cursor": glide.ClusterScanCursor()._ffi,
    "logger": glide.Logger._ffi,
    "monitor": glide.MonitorClient()._ffi,
}
print(json.dumps({
    "builds": opened.count(str(LIB_FILE.resolve())),
    "ffi_ids": {name: id(ffi) for name, ffi in users.items()},
}))
"""


def test_async_package_builds_one_ffi_instance():
    # Every _GlideFFI() parses the whole cdef and opens the library once, so a
    # fresh process counts the instances by counting opens of libglide_ffi.
    probe = subprocess.run(
        [sys.executable, "-c", _FFI_USERS_PROBE],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert probe.returncode == 0, probe.stderr
    result = json.loads(probe.stdout.strip().splitlines()[-1])

    assert result["builds"] == 1
    assert len(set(result["ffi_ids"].values())) == 1, result["ffi_ids"]


def test_client_registry_does_not_keep_clients_alive():
    client = pipe.BaseClient(Mock(rdma=None))
    pipe._client_registry[7] = client
    reference = weakref.ref(client)

    del client
    gc.collect()

    assert reference() is None
    assert 7 not in pipe._client_registry


def test_fork_reset_keeps_clients_created_in_this_process(monkeypatch):
    inherited = pipe.BaseClient(Mock(rdma=None))
    inherited._create_pid = os.getpid() + 1
    connecting = pipe.BaseClient(Mock(rdma=None))
    connecting._create_pid = os.getpid()
    # ClientPool builds adapters without __init__; the class default pid 0 drops them.
    uninitialised = object.__new__(pipe.BaseClient)
    registry = weakref.WeakValueDictionary(
        {1: inherited, 2: connecting, 3: uninitialised}
    )
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr(pipe, "_client_registry", registry)
    monkeypatch.setattr(pipe, "_async_pipe_read_fd", read_fd)
    monkeypatch.setattr(pipe, "_async_pipe_write_fd", write_fd)
    monkeypatch.setattr(pipe, "_async_pipe_init_pid", inherited._create_pid)
    # The reset rebinds these; setattr restores them after the test.
    for name in (
        "_async_pipe_registered",
        "_async_pipe_loop",
        "_pipe_remainder",
        "_trio_pipe_token",
    ):
        monkeypatch.setattr(pipe, name, getattr(pipe, name))

    pipe._detect_fork_and_reset()

    assert dict(registry) == {2: connecting}


def test_failed_pipe_creation_unregisters_the_client(monkeypatch):
    client = pipe.BaseClient(Mock(rdma=None))
    client._pipe_client_id = 7
    monkeypatch.setattr(pipe.os, "pipe", Mock(side_effect=OSError("no fds")))
    monkeypatch.setattr(pipe, "_client_registry", {7: client})
    monkeypatch.setattr(pipe, "_async_pipe_read_fd", -1)
    monkeypatch.setattr(pipe, "_async_pipe_write_fd", -1)
    monkeypatch.setattr(pipe, "_async_pipe_init_pid", 0)
    monkeypatch.setattr(pipe, "_async_pipe_registered", False)

    assert isinstance(client._setup_pipe(), OSError)

    assert pipe._client_registry == {}


def test_windows_reader_survives_unexpected_read_failure(monkeypatch, pipe_client):
    read = Mock(side_effect=[RuntimeError("read failed"), True, False])
    monkeypatch.setattr(pipe, "_on_async_pipe_readable", read)
    pipe._windows_pipe_reader(123)
    assert read.call_count == 3
    pipe.ClientLogger.log.assert_called_once()


def test_windows_pipe_setup_starts_one_blocking_reader(monkeypatch):
    client = pipe.BaseClient(Mock(rdma=None))
    client._lib = Mock()
    client._is_asyncio = True
    client._loop = Mock()
    client._pipe_client_id = 7
    fake_os = SimpleNamespace(
        name="nt",
        getpid=pipe.os.getpid,
        pipe=Mock(return_value=(123, 456)),
        set_blocking=Mock(),
    )
    thread_factory = Mock()
    monkeypatch.setattr(pipe, "os", fake_os)
    monkeypatch.setattr(pipe, "threading", SimpleNamespace(Thread=thread_factory))
    monkeypatch.setattr(pipe, "_client_registry", {})
    monkeypatch.setattr(pipe, "_async_pipe_read_fd", -1)
    monkeypatch.setattr(pipe, "_async_pipe_write_fd", -1)
    monkeypatch.setattr(pipe, "_async_pipe_init_pid", 0)
    monkeypatch.setattr(pipe, "_async_pipe_registered", False)
    monkeypatch.setattr(pipe, "_async_pipe_loop", None)
    monkeypatch.setattr(pipe, "_windows_pipe_thread", None)

    client._setup_pipe_after_creation(True)
    client._setup_pipe_after_creation(True)

    fake_os.pipe.assert_called_once_with()
    fake_os.set_blocking.assert_not_called()
    client._lib.init_async_pipe.assert_called_once_with(456)
    client._loop.add_reader.assert_not_called()
    thread_factory.assert_called_once_with(
        target=pipe._windows_pipe_reader,
        args=(123,),
        name="glide-response-pipe",
        daemon=True,
    )
    thread_factory.return_value.start.assert_called_once_with()
    assert pipe._async_pipe_read_fd == 123
    assert pipe._async_pipe_write_fd == 456
    assert pipe._async_pipe_init_pid == fake_os.getpid()
    assert pipe._async_pipe_registered
    assert pipe._client_registry == {7: client}


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request):
    return request.param


@pytest.fixture
async def pubsub_client(monkeypatch, pipe_client, anyio_backend):
    client = pipe.BaseClient(Mock(rdma=None))
    client._lib = Mock()
    client._is_asyncio = anyio_backend == "asyncio"
    if client._is_asyncio:
        client._loop = asyncio.get_running_loop()
    client._pipe_client_id = 7
    monkeypatch.setattr(
        pipe, "os", SimpleNamespace(name="nt", getpid=pipe.os.getpid, read=Mock())
    )
    monkeypatch.setattr(pipe, "_async_pipe_registered", True)
    monkeypatch.setattr(pipe, "_trio_pipe_token", None)
    client._setup_pipe()
    return client


@pytest.mark.anyio
@pytest.mark.parametrize("pointer_mode", [False, True])
@pytest.mark.parametrize("callback_fails", [False, True])
async def test_windows_pubsub_callback_runs_on_owning_loop(
    pubsub_client, pointer_mode, callback_fails
):
    client = pubsub_client
    owner_thread = threading.get_ident()
    received = []
    delivered = anyio.Event()
    context = object()

    def callback(message, callback_context):
        received.append((threading.get_ident(), message, callback_context))
        if len(received) == 2:
            delivered.set()
        elif callback_fails:
            raise RuntimeError("callback failed")

    client.config._get_pubsub_callback_and_context.return_value = (callback, context)
    frames = b""
    buffers = []
    for message in (b"first", b"second"):
        payload = struct.pack("=I", 3) + b"".join(
            struct.pack("=I", len(value)) + value
            for value in (message, b"channel", b"")
        )
        if pointer_mode:
            buffer = client._ffi.new("uint8_t[]", payload)
            buffers.append(buffer)
            frames += pipe._FRAME_STRUCT.pack(
                7,
                pipe._PUBSUB_SENTINEL,
                int(client._ffi.cast("uintptr_t", buffer)),
                (1 << 63) | len(payload),
            )
        else:
            frames += (
                pipe._FRAME_STRUCT.pack(7, pipe._PUBSUB_SENTINEL, len(payload), 0)
                + payload
            )

    def free_payload(pointer, length):
        client._ffi.buffer(pointer, length)[:] = b"\0" * length

    client._lib.free_pubsub_pointer_payload.side_effect = free_payload
    pipe.os.read.side_effect = [frames, b""]
    # Keep the owning loop parked until the reader has copied and freed payloads.
    with ThreadPoolExecutor(max_workers=1) as pool:
        pool.submit(pipe._windows_pipe_reader, 123).result(timeout=5)
    assert not received
    assert client._lib.free_pubsub_pointer_payload.call_count == (
        2 if pointer_mode else 0
    )
    with anyio.fail_after(5):
        await delivered.wait()
    assert received == [
        (owner_thread, pipe.PubSubMsg(message, b"channel", None), context)
        for message in (b"first", b"second")
    ]
    if callback_fails:
        pipe.ClientLogger.log.assert_called_once()
        assert "callback failed" in pipe.ClientLogger.log.call_args.args[2]
    else:
        pipe.ClientLogger.log.assert_not_called()


def test_queued_pubsub_is_discarded_after_client_close():
    client = pipe.BaseClient(Mock(rdma=None))
    client._is_closed = True
    payload = struct.pack("=II", 3, 0) + struct.pack("=II", 0, 0)
    pipe._handle_inline_pubsub(client, payload)
    client.config._get_pubsub_callback_and_context.assert_not_called()


@pytest.mark.anyio
async def test_failed_frame_wakes_owning_loop(monkeypatch, pipe_client, anyio_backend):
    if anyio_backend == "asyncio":
        pipe_client._loop = asyncio.get_running_loop()
    future = pipe._get_new_future_instance()
    pipe_client._pending_futures = {1: future}
    pipe_client._lib.free_response_arena.side_effect = RuntimeError("cleanup failed")
    with anyio.fail_after(5):
        await anyio.to_thread.run_sync(
            pipe._handle_pipe_frame, pipe_client, 1, 100, 101
        )
        with pytest.raises(RuntimeError, match="cleanup failed"):
            await future
    assert pipe_client._pending_futures == {}


@pytest.mark.parametrize("require_lock", [False, True])
@pytest.mark.parametrize("replacement", [None, "replacement"])
@pytest.mark.parametrize("matches", [False, True])
def test_pending_future_replacement_uses_reader_lock(
    monkeypatch, pipe_client, require_lock, replacement, matches
):
    class CheckedDict(dict):
        def get(self, key):
            assert pipe_client._lock.locked() == require_lock
            return super().get(key)

        def __setitem__(self, key, value):
            assert pipe_client._lock.locked() == require_lock
            super().__setitem__(key, value)

        def __delitem__(self, key):
            assert pipe_client._lock.locked() == require_lock
            super().__delitem__(key)

    original = pipe_client._pending_futures[1]
    pipe_client._pending_futures = CheckedDict({1: original})
    monkeypatch.setattr(pipe, "_PENDING_FUTURES_REQUIRE_LOCK", require_lock)
    pipe.BaseClient._replace_pending_future(
        pipe_client, 1, original if matches else Future(), replacement
    )
    assert pipe_client._pending_futures == (
        ({1: replacement} if replacement is not None else {})
        if matches
        else {1: original}
    )


@pytest.fixture
def scope_client(monkeypatch, pipe_client):
    client = pipe.BaseClient(Mock(rdma=None))
    client._lib = Mock(glide_scope_acquire_pipe=Mock(return_value=0))
    client._core_client = client._ffi.cast("void*", 77)
    client._conn_req_bytes = b"request"
    client._pipe_client_id = 7
    monkeypatch.setattr(pipe, "_PENDING_FUTURES_REQUIRE_LOCK", True)
    return client


@pytest.mark.anyio
@pytest.mark.parametrize("delivery", ["after_cancel", "queued"])
@pytest.mark.parametrize("failed", [False, True])
@pytest.mark.parametrize("workers", [False, True])
async def test_cancelled_scope_releases_grant_across_dispatch(
    monkeypatch, scope_client, anyio_backend, delivery, failed, workers
):
    client = scope_client
    future = pipe._get_new_future_instance()
    monkeypatch.setattr(pipe, "_get_new_future_instance", lambda: future)
    monkeypatch.setattr(pipe, "_FREE_THREADED", workers)
    callbacks = []

    def enqueue(callback, *args):
        callbacks.append((callback, args))

    if anyio_backend == "asyncio":
        client._loop = SimpleNamespace(call_soon_threadsafe=enqueue)
    else:
        future._token = SimpleNamespace(run_sync_soon=enqueue)

    def flush_callbacks():
        while callbacks:
            callback, args = callbacks.pop(0)
            callback(*args)

    finished = anyio.Event()

    async def acquire(*, task_status):
        with anyio.CancelScope() as cancel_scope:
            task_status.started(cancel_scope)
            await client.scoped_connection()
            pytest.fail("Cancelled acquire must not return a scope")
        finished.set()

    result = RuntimeError("acquire failed") if failed else 42
    with anyio.fail_after(5):
        async with anyio.create_task_group() as tasks:
            cancel_scope = await tasks.start(acquire)
            assert 1 in client._pending_futures
            if delivery != "after_cancel":
                await anyio.to_thread.run_sync(
                    pipe._complete_pipe_request, client, 1, result
                )
                assert client._pending_futures == {}
                assert callbacks
            cancel_scope.cancel()
            await finished.wait()
            if delivery == "after_cancel":
                await anyio.to_thread.run_sync(
                    pipe._complete_pipe_request, client, 1, result
                )
            flush_callbacks()
    assert client._pending_futures == {}
    if failed:
        client._lib.glide_scope_release.assert_not_called()
    else:
        client._lib.glide_scope_release.assert_called_once_with(42, 77)


@pytest.mark.anyio
@pytest.mark.parametrize("failed", [False, True])
async def test_abandon_delivered_scope_releases_once(failed):
    future = pipe._get_new_future_instance()
    lib = Mock()
    response = pipe._ScopeAcquireResponse(future, lib, 77)
    if failed:
        response.set_exception(RuntimeError("acquire failed"))
        with pytest.raises(RuntimeError, match="acquire failed"):
            await future
    else:
        response.set_result(42)
        assert await future == 42
    assert response.done()
    response._abandon()
    response._abandon()
    if failed:
        lib.glide_scope_release.assert_not_called()
    else:
        lib.glide_scope_release.assert_called_once_with(42, 77)


@pytest.mark.anyio
async def test_scope_queue_failure_removes_pending_response(scope_client):
    scope_client._lib.glide_scope_acquire_pipe.return_value = 1
    with pytest.raises(RuntimeError, match="Failed to queue scope acquire"):
        await scope_client.scoped_connection()
    assert scope_client._pending_futures == {}
    scope_client._lib.glide_scope_release.assert_not_called()


@pytest.mark.anyio
async def test_close_fails_pending_scope(scope_client):
    registered = anyio.Event()

    def queue_acquire(*args):
        registered.set()
        return 0

    scope_client._lib.glide_scope_acquire_pipe.side_effect = queue_acquire

    async def acquire():
        with pytest.raises(pipe.ConnectionError, match="closed for test"):
            await scope_client.scoped_connection()

    with anyio.fail_after(5):
        async with anyio.create_task_group() as tasks:
            tasks.start_soon(acquire)
            await registered.wait()
            await scope_client.close("closed for test")
    assert scope_client._pending_futures == {}
    scope_client._lib.glide_scope_release.assert_not_called()


@pytest.mark.anyio
@pytest.mark.parametrize("failed", [False, True])
async def test_scope_grant_wakes_owning_loop(scope_client, anyio_backend, failed):
    client = scope_client
    if anyio_backend == "asyncio":
        client._loop = asyncio.get_running_loop()
    registered = anyio.Event()

    def queue_acquire(*args):
        registered.set()
        return 0

    client._lib.glide_scope_acquire_pipe.side_effect = queue_acquire

    async def complete(*, task_status):
        await registered.wait()
        await anyio.to_thread.run_sync(
            pipe._complete_pipe_request,
            client,
            1,
            RuntimeError("acquire failed") if failed else 42,
        )
        task_status.started()

    async def acquire():
        if failed:
            with pytest.raises(RuntimeError, match="acquire failed"):
                await client.scoped_connection()
        else:
            scope = await client.scoped_connection()
            assert scope.scope_id == 42

    with anyio.fail_after(5):
        async with anyio.create_task_group() as tasks:
            tasks.start_soon(acquire)
            await tasks.start(complete)
    assert client._pending_futures == {}
    client._lib.glide_scope_release.assert_not_called()


def test_pipe_reads_are_serialized_across_readers(monkeypatch, pipe_client, pipe_read):
    future = pipe_client._pending_futures[1]
    frame = pipe._FRAME_STRUCT.pack(7, 1, 100, 101)
    first_reading = threading.Event()
    second_read = threading.Event()

    def read(fd, size):
        if not first_reading.is_set():
            first_reading.set()
            # Unserialized, the second reader takes the frame's tail meanwhile.
            second_read.wait(0.5)
            return frame[:16]
        second_read.set()
        return frame[16:]

    pipe_read.side_effect = read
    monkeypatch.setattr(pipe, "_free_orphaned_frame", Mock())
    with ThreadPoolExecutor(max_workers=2) as pool:
        first = pool.submit(pipe._on_async_pipe_readable)
        assert first_reading.wait(5)
        second = pool.submit(pipe._on_async_pipe_readable)
        assert first.result(timeout=5) and second.result(timeout=5)
    assert future.result(timeout=1) == "OK"
    assert pipe._pipe_remainder == b""


def test_pubsub_is_queued_under_the_read_lock_and_responses_handled_outside(
    monkeypatch, pipe_client, pipe_read
):
    future = pipe_client._pending_futures[1]
    pubsub_locked = []
    response_locked = []

    def parse(response_ptr):
        response_locked.append(pipe._async_pipe_read_lock.locked())
        return "OK", None

    monkeypatch.setattr(
        pipe,
        "_dispatch_pubsub",
        lambda client, payload: pubsub_locked.append(
            pipe._async_pipe_read_lock.locked()
        ),
    )
    pipe._c_parse_response.side_effect = parse
    payload = b"payload"
    pipe_read.return_value = (
        pipe._FRAME_STRUCT.pack(7, pipe._PUBSUB_SENTINEL, len(payload), 0)
        + payload
        + pipe._FRAME_STRUCT.pack(7, 1, 100, 101)
    )
    assert pipe._on_async_pipe_readable()
    assert future.result(timeout=1) == "OK"
    assert pubsub_locked == [True]
    assert response_locked == [False]


def test_pubsub_read_on_its_clients_loop_is_still_queued(monkeypatch, pipe_client):
    handled = []
    monkeypatch.setattr(
        pipe, "_handle_inline_pubsub", lambda client, payload: handled.append(payload)
    )

    async def read_on_the_clients_loop():
        pipe_client._loop = asyncio.get_running_loop()
        pipe._dispatch_pubsub(pipe_client, b"message")
        # Run inline, it would overtake a frame another reader already queued.
        assert handled == []
        await asyncio.sleep(0)
        assert handled == [b"message"]

    asyncio.run(read_on_the_clients_loop())


def test_response_read_on_another_loop_is_resolved_on_the_clients_loop(
    monkeypatch, pipe_client
):
    pipe_client._loop = Mock()
    monkeypatch.setattr(pipe, "_async_pipe_loop", pipe_client._loop)
    future = Mock()

    async def read_on_another_loop():
        pipe._resolve_future(future, "OK", pipe_client)

    asyncio.run(read_on_another_loop())
    future.set_result.assert_not_called()
    pipe_client._loop.call_soon_threadsafe.assert_called_once_with(
        pipe._settle_future, future, "OK"
    )


def test_reply_queued_for_a_cancelled_future_raises_nothing_on_its_loop(pipe_client):
    loop_errors = []

    async def cancel_after_another_reader_queued_the_reply():
        loop = asyncio.get_running_loop()
        loop.set_exception_handler(lambda _, context: loop_errors.append(context))
        pipe_client._loop = loop
        future = loop.create_future()
        reader = threading.Thread(
            target=pipe._resolve_future, args=(future, "OK", pipe_client)
        )
        reader.start()
        reader.join()
        future.cancel()
        for _ in range(3):
            await asyncio.sleep(0)
        assert future.cancelled()

    asyncio.run(cancel_after_another_reader_queued_the_reply())
    assert loop_errors == []


_FORK_UNSUPPORTED = not hasattr(os, "fork") or (
    hasattr(sys, "_is_gil_enabled") and not sys._is_gil_enabled()
)


@pytest.mark.skipif(_FORK_UNSUPPORTED, reason="needs fork() on a GIL build")
def test_forked_child_can_take_pipe_locks_held_at_fork():
    held = threading.Event()
    release = threading.Event()

    def hold_both_locks():
        with pipe._async_pipe_lock, pipe._async_pipe_read_lock:
            held.set()
            release.wait(10)

    holder = threading.Thread(target=hold_both_locks)
    holder.start()
    try:
        assert held.wait(5)
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", DeprecationWarning)
            pid = os.fork()
        if pid == 0:
            locks = (pipe._async_pipe_lock, pipe._async_pipe_read_lock)
            os._exit(0 if all(lock.acquire(timeout=5) for lock in locks) else 1)
        _, status = os.waitpid(pid, 0)
    finally:
        release.set()
        holder.join()
    assert os.waitstatus_to_exitcode(status) == 0


# Reader registration is process-wide and this session already registered a
# reader on a loop of its own, so each case below runs in a worker process.
# Windows reads the pipe on one thread, so none of them applies there.
_UNIX_READERS = pytest.mark.skipif(
    os.name == "nt", reason="Windows reads the pipe on a single thread"
)


def _server_config(request) -> Any:
    # Imported here: the Windows wheel job runs this module without glide_sync.
    from tests.utils.utils import create_client_config

    return create_client_config(request, cluster_mode=False)


async def _set_and_get(config: Any, key: str) -> Optional[bytes]:
    client = await GlideClient.create(config)
    try:
        await client.set(key, key)
        return await client.get(key)
    finally:
        await client.close()


def _report(result_queue: multiprocessing.Queue, run: Callable[[], Any]) -> None:
    try:
        result_queue.put(("OK", run()))
    except BaseException as exc:  # noqa: BLE001 - reported to the parent
        result_queue.put(("ERROR", f"{type(exc).__name__}: {exc}"))


def _idle_reader_loop_worker(config: Any, result_queue: multiprocessing.Queue):
    def run():
        idle_loop = asyncio.new_event_loop()
        try:
            idle_client = idle_loop.run_until_complete(GlideClient.create(config))
            # idle_loop registered the reader and stays open without running.
            new_value = asyncio.run(_set_and_get(config, "idle_reader"))
            resumed_value = idle_loop.run_until_complete(idle_client.get("idle_reader"))
            idle_loop.run_until_complete(idle_client.close())
            return new_value, resumed_value
        finally:
            idle_loop.close()

    _report(result_queue, run)


def _reader_loop_goes_idle_worker(config: Any, result_queue: multiprocessing.Queue):
    def run():
        reader_loop = asyncio.new_event_loop()
        other_loop = asyncio.new_event_loop()
        reader_ready = threading.Event()
        other_created = threading.Event()

        async def hold_reader_until_other_client_exists():
            client = await GlideClient.create(config)
            reader_ready.set()
            await reader_loop.run_in_executor(None, other_created.wait)
            return client

        try:
            with ThreadPoolExecutor(max_workers=1) as runner:
                reader = runner.submit(
                    reader_loop.run_until_complete,
                    hold_reader_until_other_client_exists(),
                )
                assert reader_ready.wait(30)
                try:
                    other_client = other_loop.run_until_complete(
                        GlideClient.create(config)
                    )
                finally:
                    other_created.set()
                reader_client = reader.result(timeout=30)
            # reader_loop is open and idle; other_loop must still be answered.
            other_loop.run_until_complete(other_client.set("goes_idle", "value"))
            value = other_loop.run_until_complete(other_client.get("goes_idle"))
            other_loop.run_until_complete(other_client.close())
            reader_loop.run_until_complete(reader_client.close())
            return value
        finally:
            other_loop.close()
            reader_loop.close()

    _report(result_queue, run)


def _closed_reader_loop_worker(config: Any, result_queue: multiprocessing.Queue):
    def run():
        idle_loop = asyncio.new_event_loop()
        third_loop = asyncio.new_event_loop()
        try:
            idle_client = idle_loop.run_until_complete(GlideClient.create(config))
            idle_loop.run_until_complete(idle_client.set("closed_reader", "value"))
            # A second reader loop, closed when asyncio.run() returns.
            asyncio.run(_set_and_get(config, "closed_reader:other"))
            # Send a GET in one loop iteration, so its reply waits in the pipe.
            pending = idle_loop.create_task(idle_client.get("closed_reader"))
            idle_loop.call_soon(idle_loop.stop)
            idle_loop.run_forever()
            assert idle_client._pending_futures, "the GET was not sent"
            readable, _, _ = select.select([pipe._async_pipe_read_fd], [], [], 10)
            assert readable, "the GET's reply never reached the pipe"
            # idle_loop is open, the other reader loop closed: the new client
            # must not reset the pipe and drain the waiting reply.
            third_client = third_loop.run_until_complete(GlideClient.create(config))
            value = idle_loop.run_until_complete(pending)
            third_loop.run_until_complete(third_client.close())
            idle_loop.run_until_complete(idle_client.close())
            return value
        finally:
            third_loop.close()
            idle_loop.close()

    _report(result_queue, run)


def _fork_child_worker(config: Any, result_queue: multiprocessing.Queue) -> None:
    def run():
        # Each loop has to register its own reader in the child.
        return (
            asyncio.run(_set_and_get(config, "fork_child_first")),
            asyncio.run(_set_and_get(config, "fork_child_second")),
        )

    _report(result_queue, run)


def _collect(
    worker: Any,
    result_queue: multiprocessing.Queue,
    hang_message: str,
) -> Any:
    worker.join(timeout=120.0)
    if worker.is_alive():
        worker.kill()
        worker.join()
        pytest.fail(hang_message)
    try:
        step, payload = result_queue.get(timeout=5.0)
    except queue.Empty:
        pytest.fail(f"worker exited without a result (exit code {worker.exitcode})")
    assert step == "OK", payload
    return payload


def _run_in_spawned_worker(request, target, hang_message: str) -> Any:
    config = _server_config(request)
    ctx = multiprocessing.get_context("spawn")
    result_queue: multiprocessing.Queue = ctx.Queue()
    worker = ctx.Process(target=target, args=(config, result_queue))
    worker.start()
    return _collect(worker, result_queue, hang_message)


@_UNIX_READERS
def test_new_loop_is_answered_while_the_reader_loop_idles(request):
    new_value, resumed_value = _run_in_spawned_worker(
        request,
        _idle_reader_loop_worker,
        "worker hung: a new loop's command was never answered",
    )
    assert new_value == b"idle_reader"
    assert resumed_value == b"idle_reader"


@_UNIX_READERS
def test_loop_is_answered_after_the_reader_loop_goes_idle(request):
    value = _run_in_spawned_worker(
        request,
        _reader_loop_goes_idle_worker,
        "worker hung: a client created while the reader loop ran got no reader",
    )
    assert value == b"value"


@_UNIX_READERS
def test_closed_reader_loop_does_not_drain_an_open_loops_reply(request):
    value = _run_in_spawned_worker(
        request,
        _closed_reader_loop_worker,
        "worker hung: the idle loop's reply was drained",
    )
    assert value == b"value"


@_UNIX_READERS
@pytest.mark.skipif(_FORK_UNSUPPORTED, reason="needs fork() on a GIL build")
def test_forked_child_registers_a_reader_for_each_of_its_loops(request):
    config = _server_config(request)
    ctx = multiprocessing.get_context("fork")
    result_queue: multiprocessing.Queue = ctx.Queue()

    async def fork_while_this_loop_holds_the_reader():
        client = await GlideClient.create(config)
        await client.set("fork_parent", "ready")
        child = ctx.Process(target=_fork_child_worker, args=(config, result_queue))
        child.start()
        return client, child

    loop = asyncio.new_event_loop()
    try:
        client, child = loop.run_until_complete(fork_while_this_loop_holds_the_reader())
        first, second = _collect(
            child, result_queue, "forked child hung: its second loop got no reader"
        )
        assert first == b"fork_child_first"
        assert second == b"fork_child_second"
        loop.run_until_complete(client.close())
    finally:
        loop.close()
