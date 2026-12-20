# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""RDMA on the synchronous client: regions, windows, and what each refuses.

The transfer tests need a server that serves the ``BLOB.RDMA_*`` commands, so they
are skipped unless ``GLIDE_RDMA_SERVER`` names one. Everything else runs
anywhere, including on a build with no RDMA compiled in.
"""

from __future__ import annotations

import array
import contextlib
import gc
import os
import socket
import subprocess
import sys
import textwrap
import threading
import time
import warnings
import weakref

import pytest
from glide_shared._glide_ffi import _GlideFFI
from glide_shared.config import (
    GlideClientConfiguration,
    NodeAddress,
    ProtocolVersion,
    RdmaConfiguration,
    RdmaProvider,
    RdmaSetChecksum,
)
from glide_shared.exceptions import (
    ClosingError,
    ConnectionError,
    GlideError,
    RdmaError,
    TimeoutError,
)
from glide_sync import GlideClient, RdmaRegion, RdmaWindow
from glide_sync import glide_client as glide_client_module
from glide_sync.glide_client import _RETAINED_RDMA_MEMORY, _CudaMemory

# Taken before the `gpu_contexts` fixture replaces it, for the tests of it.
_REAL_GPU_CONTEXT = glide_client_module._gpu_context
# Taken before the `cuda_memory_checks` fixture replaces it, for the tests of it.
_REAL_CHECK_CUDA_DEVICE_MEMORY = glide_client_module._check_cuda_device_memory

REGION_BYTES = 1024


@pytest.fixture(autouse=True)
def gpu_contexts(monkeypatch):
    """
    The GPU contexts a registration makes current, recorded instead of calling
    CUDA, which CI does not have. Each entry is ("enter" or "exit", ordinal).
    """
    entered = []

    @contextlib.contextmanager
    def record(ordinal):
        entered.append(("enter", ordinal))
        try:
            yield
        finally:
            entered.append(("exit", ordinal))

    monkeypatch.setattr(glide_client_module, "_gpu_context", record)
    return entered


@pytest.fixture(autouse=True)
def cuda_memory_checks(monkeypatch):
    """
    The addresses a registration asks the CUDA driver about, recorded instead of
    calling CUDA, which CI does not have. Each is taken as CUDA device memory.
    """
    checked = []
    monkeypatch.setattr(
        glide_client_module, "_check_cuda_device_memory", checked.append
    )
    return checked


def _survives_collecting_a_kept_error(failing_call: str, setup: str = "") -> None:
    """
    Run `failing_call` in a fresh interpreter, keep the error it raises in a
    reference cycle, and collect it. On Python 3.9 the collector crashes if the
    failing frame still held a CFFI export on a memoryview, so this runs in a
    subprocess: a crash fails the test instead of ending the session. `setup`
    may span several lines; it runs at module level before the call.
    """
    script = textwrap.dedent(f"""
        import gc
        import sys

        from glide_sync import GlideClient
        from glide_shared.exceptions import RdmaError

        SETUP

        def fail_and_keep_the_error():
            try:
                {failing_call}
            except RdmaError as error:
                # An ordinary cycle: the frame holds the error, whose traceback
                # holds the frame.
                kept = error
                kept.frame = sys._getframe()
            else:
                raise SystemExit("expected RdmaError")

        fail_and_keep_the_error()
        gc.collect()
        print("survived")
        """).replace("SETUP\n", textwrap.dedent(setup) + "\n", 1)
    finished = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60
    )
    assert (
        finished.returncode == 0 and "survived" in finished.stdout
    ), f"exit {finished.returncode}\n{finished.stdout}\n{finished.stderr}"


class _FakeFfi:
    """Enough of CFFI for a region that is never transferred with."""

    NULL = object()

    def from_buffer(self, memory):
        return memory

    def cast(self, kind, value):
        return value

    def release(self, view):
        pass

    def string(self, message):
        return message


class _FakeLib:
    """Records the frees a region performs, so lifetime can be asserted."""

    RDMA_SET_CHECKSUM_SKIP = 0
    RDMA_SET_CHECKSUM_COMPUTE = 1
    RDMA_SET_CHECKSUM_KNOWN = 2

    def __init__(self):
        # The arguments of every `rdma_set` call, in order.
        self.sets = []
        self.freed = []
        self.freed_results = []
        # What `free_rdma_region` hands back for each region: NULL, or a hold
        # standing in for memory the fabric still keeps.
        self.holds = {}
        self.freed_holds = []
        # The size of every buffer `register_rdma_region` was asked to register.
        self.registrations = []
        # (address, length) of every `register_rdma_cuda_region`.
        self.device_registrations = []
        # What `rdma_set` reports, if not a success.
        self.set_result = None
        # When set, `rdma_set` sets `set_started` and then waits for this, so a
        # test can act while a transfer is inside the FFI.
        self.set_gate = None
        self.set_started = threading.Event()
        # The client pointers `rdma_close_regions` and `close_client` were
        # called with, in order.
        self.region_closes = []
        self.client_closes = []
        # What `rdma_close_regions` reports: NULL, or an error message.
        self.close_regions_error = _FakeFfi.NULL
        self.freed_strings = []

    def rdma_close_regions(self, client):
        self.region_closes.append(client)
        return self.close_regions_error

    def close_client(self, client):
        self.client_closes.append(client)

    def free_c_string(self, string):
        self.freed_strings.append(string)

    def free_rdma_region(self, region):
        self.freed.append(region)
        return self.holds.get(id(region), _FakeFfi.NULL)

    def rdma_memory_released(self, hold):
        return hold["released"]

    def free_rdma_memory_hold(self, hold):
        self.freed_holds.append(hold)

    def register_rdma_region(self, client, buffer, length):
        self.registrations.append(length)
        return _FakeRegistration(_FakeRegion())

    def register_rdma_cuda_region(self, client, address, length):
        self.device_registrations.append((address, length))
        return _FakeRegistration(_FakeRegion())

    def free_rdma_registration(self, registration):
        pass

    def free_rdma_result(self, result):
        self.freed_results.append(result)

    def rdma_get(self, *arguments):
        """Answers as `rdma_set` does, so a test can read the receipt back."""
        return self.rdma_set(*arguments)

    def rdma_set(self, *arguments):
        self.sets.append(arguments)
        if self.set_gate is not None:
            self.set_started.set()
            assert self.set_gate.wait(5), "the test never released the transfer"
        if self.set_result is not None:
            return self.set_result
        return _FakeResult(_FakeFfi.NULL, 0, found=True)


def _offline_client() -> GlideClient:
    """A client with the FFI stubbed out, for the pure-Python checks.

    Those checks run before anything crosses the boundary, so they can be
    exercised without a server, a fabric, or an RDMA-capable build.
    """
    # Bypassing __init__ is what keeps this offline: every check below runs
    # before anything reaches the FFI, so the client needs no connection. The
    # ignore covers Protocol members the client inherits, which type checkers
    # count as abstract; at runtime it has none.
    client = GlideClient.__new__(GlideClient)  # type: ignore[type-abstract]
    client._ffi = _FakeFfi()
    client._lib = _FakeLib()
    client._is_closed = False
    client._client_lock = threading.Lock()
    client._rdma_calls = 0
    client._deferred_core_client = _FakeFfi.NULL
    client._deferred_callback_refs = ()
    client._pubsub_callback_ref = None
    client._credential_provider_callback_ref = None
    client._credential_provider_callback_owner = None
    client._pubsub_condition = threading.Condition()
    return client


def _offline_region(client: GlideClient, capacity: int = REGION_BYTES) -> RdmaRegion:
    return RdmaRegion(client, bytearray(capacity), _FakeRegion())


class _FakeRegion:
    """A region handle as the FFI hands one out: opaque, and equal only to itself."""


class _FakeRegistration:
    """A registration as the FFI reports one that succeeded."""

    def __init__(self, region):
        self.error_message = _FakeFfi.NULL
        self.region = region


class _FakeResult:
    """A transfer result as the FFI reports one: failed unless `found` is set."""

    def __init__(
        self,
        error_message,
        error_type: int,
        found: bool = False,
        region_closed: bool = False,
    ):
        self.error_message = error_message
        self.error_type = error_type
        self.found = found
        self.bytes_written = 0
        self.has_checksum = False
        self.checksum = 0
        self.region_closed = region_closed


def _transfer(client: GlideClient, region: RdmaRegion, result: _FakeResult):
    """Run ``rdma_get`` on `region` with the FFI answering `result`."""
    client._core_client = object()
    client._lib.set_result = result
    return client.rdma_get(b"key", region.window())


class _BlockedTransfer:
    """An ``rdma_set`` held inside the FFI on another thread until released."""

    def __init__(self, client: GlideClient, region: RdmaRegion):
        self._client = client
        self.outcome: dict = {}
        client._lib.set_gate = threading.Event()
        self._thread = threading.Thread(target=self._run, args=(region,))
        self._thread.start()
        assert client._lib.set_started.wait(5), "the transfer reached the FFI"

    def _run(self, region: RdmaRegion) -> None:
        try:
            self._client.rdma_set(b"key", region.window())
            self.outcome["returned"] = None
        except Exception as error:  # noqa: BLE001 - recorded for the assert
            self.outcome["raised"] = error

    def finish(self) -> dict:
        self._client._lib.set_gate.set()
        self._thread.join(5)
        assert not self._thread.is_alive(), "the transfer returned"
        return self.outcome


# Matches `RdmaUnavailable::TcpProviderNotBuilt` in glide-core.
_TCP_PROVIDER_NOT_BUILT = "no `tcp` RDMA provider"


def _create_tcp_client(client_type, config):
    """A client over the tcp provider, or a skip on a build with only efa-direct."""
    try:
        return client_type.create(config)
    except Exception as caught:
        if _TCP_PROVIDER_NOT_BUILT in str(caught):
            pytest.skip(
                "this build has no tcp RDMA provider; build with dev.py build --rdma "
                "in debug mode"
            )
        raise


def test_rdma_availability_is_reported_as_a_bool():
    # A binding gates its RDMA surface on this rather than probing for symbols,
    # so it must answer on every build.
    assert isinstance(GlideClient.rdma_available(), bool)


def test_rdma_usability_is_reported_as_a_bool():
    # The second question: this build has RDMA, but can this machine carry it?
    assert isinstance(GlideClient.rdma_usable(), bool)


def test_a_machine_cannot_be_usable_without_the_support():
    # Usable is the narrower claim of the two. The reverse is ordinary: the
    # published packages have RDMA compiled in, and most machines running them
    # have no libfabric.
    assert not GlideClient.rdma_usable() or GlideClient.rdma_available()


def test_a_checksum_matches_the_protocols_own():
    # The value the server computes over the same bytes, so a caller can verify
    # a transfer independently of one.
    if not GlideClient.rdma_available():
        with pytest.raises(RdmaError, match="no RDMA support"):
            GlideClient.rdma_checksum(b"123456789")
        return

    assert GlideClient.rdma_checksum(b"") == 0x0000_0000
    assert GlideClient.rdma_checksum(b"123456789") == 0xE306_9283
    assert GlideClient.rdma_checksum(bytearray(b"123456789")) == 0xE306_9283
    assert GlideClient.rdma_checksum(b"ab") != GlideClient.rdma_checksum(b"ba")


@pytest.mark.skipif(
    GlideClient.rdma_available(), reason="only a build without RDMA raises here"
)
def test_a_kept_checksum_error_is_collected_safely():
    # Keeping an error is ordinary, for example to report it later. Its
    # traceback keeps the failed checksum's frame alive, and collecting that
    # frame used to crash Python 3.9.
    _survives_collecting_a_kept_error('GlideClient.rdma_checksum(b"123456789")')


def test_a_region_reports_its_capacity():
    region = _offline_region(_offline_client())

    assert region.capacity == REGION_BYTES
    assert region.closed is False


def test_closing_a_region_is_idempotent():
    # Closing twice has to be safe, or a region cannot be released in a finally
    # block that also runs on the success path.
    client = _offline_client()
    region = _offline_region(client)

    region.close()
    region.close()

    assert region.closed is True
    assert len(client._lib.freed) == 1


def test_a_region_closes_when_its_context_exits():
    client = _offline_client()
    with _offline_region(client) as region:
        assert region.closed is False

    assert region.closed is True
    assert len(client._lib.freed) == 1


def test_closing_a_region_lets_go_of_the_memory_when_the_fabric_has():
    client = _offline_client()
    memory = bytearray(REGION_BYTES)
    region = RdmaRegion(client, memory, _FakeRegion())

    region.close()

    assert not _RETAINED_RDMA_MEMORY.holds(memory)
    assert client._lib.freed_holds == []


def test_a_closed_region_keeps_memory_the_fabric_still_holds():
    # On tcp a transfer that closed its region leaves the memory parked, and a
    # write could still land in it. Python must not free it until
    # the fabric lets go, even though the region is closed.
    client = _offline_client()
    memory = bytearray(REGION_BYTES)
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    region = RdmaRegion(client, memory, raw)

    region.close()

    assert _RETAINED_RDMA_MEMORY.holds(memory), "kept while the fabric holds it"
    assert client._lib.freed_holds == []

    # The fabric lets go, for example when the client's fabric closes. The next
    # region close or client close notices.
    hold["released"] = True
    _offline_region(client).close()

    assert not _RETAINED_RDMA_MEMORY.holds(memory)
    assert client._lib.freed_holds == [hold]


def test_memory_kept_for_a_failed_close_stays_kept():
    # A region that failed to close may still be written by the device, so its
    # hold is never released and the memory stays referenced.
    client = _offline_client()
    memory = bytearray(REGION_BYTES)
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    RdmaRegion(client, memory, raw).close()

    for _ in range(3):
        _offline_region(client).close()

    assert _RETAINED_RDMA_MEMORY.holds(memory)
    # Let the shared keeper go of it, so other tests start clean.
    hold["released"] = True
    _offline_region(client).close()
    assert not _RETAINED_RDMA_MEMORY.holds(memory)


def test_a_closed_region_cannot_be_transferred_with():
    client = _offline_client()
    region = _offline_region(client)
    window = region.window()
    region.close()

    with pytest.raises(RdmaError, match="closed"):
        region.window()

    with pytest.raises(RdmaError, match="closed"):
        region.memoryview()

    # A window outlives the close that invalidates it, so the region is checked
    # again at the transfer rather than trusted because the window exists.
    client._core_client = object()
    with pytest.raises(RdmaError, match="closed"):
        client.rdma_set(b"key", window)
    assert client._lib.sets == [], "refused before the FFI"


def test_a_region_from_another_client_is_refused():
    # Each client opens its own fabric, so a region registered on one is
    # unreachable from another. Naming that here beats the core's generic
    # "registered on a different fabric".
    owner = _offline_client()
    other = _offline_client()
    other._core_client = object()
    window = _offline_region(owner).window()

    with pytest.raises(RdmaError, match="different client"):
        other.rdma_set(b"key", window)
    assert other._lib.sets == [], "refused before the FFI"


def test_a_missing_length_covers_the_rest_of_the_region():
    window = _offline_region(_offline_client()).window(256)

    assert (window.offset, window.length) == (256, REGION_BYTES - 256)


def test_the_whole_region_is_the_default_window():
    region = _offline_region(_offline_client())

    window = region.window()

    assert isinstance(window, RdmaWindow)
    assert (window.region, window.offset, window.length) == (region, 0, REGION_BYTES)


def test_a_window_views_only_its_own_bytes():
    # The view is what a caller stages into and reads out of, so it has to be
    # the window's bytes and not the region's.
    region = _offline_region(_offline_client())
    region.memoryview()[64:96] = b"\x07" * 32

    view = region.window(64, 32).memoryview()

    assert view.nbytes == 32
    assert bytes(view) == b"\x07" * 32


def test_a_window_of_a_wide_buffer_is_still_measured_in_bytes():
    # A region is registered, addressed and transferred in bytes whatever the
    # buffer underneath is made of, so a view that indexed by element would put
    # a caller's staging area somewhere other than where the transfer runs.
    numbers = array.array("i", [0] * (REGION_BYTES // 4))
    assert numbers.itemsize == 4
    region = RdmaRegion(_offline_client(), numbers, _FakeRegion())

    assert region.capacity == REGION_BYTES
    region.memoryview()[64:96] = b"\x07" * 32
    view = region.window(64, 32).memoryview()

    assert region.memoryview().nbytes == REGION_BYTES
    assert view.nbytes == 32
    assert bytes(view) == b"\x07" * 32
    # The bytes landed in the second element onwards, not the sixty-fifth.
    assert numbers[16:24] == array.array("i", [0x07070707] * 8)


@pytest.mark.parametrize(
    ("error_type", "expected"),
    [
        (0, RdmaError),
        (2, TimeoutError),
        (3, ConnectionError),
    ],
)
def test_a_failed_transfer_raises_the_class_its_type_names(error_type, expected):
    # A transfer fails the same ways any other command does, so it has to be
    # catchable the same ways. An unclassified failure stays RdmaError, which
    # the others are also a kind of.
    client = _offline_client()
    result = _FakeResult(b"transfer failed", error_type)

    with pytest.raises(expected, match="transfer failed"):
        client._handle_rdma_result(result)

    assert client._lib.freed_results == [result]


@pytest.mark.parametrize("error_type", [0, 2, 3])
def test_a_transfer_cancelled_by_closing_the_client_raises_closing_error(error_type):
    # Closing the client is how a transfer is cancelled, so the failure it
    # causes has to read as the close, not as a fault in the transfer. The
    # message is exactly how the core words it.
    client = _offline_client()
    client._is_closed = True
    result = _FakeResult(
        b"RDMA transfer cancelled - ClientError: the client was closed", error_type
    )

    with pytest.raises(ClosingError, match="the client was closed"):
        client._handle_rdma_result(result)

    assert client._lib.freed_results == [result]


def test_a_region_collected_without_close_is_freed_with_a_warning():
    # Otherwise its pages stay pinned until the client closes, and the caller's
    # memory could be freed while it is still registered.
    client = _offline_client()
    region = _offline_region(client)
    raw = region._region

    with pytest.warns(ResourceWarning, match="without being closed"):
        del region
        gc.collect()

    assert client._lib.freed == [raw]


def test_a_collected_region_keeps_memory_the_fabric_still_holds():
    # The same rule as for a closed region: a write could still land, so Python
    # must not free the memory until the fabric lets go.
    client = _offline_client()
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    memory = bytearray(REGION_BYTES)
    region = RdmaRegion(client, memory, raw)

    with pytest.warns(ResourceWarning):
        del region
        gc.collect()

    assert client._lib.freed == [raw]
    assert _RETAINED_RDMA_MEMORY.holds(memory)
    # Let the shared keeper go of it, so other tests start clean.
    hold["released"] = True
    _RETAINED_RDMA_MEMORY.release_what_is_free()
    assert not _RETAINED_RDMA_MEMORY.holds(memory)


@pytest.mark.parametrize("fabric_holds", [False, True], ids=["released", "held"])
def test_a_collected_region_is_freed_when_warnings_are_errors(fabric_holds):
    # Under `-W error` the warning raises, so the free has to happen before it.
    client = _offline_client()
    raw = _FakeRegion()
    hold = {"released": False}
    if fabric_holds:
        client._lib.holds[id(raw)] = hold
    memory = bytearray(REGION_BYTES)
    region = RdmaRegion(client, memory, raw)

    with warnings.catch_warnings():
        warnings.simplefilter("error", ResourceWarning)
        # Called directly, so the raised warning reaches the test instead of
        # being reported and dropped by the garbage collector.
        with pytest.raises(ResourceWarning, match="without being closed"):
            region._finalizer()

    assert client._lib.freed == [raw]
    assert _RETAINED_RDMA_MEMORY.holds(memory) is fabric_holds
    hold["released"] = True
    _RETAINED_RDMA_MEMORY.release_what_is_free()
    assert not _RETAINED_RDMA_MEMORY.holds(memory)


def test_a_region_collected_while_its_keeper_is_locked_does_not_hang():
    # The cycle collector can run during any allocation, including one made
    # while this thread holds the keeper's lock. A finalizer that took the lock
    # then would wait on its own thread forever, so it must not take it.
    client = _offline_client()
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    memory = bytearray(REGION_BYTES)
    region = RdmaRegion(client, memory, raw)
    finished = threading.Event()

    def collect_while_locked():
        nonlocal region
        with _RETAINED_RDMA_MEMORY._lock:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", ResourceWarning)
                del region
                gc.collect()
        finished.set()

    collector = threading.Thread(target=collect_while_locked, daemon=True)
    collector.start()
    assert finished.wait(5), "the finalizer waited on a lock its thread held"

    assert client._lib.freed == [raw]
    assert _RETAINED_RDMA_MEMORY.holds(memory), "the memory is still kept"
    hold["released"] = True
    _RETAINED_RDMA_MEMORY.release_what_is_free()
    assert not _RETAINED_RDMA_MEMORY.holds(memory)


@pytest.mark.filterwarnings("error::pytest.PytestUnraisableExceptionWarning")
def test_a_region_collected_while_cffi_is_locked_does_not_hang():
    glide_ffi = _GlideFFI()
    ffi = glide_ffi.ffi
    client = _offline_client()
    client._ffi = ffi
    client._lib = glide_ffi.lib
    region = RdmaRegion(client, bytearray(REGION_BYTES), ffi.NULL)
    finalizer = region._finalizer
    finished = threading.Event()

    def collect_while_locked():
        nonlocal region
        # This is CFFI's internal lock that the finalizer can deadlock on.
        with ffi._lock, warnings.catch_warnings():
            warnings.simplefilter("ignore", ResourceWarning)
            del region
            gc.collect()
        finished.set()

    collector = threading.Thread(target=collect_while_locked, daemon=True)
    collector.start()
    assert finished.wait(5), "the finalizer waited on the CFFI lock its thread held"
    assert not finalizer.alive


def test_a_closed_region_is_not_freed_again_when_collected():
    client = _offline_client()
    region = _offline_region(client)
    region.close()

    with warnings.catch_warnings():
        warnings.simplefilter("error", ResourceWarning)
        del region
        gc.collect()

    assert len(client._lib.freed) == 1


def test_an_open_region_has_not_released_its_memory():
    region = _offline_region(_offline_client())

    assert region.memory_released is False


def test_a_closed_region_has_released_memory_the_fabric_let_go_of():
    region = _offline_region(_offline_client())

    region.close()

    assert region.memory_released is True


def test_memory_released_follows_the_fabric_after_close():
    # On tcp the fabric holds the memory past the close, then lets go once the
    # client's fabric closes. The property has to change when that happens.
    client = _offline_client()
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    region = RdmaRegion(client, bytearray(REGION_BYTES), raw)

    region.close()
    assert region.memory_released is False

    hold["released"] = True
    assert region.memory_released is True
    assert client._lib.freed_holds == [hold]


@pytest.mark.parametrize(
    ("error_type", "expected"),
    [
        (3, ConnectionError),
        (0, RdmaError),
    ],
)
def test_a_transfer_that_closed_its_region_closes_the_python_region(
    error_type, expected
):
    # The FFI says the region can no longer transfer, whatever the error class.
    # Closing it here makes `region.closed` the one thing a caller checks.
    client = _offline_client()
    raw = _FakeRegion()
    region = RdmaRegion(client, bytearray(REGION_BYTES), raw)
    result = _FakeResult(b"connection lost", error_type, region_closed=True)

    with pytest.raises(expected):
        _transfer(client, region, result)

    assert region.closed is True
    assert client._lib.freed == [raw]
    assert client._lib.freed_results == [result]
    assert region.memory_released is True


def test_a_cancelled_transfer_closes_the_python_region():
    # Closing the client is the way to cancel: the FFI call then returns with
    # the region closed, and the transfer closes the Python region itself,
    # exactly once, while it still has the region marked in use.
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)
    transfer = _BlockedTransfer(client, region)
    client._lib.set_result = _FakeResult(
        b"RDMA transfer cancelled - ClientError: the client was closed",
        0,
        region_closed=True,
    )

    outcome = transfer.finish()

    assert isinstance(outcome.get("raised"), ClosingError), outcome
    assert region.closed is True
    assert len(client._lib.freed) == 1
    region.close()
    assert len(client._lib.freed) == 1, "closing again is a no-op"


def test_a_region_closed_on_tcp_keeps_its_memory_until_the_fabric_lets_go():
    client = _offline_client()
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    memory = bytearray(REGION_BYTES)
    region = RdmaRegion(client, memory, raw)
    result = _FakeResult(b"connection lost", 3, region_closed=True)

    with pytest.raises(ConnectionError):
        _transfer(client, region, result)

    assert region.closed is True
    assert region.memory_released is False
    assert _RETAINED_RDMA_MEMORY.holds(memory)
    # Let the shared keeper go of it, so other tests start clean.
    hold["released"] = True
    assert region.memory_released is True


def test_a_failure_that_leaves_the_region_usable_keeps_it_open():
    # A server reply, such as a refused checksum, proves the server is done
    # with the memory, so the same region serves the next transfer.
    client = _offline_client()
    region = _offline_region(client)
    result = _FakeResult(b"CRC mismatch", 0)

    with pytest.raises(RdmaError):
        _transfer(client, region, result)

    assert region.closed is False
    assert client._lib.freed == []


def test_a_success_that_closed_the_region_still_returns_its_receipt():
    # A reply can win the race with a close that also revoked the region: the
    # bytes landed, but the region cannot be used again.
    client = _offline_client()
    region = _offline_region(client)
    result = _FakeResult(_FakeFfi.NULL, 0, found=True, region_closed=True)

    receipt = _transfer(client, region, result)

    assert receipt is not None
    assert region.closed is True


def _close_holding(client: GlideClient, memory) -> dict:
    """Close a region over `memory` whose memory the fabric keeps holding.

    Returns the hold. Set its ``"released"`` to let the memory go.
    """
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    RdmaRegion(client, memory, raw).close()
    return hold


@pytest.mark.parametrize(
    "same_bytes",
    [
        pytest.param(lambda memory: memory, id="same-object"),
        pytest.param(memoryview, id="other-view"),
        pytest.param(lambda memory: memoryview(memory)[16:32], id="slice"),
        pytest.param(lambda memory: memoryview(memory).cast("I"), id="cast"),
    ],
)
def test_memory_still_held_is_refused_for_a_new_region(same_bytes):
    # A late write from the closed region's transfer could land in a new
    # transfer's data, so the memory must not be registered again, by any view.
    client = _offline_client()
    client._core_client = object()
    memory = bytearray(REGION_BYTES)
    hold = _close_holding(client, memory)
    try:
        with pytest.raises(RdmaError, match="could still write into it"):
            client.register_rdma_region(same_bytes(memory))
        assert client._lib.registrations == [], "refused before the fabric"
    finally:
        # Let the shared keeper go of it, so other tests start clean.
        hold["released"] = True
        _RETAINED_RDMA_MEMORY.release_what_is_free()


def test_other_memory_registers_while_some_is_held():
    client = _offline_client()
    client._core_client = object()
    memory = bytearray(2 * REGION_BYTES)
    # Hold only the first half, so the second half sits right next to it.
    hold = _close_holding(client, memoryview(memory)[:REGION_BYTES])
    try:
        client.register_rdma_region(memoryview(memory)[REGION_BYTES:]).close()
        client.register_rdma_region(bytearray(REGION_BYTES)).close()
        assert client._lib.registrations == [REGION_BYTES, REGION_BYTES]
    finally:
        hold["released"] = True
        _RETAINED_RDMA_MEMORY.release_what_is_free()


def test_memory_registers_again_once_the_fabric_lets_go():
    client = _offline_client()
    client._core_client = object()
    memory = bytearray(REGION_BYTES)
    hold = _close_holding(client, memory)

    hold["released"] = True
    region = client.register_rdma_region(memory)

    assert region.capacity == REGION_BYTES
    region.close()


class _FakeCudaArray:
    """GPU memory as PyTorch and CuPy describe it, never dereferenced."""

    def __init__(
        self,
        address: int = 0x7F00_0000_0000,
        shape: tuple = (4, 256),
        typestr: str = "<f4",
        strides=None,
        readonly: bool = False,
        device: tuple = (2, 0),
        mask=None,
    ):
        self.address = address
        self.shape = shape
        self.typestr = typestr
        self.strides = strides
        self.readonly = readonly
        self.device = device
        self.mask = mask

    def __dlpack_device__(self):
        return self.device

    @property
    def __cuda_array_interface__(self):
        return {
            "data": (self.address, self.readonly),
            "shape": self.shape,
            "typestr": self.typestr,
            "strides": self.strides,
            "mask": self.mask,
            "version": 3,
        }


class _FakeTorchTensor(_FakeCudaArray):
    """A CUDA torch.Tensor whose __cuda_array_interface__ PyTorch refuses."""

    def __init__(
        self,
        contiguous: bool = True,
        refusal: Exception = KeyError("torch.bfloat16"),
        **kwargs,
    ):
        super().__init__(**kwargs)
        self.contiguous = contiguous
        self.refusal = refusal

    @property
    def __cuda_array_interface__(self):
        raise self.refusal

    def data_ptr(self) -> int:
        return self.address

    def is_contiguous(self) -> bool:
        return self.contiguous

    def numel(self) -> int:
        return self.shape[0] * self.shape[1]

    def element_size(self) -> int:
        return 2


def test_cuda_memory_is_registered_by_its_address_and_length():
    # The pointer and byte count both come from the object, so
    # `register_rdma_region(tensor)` is the whole call.
    client = _offline_client()
    client._core_client = object()
    memory = _FakeCudaArray(shape=(4, 256), typestr="<f4", device=(2, 1))

    region = client.register_rdma_region(memory)

    assert client._lib.device_registrations == [(memory.address, 4096)]
    assert client._lib.registrations == [], "not the host path"
    assert region.capacity == 4096
    assert repr(region) == "RdmaRegion(4096 bytes of CUDA memory)"
    region.close()


def test_registration_makes_the_tensors_gpu_context_current(gpu_contexts):
    # libfabric looks the memory up through CUDA on the calling thread, so the
    # memory's own GPU context is current for the FFI call and only for it.
    client = _offline_client()
    client._core_client = object()
    register = client._lib.register_rdma_cuda_region

    def register_inside_the_context(*arguments):
        gpu_contexts.append(("register", None))
        return register(*arguments)

    client._lib.register_rdma_cuda_region = register_inside_the_context
    memory = _FakeCudaArray(device=(2, 3))

    client.register_rdma_region(memory).close()

    assert gpu_contexts == [("enter", 3), ("register", None), ("exit", 3)]


class _FakeCudaDriver:
    """
    The CUDA driver calls `_gpu_context` and `_check_cuda_device_memory` make,
    recorded in order.
    """

    def __init__(self, fail: str = "", attributes=None, attribute_error: int = 0):
        self.calls: list = []
        self.fail = fail
        # Plain device memory unless a test says otherwise.
        self.attributes = {
            glide_client_module._CU_POINTER_ATTRIBUTE_IS_MANAGED: 0,
            glide_client_module._CU_POINTER_ATTRIBUTE_MEMORY_TYPE: 2,
            **(attributes or {}),
        }
        self.attribute_error = attribute_error

    def _call(self, name, code=0):
        self.calls.append(name)
        return 1 if name == self.fail else code

    def cuPointerGetAttribute(self, value, attribute, address):
        value._obj.value = self.attributes[attribute]
        return self._call(f"attribute({attribute}, {address:#x})", self.attribute_error)

    def cuDeviceGet(self, device, ordinal):
        device._obj.value = ordinal
        return self._call(f"cuDeviceGet({ordinal})")

    def cuDevicePrimaryCtxRetain(self, context, device):
        context._obj.value = 0x1000 + device.value
        return self._call(f"retain({device.value})")

    def cuCtxPushCurrent_v2(self, context):
        return self._call(f"push({context.value:#x})")

    def cuCtxPopCurrent_v2(self, context):
        return self._call("pop")

    def cuDevicePrimaryCtxRelease_v2(self, device):
        return self._call(f"release({device.value})")

    def cuGetErrorName(self, code, name):
        name._obj.value = b"CUDA_ERROR_INVALID_VALUE"
        return 0


def test_a_gpu_context_is_pushed_and_then_put_back(monkeypatch):
    driver = _FakeCudaDriver()
    monkeypatch.setattr(glide_client_module, "_cuda_driver", lambda: driver)

    with pytest.raises(ValueError, match="inside"):
        with _REAL_GPU_CONTEXT(2):
            driver.calls.append("body")
            raise ValueError("inside")

    assert driver.calls == [
        "cuDeviceGet(2)",
        "retain(2)",
        "push(0x1002)",
        "body",
        "pop",
        "release(2)",
    ], "the previous context comes back even when the block raises"


def test_a_failed_push_releases_the_context_and_names_the_error(monkeypatch):
    driver = _FakeCudaDriver(fail="push(0x1000)")
    monkeypatch.setattr(glide_client_module, "_cuda_driver", lambda: driver)

    with pytest.raises(RdmaError, match="cuCtxPushCurrent failed with CUDA_ERROR"):
        with _REAL_GPU_CONTEXT(0):
            driver.calls.append("body")

    assert driver.calls == ["cuDeviceGet(0)", "retain(0)", "push(0x1000)", "release(0)"]


def test_a_failed_pop_is_logged_so_a_registration_is_not_lost(monkeypatch):
    # By the time the block ends the registration may have succeeded. Raising
    # then would skip the code that frees it, so the failure is only logged.
    driver = _FakeCudaDriver(fail="pop")
    logged = []
    monkeypatch.setattr(glide_client_module, "_cuda_driver", lambda: driver)
    monkeypatch.setattr(
        glide_client_module.Logger,
        "log",
        lambda level, identifier, message: logged.append((level, message)),
    )

    with _REAL_GPU_CONTEXT(1):
        driver.calls.append("body")

    assert driver.calls[-2:] == ["pop", "release(1)"]
    assert [level for level, _ in logged] == [glide_client_module.Level.ERROR]
    assert "cuCtxPopCurrent failed with CUDA_ERROR" in logged[0][1]


def test_registration_asks_the_driver_inside_the_gpu_context(monkeypatch, gpu_contexts):
    # PyTorch reports managed memory as ordinary CUDA memory, so the driver is
    # asked how the memory was allocated, with its GPU's context current, before
    # anything is registered.
    client = _offline_client()
    client._core_client = object()
    register = client._lib.register_rdma_cuda_region

    def check_inside_the_context(address):
        gpu_contexts.append(("check", address))

    def register_inside_the_context(*arguments):
        gpu_contexts.append(("register", None))
        return register(*arguments)

    monkeypatch.setattr(
        glide_client_module, "_check_cuda_device_memory", check_inside_the_context
    )
    client._lib.register_rdma_cuda_region = register_inside_the_context
    memory = _FakeCudaArray(device=(2, 3))

    client.register_rdma_region(memory).close()

    assert gpu_contexts == [
        ("enter", 3),
        ("check", memory.address),
        ("register", None),
        ("exit", 3),
    ]


def test_a_driver_that_does_not_load_raises_rdma_error_and_is_tried_again(
    monkeypatch,
):
    def fail_to_load(name):
        raise OSError(f"{name}: cannot open shared object file")

    monkeypatch.setattr(glide_client_module, "_CUDA_DRIVER", None)
    monkeypatch.setattr(glide_client_module.ctypes, "CDLL", fail_to_load)

    for _ in range(2):
        with pytest.raises(RdmaError, match="libcuda.so.1 could not be loaded") as e:
            glide_client_module._cuda_driver()
        assert isinstance(e.value.__cause__, OSError)
    assert glide_client_module._CUDA_DRIVER is None


ATTRIBUTE_IS_MANAGED = glide_client_module._CU_POINTER_ATTRIBUTE_IS_MANAGED
ATTRIBUTE_MEMORY_TYPE = glide_client_module._CU_POINTER_ATTRIBUTE_MEMORY_TYPE


def test_the_driver_is_asked_whether_memory_is_managed_and_its_type(monkeypatch):
    driver = _FakeCudaDriver()
    monkeypatch.setattr(glide_client_module, "_cuda_driver", lambda: driver)

    _REAL_CHECK_CUDA_DEVICE_MEMORY(0x7000)

    assert driver.calls == [
        f"attribute({ATTRIBUTE_IS_MANAGED}, 0x7000)",
        f"attribute({ATTRIBUTE_MEMORY_TYPE}, 0x7000)",
    ]


@pytest.mark.parametrize(
    ("driver", "error", "message"),
    [
        pytest.param(
            _FakeCudaDriver(attributes={ATTRIBUTE_IS_MANAGED: 1}),
            TypeError,
            "managed memory",
            id="managed",
        ),
        pytest.param(
            # CU_MEMORYTYPE_HOST: host memory a library reported as CUDA memory.
            _FakeCudaDriver(attributes={ATTRIBUTE_MEMORY_TYPE: 1}),
            TypeError,
            "memory type 1",
            id="host",
        ),
        pytest.param(
            _FakeCudaDriver(attribute_error=1),  # CUDA_ERROR_INVALID_VALUE
            TypeError,
            "not CUDA memory",
            id="unknown-to-cuda",
        ),
        pytest.param(
            _FakeCudaDriver(attribute_error=201),  # CUDA_ERROR_INVALID_CONTEXT
            RdmaError,
            r"cuPointerGetAttribute\(IS_MANAGED\) failed with CUDA_ERROR",
            id="driver-error",
        ),
    ],
)
def test_memory_the_driver_does_not_report_as_device_memory_is_refused(
    monkeypatch, driver, error, message
):
    monkeypatch.setattr(glide_client_module, "_cuda_driver", lambda: driver)

    with pytest.raises(error, match=message):
        _REAL_CHECK_CUDA_DEVICE_MEMORY(0x7000)


def test_managed_memory_reported_as_cuda_memory_is_never_registered(
    monkeypatch, gpu_contexts
):
    # What PyTorch does for a tensor from a managed-memory allocator.
    driver = _FakeCudaDriver(attributes={ATTRIBUTE_IS_MANAGED: 1})
    monkeypatch.setattr(glide_client_module, "_cuda_driver", lambda: driver)
    monkeypatch.setattr(
        glide_client_module,
        "_check_cuda_device_memory",
        _REAL_CHECK_CUDA_DEVICE_MEMORY,
    )
    client = _offline_client()
    client._core_client = object()
    memory = _FakeCudaArray(device=(2, 0))

    with pytest.raises(TypeError, match="managed memory"):
        client.register_rdma_region(memory)

    assert client._lib.device_registrations == []
    assert gpu_contexts == [("enter", 0), ("exit", 0)], "the context is put back"


@pytest.mark.parametrize(
    "refusal",
    [
        # Older PyTorch had no typestr for bfloat16, which model caches are
        # mostly made of.
        pytest.param(KeyError("torch.bfloat16"), id="no-typestr"),
        pytest.param(
            RuntimeError(
                "Can't get __cuda_array_interface__ on Variable that requires grad"
            ),
            id="requires-grad",
        ),
    ],
)
def test_a_tensor_without_a_cuda_array_interface_is_registered_by_data_ptr(refusal):
    client = _offline_client()
    client._core_client = object()
    memory = _FakeTorchTensor(shape=(8, 64), refusal=refusal)

    region = client.register_rdma_region(memory)
    client.rdma_get(b"key", region.window(0, 8))
    region.close()

    assert client._lib.device_registrations == [(memory.address, 1024)]
    assert len(client._lib.sets) == 1, "and transfers, which check the range again"


def test_size_one_dimensions_may_carry_any_stride():
    # NumPy and PyTorch report arbitrary strides for dimensions of extent 1,
    # which do not make the memory any less contiguous.
    client = _offline_client()
    client._core_client = object()
    memory = _FakeCudaArray(shape=(1, 4, 8), typestr="|u1", strides=(999, 8, 1))

    client.register_rdma_region(memory).close()

    assert client._lib.device_registrations == [(memory.address, 32)]


@pytest.mark.parametrize(
    ("memory", "message"),
    [
        pytest.param(_FakeCudaArray(readonly=True), "must be writable", id="read-only"),
        pytest.param(
            _FakeCudaArray(shape=(4, 4), typestr="<f4", strides=(32, 4)),
            "C-contiguous",
            id="strided",
        ),
        pytest.param(
            # `zip` would drop the second dimension and accept the first.
            _FakeCudaArray(shape=(2, 3), typestr="<f4", strides=(4,)),
            "1 strides for 2 dimensions",
            id="strides-rank-mismatch",
        ),
        pytest.param(
            _FakeTorchTensor(contiguous=False), "C-contiguous", id="torch-strided"
        ),
        # Views such as `x.conj()`: PyTorch applies the bit only when it reads them.
        pytest.param(
            type("_Conj", (_FakeCudaArray,), {"is_conj": lambda self: True})(),
            "resolve_conj",
            id="conj-view",
        ),
        pytest.param(
            type("_Neg", (_FakeCudaArray,), {"is_neg": lambda self: True})(),
            "resolve_neg",
            id="neg-view",
        ),
        pytest.param(_FakeCudaArray(mask=object()), "mask", id="masked"),
        pytest.param(_FakeCudaArray(device=(13, 0)), "managed memory", id="managed"),
        pytest.param(_FakeCudaArray(device=(10, 0)), "device type 10", id="rocm"),
    ],
)
def test_unusable_gpu_memory_is_refused_before_registration(memory, message):
    client = _offline_client()
    client._core_client = object()

    with pytest.raises(TypeError, match=message):
        client.register_rdma_region(memory)

    assert client._lib.device_registrations == []


def test_cuda_memory_without_an_address_is_refused():
    class _NoAddress:
        def __dlpack_device__(self):
            return (2, 0)

    client = _offline_client()
    client._core_client = object()

    with pytest.raises(TypeError, match="__cuda_array_interface__"):
        client.register_rdma_region(_NoAddress())


def test_host_memory_takes_the_host_path_without_being_asked_about_a_gpu(gpu_contexts):
    # A NumPy array has `__dlpack_device__` too. Memory with the buffer protocol
    # registers as it always did, without that being called.
    class _HostArray(bytearray):
        def __dlpack_device__(self):
            raise AssertionError("__dlpack_device__ is not called for a buffer")

    client = _offline_client()
    client._core_client = object()

    client.register_rdma_region(_HostArray(REGION_BYTES)).close()

    assert client._lib.registrations == [REGION_BYTES]
    assert client._lib.device_registrations == []
    assert gpu_contexts == [], "and no GPU context is made current"


@pytest.mark.parametrize(
    "memory",
    [
        pytest.param(object(), id="no-dlpack"),
        pytest.param(
            type("_CpuTensor", (), {"__dlpack_device__": lambda self: (1, 0)})(),
            id="host-dlpack",
        ),
    ],
)
def test_memory_that_is_neither_a_buffer_nor_on_a_gpu_keeps_its_error(memory):
    # Such as a CPU torch.Tensor: refused with the buffer protocol's own error,
    # as before GPU memory was accepted.
    client = _offline_client()
    client._core_client = object()

    with pytest.raises(TypeError, match="bytes-like object is required"):
        client.register_rdma_region(memory)


def test_a_gpu_region_has_no_host_view():
    # The CPU cannot address GPU memory, so a view of it would read garbage
    # or fault.
    client = _offline_client()
    client._core_client = object()
    region = client.register_rdma_region(_FakeCudaArray())

    with pytest.raises(RdmaError, match="GPU memory"):
        region.memoryview()
    with pytest.raises(RdmaError, match="GPU memory"):
        region.window(0, 8).memoryview()
    region.close()


@pytest.mark.parametrize(
    "change",
    [
        pytest.param({"address": 0x7F00_0000_1000}, id="moved"),
        pytest.param({"shape": (4, 128)}, id="resized"),
        pytest.param({"strides": (4, 16)}, id="relaid"),
        pytest.param({"device": (2, 1)}, id="other-gpu"),
    ],
)
def test_gpu_memory_whose_range_changed_is_refused_before_the_ffi(change):
    # A tensor can move, change size or change layout after registration, which
    # the fabric cannot see: it would keep transferring the range it registered.
    client = _offline_client()
    client._core_client = object()
    memory = _FakeCudaArray()
    region = client.register_rdma_region(memory)
    registered = dict(vars(memory))

    vars(memory).update(change)
    with pytest.raises(RdmaError, match="has moved, been resized, or changed layout"):
        client.rdma_get(b"key", region.window(0, 8))
    assert client._lib.sets == [], "refused before the FFI"
    assert region.closed is False

    vars(memory).update(registered)
    client.rdma_get(b"key", region.window(0, 8))
    assert len(client._lib.sets) == 1, "the region was left usable"
    region.close()


def test_gpu_memory_still_held_is_refused_for_a_new_region():
    client = _offline_client()
    client._core_client = object()
    memory = _FakeCudaArray()
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    cuda_memory = _CudaMemory(memory.address, memory.address + 4096, 0)
    RdmaRegion(client, memory, raw, cuda_memory).close()
    try:
        with pytest.raises(RdmaError, match="could still write into it"):
            client.register_rdma_region(_FakeCudaArray(address=memory.address + 8))
        assert client._lib.device_registrations == []
    finally:
        hold["released"] = True
        _RETAINED_RDMA_MEMORY.release_what_is_free()


def test_a_second_transfer_on_a_region_in_use_is_refused():
    # Both FFI calls would take the region exclusively at once, so the second
    # is refused in Python before it reaches the FFI.
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)
    first = _BlockedTransfer(client, region)

    with pytest.raises(RdmaError, match="in use by another transfer"):
        client.rdma_set(b"key", region.window())
    assert len(client._lib.sets) == 1, "only the first transfer reached the FFI"

    assert first.finish() == {"returned": None}
    client._lib.set_gate = None
    client.rdma_set(b"key", region.window())
    assert len(client._lib.sets) == 2, "the region is free again once it returns"
    region.close()


def test_closing_a_region_in_use_is_refused():
    # Freeing the region under the transfer would corrupt memory, so the close
    # raises and leaves the region alone.
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)
    transfer = _BlockedTransfer(client, region)

    with pytest.raises(RdmaError, match="close the client to cancel"):
        region.close()
    assert client._lib.freed == [], "the region was not freed under the transfer"
    assert region.closed is False

    assert transfer.finish() == {"returned": None}
    region.close()
    assert len(client._lib.freed) == 1


def test_closing_an_idle_client_frees_it_at_once():
    # With no RDMA call running, nothing can be using the native client.
    client = _offline_client()
    native = client._core_client = object()

    client.close()

    assert client._lib.client_closes == [native]
    assert client._lib.region_closes == [], "close_client revokes the regions itself"


def test_closing_mid_transfer_cancels_and_frees_after_the_transfer():
    # Freeing the native client under the transfer is a use-after-free, so the
    # close only revokes the regions, and the transfer frees the client on its
    # way out.
    client = _offline_client()
    native = client._core_client = object()
    region = _offline_region(client)
    transfer = _BlockedTransfer(client, region)

    client.close()

    assert client._lib.region_closes == [native]
    assert client._lib.client_closes == [], "not freed under the transfer"
    assert transfer.finish() == {"returned": None}
    assert client._lib.client_closes == [native], "freed once it returned"
    assert client._rdma_calls == 0
    region.close()


class _FakeCallback:
    """An FFI callback as the client holds one: freed once nothing refers to it."""


def test_closing_mid_transfer_keeps_the_callbacks_until_the_client_is_freed():
    # The native client keeps delivering pubsub messages and refreshing IAM
    # tokens until it is freed, so its callbacks must outlive it, or it calls
    # freed code.
    client = _offline_client()
    native = client._core_client = object()
    client._pubsub_callback_ref = _FakeCallback()
    client._credential_provider_callback_ref = _FakeCallback()
    callbacks = [
        weakref.ref(client._pubsub_callback_ref),
        weakref.ref(client._credential_provider_callback_ref),
    ]
    alive_at_free = []

    def close_client(core_client):
        gc.collect()
        alive_at_free.append(all(callback() is not None for callback in callbacks))
        client._lib.client_closes.append(core_client)

    client._lib.close_client = close_client
    transfer = _BlockedTransfer(client, _offline_region(client))

    client.close()
    gc.collect()
    assert all(callback() is not None for callback in callbacks), "still callable"

    transfer.finish()
    assert client._lib.client_closes == [native]
    assert alive_at_free == [True]
    gc.collect()
    assert all(callback() is None for callback in callbacks), "released after"


class _FakeCredentialOwner:
    """A credential provider owner: the IAM refresh calls the provider while it is open."""

    def __init__(self):
        self.closed = False

    def close(self):
        self.closed = True


def test_closing_an_idle_client_stops_iam_refresh_at_once():
    client = _offline_client()
    client._core_client = object()
    owner = client._credential_provider_callback_owner = _FakeCredentialOwner()

    client.close()

    assert owner.closed is True
    assert client._credential_provider_callback_owner is None


def test_closing_mid_transfer_keeps_iam_refresh_working_until_the_client_is_freed():
    # The native client refreshes its IAM token until it is freed, and a
    # closed owner makes every refresh fail.
    client = _offline_client()
    native = client._core_client = object()
    owner = client._credential_provider_callback_owner = _FakeCredentialOwner()
    open_at_free = []

    def close_client(core_client):
        open_at_free.append(not owner.closed)
        client._lib.client_closes.append(core_client)

    client._lib.close_client = close_client
    transfer = _BlockedTransfer(client, _offline_region(client))

    client.close()
    assert owner.closed is False, "the native client can still refresh"

    transfer.finish()
    assert client._lib.client_closes == [native]
    assert open_at_free == [True]
    assert owner.closed is True
    assert client._credential_provider_callback_owner is None


def test_the_last_of_several_transfers_frees_the_client():
    client = _offline_client()
    native = client._core_client = object()
    first = _BlockedTransfer(client, _offline_region(client))
    # A second call holding the client, as another thread's transfer would.
    client._begin_rdma_call()

    client.close()
    first.finish()
    assert client._lib.client_closes == [], "one call is still running"

    client._end_rdma_call()
    assert client._lib.client_closes == [native]


def test_a_call_that_fails_still_lets_the_client_go():
    # A refusal happens inside the call too, so it must end the call, or a
    # later close would leave the client for a call that never ends.
    client = _offline_client()
    native = client._core_client = object()
    region = _offline_region(client)
    window = region.window()
    region.close()
    failed = _FakeRegistration(None)
    failed.error_message = b"the fabric refused it"
    client._lib.register_rdma_region = lambda *arguments: failed

    with pytest.raises(RdmaError, match="closed"):
        client.rdma_set(b"key", window)
    with pytest.raises(RdmaError, match="refused"):
        client.register_rdma_region(bytearray(REGION_BYTES))

    assert client._rdma_calls == 0
    client.close()
    assert client._lib.client_closes == [native]


def _fail_to_build_regions(monkeypatch) -> None:
    """Make building an RdmaRegion raise, at the last step that can fail."""

    def refuse(*arguments, **keywords):
        raise RuntimeError("could not build the region")

    monkeypatch.setattr("glide_sync.glide_client.weakref.finalize", refuse)


def test_a_region_that_fails_to_build_is_freed(monkeypatch):
    # The fabric registered the memory, but no RdmaRegion owns it to free it
    # later, so the registration itself has to free it.
    client = _offline_client()
    client._core_client = object()
    raw = _FakeRegion()
    client._lib.register_rdma_region = lambda *arguments: _FakeRegistration(raw)
    _fail_to_build_regions(monkeypatch)

    with pytest.raises(RuntimeError, match="could not build"):
        client.register_rdma_region(bytearray(REGION_BYTES))

    assert client._lib.freed == [raw]
    assert client._rdma_calls == 0


def test_a_kept_error_from_a_region_that_fails_to_build_is_collected_safely():
    # The half-built region holds an export on the caller's memory. When that
    # memory is a memoryview, collecting the kept error used to crash Python
    # 3.9. The real CFFI is needed here: the fake one takes no exports.
    _survives_collecting_a_kept_error(
        "client.register_rdma_region(memoryview(bytearray(64)))",
        setup="""
            import threading

            import glide_sync.glide_client as module

            ffi = module._SYNC_FFI.ffi

            class Registration:
                error_message = ffi.NULL
                region = object()

            class Lib:
                def register_rdma_region(self, *arguments):
                    return Registration()

                def free_rdma_registration(self, registration):
                    pass

                def free_rdma_region(self, region):
                    return ffi.NULL

            def refuse(*arguments, **keywords):
                raise RdmaError("could not build the region")

            module.weakref.finalize = refuse

            client = GlideClient.__new__(GlideClient)
            client._ffi = ffi
            client._lib = Lib()
            client._is_closed = False
            client._client_lock = threading.Lock()
            client._rdma_calls = 0
            client._deferred_core_client = ffi.NULL
            client._core_client = object()
            """,
    )


def test_a_region_that_fails_to_build_keeps_memory_the_fabric_holds(monkeypatch):
    client = _offline_client()
    client._core_client = object()
    memory = bytearray(REGION_BYTES)
    raw = _FakeRegion()
    hold = {"released": False}
    client._lib.holds[id(raw)] = hold
    client._lib.register_rdma_region = lambda *arguments: _FakeRegistration(raw)
    _fail_to_build_regions(monkeypatch)

    with pytest.raises(RuntimeError, match="could not build"):
        client.register_rdma_region(memory)

    assert _RETAINED_RDMA_MEMORY.holds(memory), "kept while the fabric holds it"
    hold["released"] = True
    _RETAINED_RDMA_MEMORY.release_what_is_free()
    assert not _RETAINED_RDMA_MEMORY.holds(memory)


def test_a_region_that_cannot_be_revoked_is_logged(monkeypatch):
    client = _offline_client()
    client._core_client = object()
    client._lib.close_regions_error = b"device error"
    logged = []
    monkeypatch.setattr(
        "glide_sync.glide_client.Logger.log",
        lambda level, identifier, message: logged.append(message),
    )
    client._begin_rdma_call()

    client.close()

    assert client._lib.freed_strings == [b"device error"]
    assert any("device error" in message for message in logged), logged
    client._end_rdma_call()


def test_a_transfer_on_a_closed_client_raises_closing_error_first():
    # A cancel closes both the client and the region, and a retry should say
    # the client is gone rather than that the region is.
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)
    window = region.window()
    region.close()
    client._is_closed = True

    with pytest.raises(ClosingError):
        client.rdma_set(b"key", window)


def _set_with_recovery(client: GlideClient, state: dict) -> None:
    """The recovery the documentation recommends, exactly as a caller writes it.

    `state` holds the caller's ``"slab"`` and its current ``"region"``, which this
    replaces when it registers the slab again.
    """
    try:
        client.rdma_set(b"key", state["region"].window(0, 8))
    except GlideError:
        if state["region"].closed and not client.closed:
            state["region"] = client.register_rdma_region(state["slab"])
        raise


def _recovery_state(client: GlideClient) -> dict:
    client._core_client = object()
    slab = bytearray(REGION_BYTES)
    return {"slab": slab, "region": client.register_rdma_region(slab)}


def test_recovery_registers_the_memory_again_after_a_lost_connection():
    client = _offline_client()
    state = _recovery_state(client)
    lost = state["region"]
    client._lib.set_result = _FakeResult(b"connection lost", 3, region_closed=True)

    with pytest.raises(ConnectionError, match="connection lost"):
        _set_with_recovery(client, state)

    assert lost.closed
    assert state["region"] is not lost and not state["region"].closed
    assert client._lib.registrations == [REGION_BYTES, REGION_BYTES]
    state["region"].close()


def test_recovery_keeps_a_region_the_failure_left_usable():
    client = _offline_client()
    state = _recovery_state(client)
    usable = state["region"]
    client._lib.set_result = _FakeResult(b"CRC mismatch", 0)

    with pytest.raises(RdmaError, match="CRC mismatch"):
        _set_with_recovery(client, state)

    assert state["region"] is usable and not usable.closed
    assert client._lib.registrations == [REGION_BYTES]
    usable.close()


def test_recovery_leaves_a_closed_client_alone():
    # A transfer cancelled by closing the client: registering again could only
    # raise ClosingError over the original error, so the recovery skips it.
    client = _offline_client()
    state = _recovery_state(client)
    client._lib.set_result = _FakeResult(
        b"RDMA transfer cancelled: the client was closed", 0, region_closed=True
    )
    transfer = client._lib.rdma_set

    def closed_mid_transfer(*arguments):
        # Another thread closes the client while this transfer is blocked.
        client._is_closed = True
        return transfer(*arguments)

    client._lib.rdma_set = closed_mid_transfer

    with pytest.raises(ClosingError, match="the client was closed"):
        _set_with_recovery(client, state)

    assert state["region"].closed
    assert client._lib.registrations == [REGION_BYTES]


def test_recovery_refuses_memory_the_fabric_still_holds():
    # On tcp the lost transfer's memory stays held, so registering it again
    # raises RdmaError, with the original failure as its context.
    client = _offline_client()
    state = _recovery_state(client)
    hold = {"released": False}
    client._lib.holds[id(state["region"]._region)] = hold
    client._lib.set_result = _FakeResult(b"connection lost", 3, region_closed=True)
    try:
        with pytest.raises(RdmaError, match="could still write into it") as raised:
            _set_with_recovery(client, state)
        assert isinstance(raised.value.__context__, ConnectionError)
        assert client._lib.registrations == [REGION_BYTES]
    finally:
        hold["released"] = True
        _RETAINED_RDMA_MEMORY.release_what_is_free()


def _offline_set(checksum=None):
    """Call `rdma_set` on an offline client and return the FFI's record of it."""
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)
    if checksum is None:
        client.rdma_set(b"key", region.window(0, 8))
    else:
        client.rdma_set(b"key", region.window(0, 8), checksum=checksum)
    return client._lib


@pytest.mark.parametrize(
    ("checksum", "mode", "value"),
    [
        (RdmaSetChecksum.Skip(), _FakeLib.RDMA_SET_CHECKSUM_SKIP, 0),
        (RdmaSetChecksum.Compute(), _FakeLib.RDMA_SET_CHECKSUM_COMPUTE, 0),
        (
            RdmaSetChecksum.Known(0xE3069283),
            _FakeLib.RDMA_SET_CHECKSUM_KNOWN,
            0xE3069283,
        ),
        (RdmaSetChecksum.Known(0), _FakeLib.RDMA_SET_CHECKSUM_KNOWN, 0),
        (
            RdmaSetChecksum.Known(0xFFFFFFFF),
            _FakeLib.RDMA_SET_CHECKSUM_KNOWN,
            0xFFFFFFFF,
        ),
    ],
)
def test_a_checksum_choice_reaches_the_ffi_as_its_mode_and_value(checksum, mode, value):
    lib = _offline_set(checksum)
    assert len(lib.sets) == 1
    assert lib.sets[0][-2:] == (mode, value)


def test_a_write_sends_no_checksum_by_default():
    lib = _offline_set()
    assert lib.sets[0][-2:] == (_FakeLib.RDMA_SET_CHECKSUM_SKIP, 0)


@pytest.mark.parametrize("value", [-1, 0x1_0000_0000, True, "123", 1.0])
def test_a_known_checksum_outside_32_bits_is_refused_before_the_ffi(value):
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)

    with pytest.raises(ValueError, match="unsigned 32-bit integer"):
        client.rdma_set(b"key", region.window(0, 8), RdmaSetChecksum.Known(value))

    assert client._lib.sets == []


@pytest.mark.parametrize("checksum", [None, 0, "compute", RdmaSetChecksum])
def test_a_checksum_that_is_not_a_choice_is_refused_before_the_ffi(checksum):
    client = _offline_client()
    client._core_client = object()
    region = _offline_region(client)

    with pytest.raises(TypeError, match="RdmaSetChecksum"):
        client.rdma_set(b"key", region.window(0, 8), checksum)

    assert client._lib.sets == []


def test_a_real_failure_is_reported_even_if_the_client_closed_meanwhile():
    # A read whose reply claimed more bytes than the window, then a close: the
    # caller must still learn about the oversized reply, not just the close.
    client = _offline_client()
    client._is_closed = True
    result = _FakeResult(
        b"RDMA error - UserOperationError: value of 8192 bytes exceeds the 4096 "
        b"byte registered window",
        0,
    )

    with pytest.raises(RdmaError, match="exceeds") as raised:
        client._handle_rdma_result(result)

    assert not isinstance(raised.value, ClosingError)


@pytest.mark.parametrize(
    ("offset", "length", "message"),
    [
        (-1, None, "offset must not be negative"),
        (REGION_BYTES + 1, None, "past the end"),
        (0, -1, "length must not be negative"),
        (0, REGION_BYTES + 1, "runs past the end"),
        (REGION_BYTES - 1, 2, "runs past the end"),
    ],
)
def test_a_window_outside_the_region_is_refused(offset, length, message):
    # Caught when the window is made rather than on the wire: a bad window would
    # otherwise cost a round trip to learn what the region's own size says.
    region = _offline_region(_offline_client())

    with pytest.raises(RdmaError, match=message):
        region.window(offset, length)


def test_a_non_window_is_refused():
    client = _offline_client()
    region = _offline_region(client)

    client._core_client = object()

    with pytest.raises(TypeError, match="must be an RdmaWindow"):
        client.rdma_get(b"key", object())

    # A region is not a window: the transfer needs bounds, not a whole region.
    with pytest.raises(TypeError, match="must be an RdmaWindow"):
        client.rdma_get(b"key", region)
    assert client._lib.sets == [], "refused before the FFI"


@pytest.mark.parametrize("cluster_mode", [True, False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
@pytest.mark.parametrize(
    ("memory", "message"),
    [
        pytest.param(bytes(REGION_BYTES), "must be writable", id="read-only"),
        pytest.param(memoryview(bytearray(8))[::2], "C-contiguous", id="strided"),
    ],
)
def test_unusable_memory_is_refused_before_registration(
    glide_sync_client: GlideClient, memory, message
):
    # The server writes into this memory directly, so it has to be writable and
    # laid out the way the fabric will address it.
    with pytest.raises(TypeError, match=message):
        glide_sync_client.register_rdma_region(memory)


@pytest.mark.parametrize("cluster_mode", [True, False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
def test_registering_without_a_fabric_names_the_cause(glide_sync_client: GlideClient):
    # The common mistake: RDMA calls on a client that was never configured for
    # it. The error has to say which configuration is missing, or, in a build
    # without RDMA, that the support itself is missing.
    cause = (
        "RDMA configuration"
        if GlideClient.rdma_available()
        else "no RDMA support compiled in"
    )
    with pytest.raises(RdmaError, match=cause):
        glide_sync_client.register_rdma_region(bytearray(REGION_BYTES))


@pytest.mark.parametrize("cluster_mode", [False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
def test_a_kept_registration_error_is_collected_safely(
    glide_sync_client: GlideClient,
):
    # Keeping an error is ordinary, for example to report it later. Its
    # traceback keeps the failed registration's frame alive, and collecting
    # that frame used to crash Python 3.9.
    address = glide_sync_client._config.addresses[0]
    _survives_collecting_a_kept_error(
        "client.register_rdma_region(bytearray(64))",
        setup=(
            "from glide_shared.config import GlideClientConfiguration, NodeAddress; "
            "client = GlideClient.create(GlideClientConfiguration("
            f"addresses=[NodeAddress({address.host!r}, {address.port}, "
            f"unix_socket_path={address.unix_socket_path!r})]))"
        ),
    )


@pytest.mark.parametrize("cluster_mode", [True, False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
def test_an_rdma_client_against_a_plain_server_still_works(
    glide_sync_client: GlideClient,
):
    # Asking for RDMA asks for a faster path to the keys the caller chooses. A
    # server that cannot serve it is still a server, so the client is built and
    # ordinary commands are untouched. The handshake is what such a server
    # refuses, and it is sent by the first transfer, so that is where the refusal
    # is reported. A build with no RDMA support fails earlier, before any
    # connection is made, because there is no fabric to open.
    config = type(glide_sync_client._config)(
        addresses=glide_sync_client._config.addresses,
        rdma=RdmaConfiguration(provider=RdmaProvider.Tcp()),
    )

    if not GlideClient.rdma_usable():
        with pytest.raises(Exception) as caught:
            type(glide_sync_client).create(config)
        message = str(caught.value)
        assert (
            "no RDMA support compiled in" in message
            or "libfabric unavailable" in message
            or _TCP_PROVIDER_NOT_BUILT in message
        ), f"unhelpful message for an unusable machine: {message}"
        return

    client = _create_tcp_client(type(glide_sync_client), config)
    try:
        client.set(b"plain-key", b"plain-value")
        assert client.get(b"plain-key") == b"plain-value"

        region = client.register_rdma_region(bytearray(REGION_BYTES))
        try:
            with pytest.raises(RdmaError) as caught:
                client.rdma_get(b"plain-key", region.window(0, REGION_BYTES))
            message = str(caught.value)
            assert "no RDMA module loaded" in message, message
            assert region.closed is False, "a refusal is a reply, so it stays open"
        finally:
            region.close()
    finally:
        client.close()


@pytest.mark.parametrize("cluster_mode", [False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
def test_gpu_memory_needs_a_client_with_device_memory(glide_sync_client: GlideClient):
    # Through the real FFI: a client opened for host memory refuses GPU memory
    # by naming the setting, before the fabric would touch the address, and a
    # client asking for device memory on a provider without FI_HMEM is not
    # created at all.
    if not GlideClient.rdma_usable():
        pytest.skip("needs libfabric to open a tcp fabric")
    addresses = glide_sync_client._config.addresses
    client = _create_tcp_client(
        type(glide_sync_client),
        GlideClientConfiguration(
            addresses=addresses, rdma=RdmaConfiguration(provider=RdmaProvider.Tcp())
        ),
    )
    try:
        with pytest.raises(RdmaError, match="device memory"):
            client.register_rdma_region(_FakeCudaArray())
    finally:
        client.close()

    with pytest.raises(ClosingError, match="FI_HMEM"):
        GlideClient.create(
            GlideClientConfiguration(
                addresses=addresses,
                rdma=RdmaConfiguration(provider=RdmaProvider.Tcp(), device_memory=True),
            )
        )


class _DroppingProxy:
    """
    Forwards one server's connections, but drops a connection instead of
    forwarding a command that contains `trigger`, so the command is never
    answered and the client sees the connection lost.
    """

    def __init__(self, server: NodeAddress, trigger: bytes):
        self._server = (server.host, server.port)
        self._trigger = trigger
        self._listener = socket.create_server(("127.0.0.1", 0))
        self.address = NodeAddress("127.0.0.1", self._listener.getsockname()[1])
        self.dropped = threading.Event()
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                client, _ = self._listener.accept()
            except OSError:
                return
            server = socket.create_connection(self._server)
            threading.Thread(
                target=self._pipe, args=(client, server, True), daemon=True
            ).start()
            threading.Thread(
                target=self._pipe, args=(server, client, False), daemon=True
            ).start()

    def _pipe(self, source, sink, from_client):
        try:
            while data := source.recv(65536):
                if from_client and self._trigger in data:
                    self.dropped.set()
                    break
                sink.sendall(data)
        except OSError:
            pass
        for end in (source, sink):
            try:
                end.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            end.close()

    def close(self):
        # Closing alone can leave accept() blocked on Linux.
        try:
            self._listener.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        finally:
            self._listener.close()


@pytest.mark.requires_tcp
@pytest.mark.parametrize("cluster_mode", [False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
def test_a_transfer_whose_connection_is_lost_closes_its_region(
    glide_sync_client: GlideClient,
):
    # Losing the connection mid-transfer says nothing about whether the server
    # got the command, so the core closes the region. The caller sees that on
    # the region itself, and the client keeps working: a new region is all the
    # next transfer needs. The transfer's first command is the handshake, which
    # the proxy drops, and the plain server behind it would refuse anyway.
    if not GlideClient.rdma_usable():
        pytest.skip("needs libfabric to open a tcp fabric")
    proxy = _DroppingProxy(glide_sync_client._config.addresses[0], b"BLOB.RDMA")
    try:
        client = _create_tcp_client(
            GlideClient,
            GlideClientConfiguration(
                addresses=[proxy.address],
                rdma=RdmaConfiguration(provider=RdmaProvider.Tcp()),
            ),
        )
        try:
            region = client.register_rdma_region(bytearray(REGION_BYTES))

            with pytest.raises(ConnectionError):
                client.rdma_get(b"glide-py-rdma-lost", region.window())

            assert proxy.dropped.is_set()
            assert region.closed is True
            # On tcp a write could still land, so the memory stays held until the
            # client's fabric closes.
            assert region.memory_released is False
            with pytest.raises(RdmaError, match="closed"):
                region.window()

            client.set(b"glide-py-rdma-lost", b"still works")
            assert client.get(b"glide-py-rdma-lost") == b"still works"
            fresh = client.register_rdma_region(bytearray(REGION_BYTES))
            fresh.close()
            client.delete([b"glide-py-rdma-lost"])
        finally:
            client.close()
    finally:
        proxy.close()
    assert region.memory_released is True, "closing the client lets it go"


@pytest.mark.parametrize("failure", ["provider", "setup", "transfer", "close"])
def test_a_proxy_is_closed_when_transfer_setup_or_execution_fails(monkeypatch, failure):
    proxies = []

    class ObservedProxy(_DroppingProxy):
        def __init__(self, server, trigger):
            self.accept_finished = threading.Event()
            super().__init__(server, trigger)
            proxies.append(self)

        def _accept(self):
            try:
                super()._accept()
            finally:
                self.accept_finished.set()

    base = _offline_client()
    base._config = GlideClientConfiguration(addresses=[NodeAddress("127.0.0.1", 0)])
    client = _offline_client()
    client._core_client = object()
    close_client = client.close

    def fail_transfer(memory):
        raise RuntimeError("transfer setup failed")

    def finish_client():
        close_client()
        if failure == "close":
            raise RuntimeError("client close failed")

    def create_client(config):
        if failure == "provider":
            raise RdmaError(_TCP_PROVIDER_NOT_BUILT)
        if failure == "setup":
            raise RuntimeError("client setup failed")
        return client

    monkeypatch.setattr(GlideClient, "rdma_usable", staticmethod(lambda: True))
    monkeypatch.setattr(GlideClient, "create", staticmethod(create_client))
    monkeypatch.setattr(client, "register_rdma_region", fail_transfer)
    monkeypatch.setattr(client, "close", finish_client)
    monkeypatch.setitem(globals(), "_DroppingProxy", ObservedProxy)
    expected = pytest.skip.Exception if failure == "provider" else RuntimeError

    try:
        with pytest.raises(
            expected,
            match={
                "provider": "this build has no tcp RDMA provider",
                "setup": "client setup failed",
                "transfer": "transfer setup failed",
                "close": "client close failed",
            }[failure],
        ):
            test_a_transfer_whose_connection_is_lost_closes_its_region(base)
        assert len(proxies) == 1
        assert proxies[0]._listener.fileno() == -1, "the listener was closed"
        assert proxies[0].accept_finished.wait(5), "the accept thread returned"
        assert len(client._lib.client_closes) == (
            0 if failure in {"provider", "setup"} else 1
        )
    finally:
        for proxy in proxies:
            proxy.close()
            assert proxy.accept_finished.wait(5), "the test released its proxy"
        close_client()


@pytest.mark.parametrize("cluster_mode", [False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP3])
def test_closing_an_idle_region_lets_go_of_the_memory_at_once(
    glide_sync_client: GlideClient,
):
    # The fabric closes regions on a thread of its own. Freeing an idle region
    # has to wait for that, so the memory is the caller's again as soon as the
    # free returns: no hold, rather than one that is released a moment later.
    # This calls the FFI directly, because `close` sweeps released holds right
    # away and so would hide a hold that is only briefly outstanding.
    if not GlideClient.rdma_usable():
        pytest.skip("needs libfabric to open a tcp fabric")
    config = type(glide_sync_client._config)(
        addresses=glide_sync_client._config.addresses,
        rdma=RdmaConfiguration(provider=RdmaProvider.Tcp()),
    )
    client = _create_tcp_client(type(glide_sync_client), config)
    try:
        memory = bytearray(REGION_BYTES)
        region = client.register_rdma_region(memory)
        raw, region._region = region._region, None
        # This test frees the region itself, so the region must not free it
        # again when it is collected.
        region._finalizer.detach()
        hold = client._lib.free_rdma_region(raw)
        if hold != client._ffi.NULL:
            client._lib.free_rdma_memory_hold(hold)
        assert hold == client._ffi.NULL, "an idle region's memory is let go at once"
    finally:
        client.close()


@pytest.mark.skipif(
    not os.getenv("GLIDE_RDMA_SERVER"),
    reason="needs GLIDE_RDMA_SERVER=<host>:<port> serving the BLOB.RDMA_* commands",
)
class TestRdmaTransfers:
    """Real transfers, against a server serving the BLOB.RDMA_* commands."""

    SLOT_BYTES = 4096
    SLOTS = 4

    @staticmethod
    def _server() -> NodeAddress:
        host, _, port = os.environ["GLIDE_RDMA_SERVER"].rpartition(":")
        return NodeAddress(host, int(port))

    @pytest.fixture(scope="function")
    def rdma_client(self):
        host, _, port = os.environ["GLIDE_RDMA_SERVER"].rpartition(":")
        named = os.getenv("GLIDE_RDMA_PROVIDER", "tcp")
        provider = (
            RdmaProvider.EfaDirect() if named == "efa-direct" else RdmaProvider.Tcp()
        )
        client = GlideClient.create(
            GlideClientConfiguration(
                addresses=[NodeAddress(host, int(port))],
                rdma=RdmaConfiguration(provider=provider),
            )
        )
        yield client
        client.close()

    def test_a_value_round_trips_through_the_fabric(self, rdma_client):
        value = bytes(index % 251 for index in range(self.SLOT_BYTES))

        with rdma_client.register_rdma_region(bytearray(self.SLOT_BYTES)) as source:
            window = source.window(0, len(value))
            window.memoryview()[:] = value
            assert rdma_client.rdma_set(b"glide-py-rdma-roundtrip", window) is None

        # A separate, scrubbed region, so untouched memory cannot pass as a
        # successful read.
        with rdma_client.register_rdma_region(
            bytearray(b"\xaa" * self.SLOT_BYTES)
        ) as destination:
            receipt = rdma_client.rdma_get(
                b"glide-py-rdma-roundtrip", destination.window()
            )
            assert receipt is not None
            assert receipt.bytes_written == len(value)
            assert bytes(destination.memoryview()[: receipt.bytes_written]) == value
            assert receipt.checksum == GlideClient.rdma_checksum(value)

    def _read_back(self, client, key: bytes, length: int):
        """`key` read over RDMA, or None if it is missing."""
        with client.register_rdma_region(bytearray(length)) as destination:
            receipt = client.rdma_get(key, destination.window())
            if receipt is None:
                return None
            return bytes(destination.memoryview()[: receipt.bytes_written])

    @pytest.mark.parametrize(
        "checksum",
        [
            RdmaSetChecksum.Skip(),
            RdmaSetChecksum.Compute(),
            "known",
        ],
    )
    def test_every_checksum_choice_stores_the_value(self, rdma_client, checksum):
        value = bytes((index * 7) % 251 for index in range(self.SLOT_BYTES))
        if checksum == "known":
            checksum = RdmaSetChecksum.Known(GlideClient.rdma_checksum(value))
        key = f"glide-py-rdma-crc-{type(checksum).__name__}".encode()

        with rdma_client.register_rdma_region(bytearray(value)) as source:
            rdma_client.rdma_set(key, source.window(), checksum=checksum)

        assert self._read_back(rdma_client, key, self.SLOT_BYTES) == value
        rdma_client.delete([key])

    def test_a_wrong_checksum_is_refused_and_stores_nothing(self, rdma_client):
        # The server compares the checksum with what it read and refuses the
        # write. A refusal is a reply, so the region stays usable.
        value = bytes(index % 251 for index in range(self.SLOT_BYTES))
        wrong = GlideClient.rdma_checksum(value) ^ 1
        key = b"glide-py-rdma-crc-mismatch"
        rdma_client.delete([key])

        with rdma_client.register_rdma_region(bytearray(value)) as source:
            with pytest.raises(RdmaError, match="CRC mismatch"):
                rdma_client.rdma_set(
                    key, source.window(), checksum=RdmaSetChecksum.Known(wrong)
                )
            assert self._read_back(rdma_client, key, self.SLOT_BYTES) is None

            rdma_client.rdma_set(
                key, source.window(), checksum=RdmaSetChecksum.Compute()
            )

        assert self._read_back(rdma_client, key, self.SLOT_BYTES) == value
        rdma_client.delete([key])

    def test_a_missing_key_transfers_nothing(self, rdma_client):
        with rdma_client.register_rdma_region(bytearray(self.SLOT_BYTES)) as region:
            assert (
                rdma_client.rdma_get(b"glide-py-rdma-absent", region.window()) is None
            )

    def test_windows_of_one_region_round_trip_independently(self, rdma_client):
        # The case one large registration exists for: many values in one region,
        # each transfer naming its own window. Reading each back into a
        # different slot means ignoring either offset fails the comparison.
        total = self.SLOT_BYTES * self.SLOTS
        with rdma_client.register_rdma_region(bytearray(total)) as source:
            for slot in range(self.SLOTS):
                window = source.window(slot * self.SLOT_BYTES, self.SLOT_BYTES)
                window.memoryview()[:] = bytes([slot + 1]) * self.SLOT_BYTES
                rdma_client.rdma_set(f"glide-py-rdma-window-{slot}".encode(), window)

        with rdma_client.register_rdma_region(
            bytearray(b"\xaa" * total)
        ) as destination:
            for slot in range(self.SLOTS):
                landing = (self.SLOTS - 1 - slot) * self.SLOT_BYTES
                window = destination.window(landing, self.SLOT_BYTES)
                receipt = rdma_client.rdma_get(
                    f"glide-py-rdma-window-{slot}".encode(), window
                )
                assert receipt is not None
                assert receipt.bytes_written == self.SLOT_BYTES
                assert (
                    bytes(window.memoryview()) == bytes([slot + 1]) * self.SLOT_BYTES
                ), f"slot {slot} must land at offset {landing} and nowhere else"

    def test_closing_the_client_cancels_a_transfer_the_server_never_answers(
        self, rdma_client
    ):
        # CLIENT PAUSE holds every command without answering it, which is a
        # server that never replies. Only the close can end the transfer with
        # ClosingError: had the pause ended it, the server's reply would have
        # come back instead. The pause is left to lapse rather than lifted,
        # because the server holds CLIENT UNPAUSE too. The pausing client is
        # made before the pause, since connecting sends commands too.
        pauser = GlideClient.create(
            GlideClientConfiguration(addresses=[self._server()])
        )
        region = rdma_client.register_rdma_region(bytearray(self.SLOT_BYTES))
        # Open the session first, so the transfer below is held at BLOB.RDMA_GET itself.
        rdma_client.rdma_get(b"glide-py-rdma-cancel", region.window())
        outcome: dict = {}

        def transfer():
            try:
                outcome["returned"] = rdma_client.rdma_get(
                    b"glide-py-rdma-cancel", region.window()
                )
            except Exception as error:  # noqa: BLE001 - recorded for the assert
                outcome["raised"] = error

        pause_seconds = 5.0
        paused_at = time.monotonic()
        pauser.custom_command(
            ["CLIENT", "PAUSE", str(int(pause_seconds * 1000)), "ALL"]
        )
        try:
            thread = threading.Thread(target=transfer)
            thread.start()
            # Give the transfer time to reach the server, so it is the held
            # command that is cancelled. A close that came first would still
            # cancel it.
            thread.join(0.5)

            rdma_client.close()
            # The transfer is still inside the FFI, so the native client is
            # left for it to free: freeing it now would free it under the call.
            if thread.is_alive():
                assert rdma_client._deferred_core_client != rdma_client._ffi.NULL
                # It can still call its callbacks, so they are kept too.
                assert rdma_client._deferred_callback_refs != ()

            thread.join(30)
            assert not thread.is_alive(), "closing the client ends the wait"
            assert rdma_client._deferred_core_client == rdma_client._ffi.NULL
            assert rdma_client._deferred_callback_refs == ()
            assert rdma_client._rdma_calls == 0
        finally:
            # Let the pause lapse, so the tests after this one can connect.
            time.sleep(max(0.0, pause_seconds + 0.2 - (time.monotonic() - paused_at)))
            pauser.close()
        assert isinstance(outcome.get("raised"), ClosingError), outcome
        # The transfer ended without the server's reply, so it closed the region.
        assert region.closed is True
        region.close()
