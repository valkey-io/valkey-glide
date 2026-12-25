# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import asyncio
import gc
import json
import os
import struct
import subprocess
import sys
import threading
import warnings
import weakref
from concurrent.futures import Future, ThreadPoolExecutor
from types import SimpleNamespace
from unittest.mock import Mock

import anyio
import pytest
from glide import glide_client as pipe
from glide_shared._glide_ffi import _GlideFFI
from glide_shared.config import GlideClientConfiguration, NodeAddress

from tests.async_tests.conftest import create_client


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
        with pytest.raises(pipe.ClosingError, match="closed for test"):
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


def _pipe_flush_thread_wakes() -> int:
    """Wakes of this process's pipe flush threads, counted as voluntary context switches."""
    wakes = None
    for tid in os.listdir("/proc/self/task"):
        try:
            with open(f"/proc/self/task/{tid}/comm") as comm:
                # "glide-async-pipe-flush", cut to the kernel's 15-byte thread name
                if comm.read().strip() != "glide-async-pip":
                    continue
            with open(f"/proc/self/task/{tid}/status") as status:
                for line in status:
                    if line.startswith("voluntary_ctxt_switches:"):
                        wakes = (wakes or 0) + int(line.split()[1])
        except FileNotFoundError:
            continue
    assert wakes is not None, "no pipe flush thread in this process"
    return wakes


@pytest.mark.anyio
@pytest.mark.skipif(
    not sys.platform.startswith("linux"), reason="only Linux writes a reply directly"
)
@pytest.mark.parametrize("cluster_mode", [True, False])
async def test_sequential_replies_skip_the_flush_thread(
    request, cluster_mode, anyio_backend
):
    client = await create_client(request, cluster_mode)
    try:
        await client.set("pipe-direct-write", "x")
        before = _pipe_flush_thread_wakes()
        for _ in range(100):
            assert await client.get("pipe-direct-write") == b"x"
        # Each reply woke the flush thread before the fix: about 100 wakes here.
        assert _pipe_flush_thread_wakes() - before < 10
    finally:
        await client.close()
