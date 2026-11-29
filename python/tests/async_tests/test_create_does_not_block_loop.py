# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""Regression tests for issue #7773.

``GlideClient.create()`` used to run the blocking CFFI ``create_client`` call
on the event-loop thread, stalling every coroutine in the process for the
entire connection attempt. These tests pin the offloaded behavior: while a
create attempt is in flight, a heartbeat coroutine on the same event loop
must keep running; a create cancelled mid-flight must not leak the live
connection its worker created; and the client id must be registered for
shared-pipe routing before the offload, with rollback on failure.
"""

import socket
import sys
import threading
import time
from typing import Awaitable, Callable, List, Tuple

import anyio
import pytest
from glide.glide_client import (
    GlideClient,
    _FRAME_STRUCT,
    _PUBSUB_SENTINEL,
    _client_registry,
    _on_async_pipe_readable,
)
from glide_shared.config import (
    AdvancedGlideClientConfiguration,
    GlideClientConfiguration,
    NodeAddress,
    ProtocolVersion,
    TlsAdvancedConfiguration,
)
from glide_shared.exceptions import ClosingError as GlideClosingError
from glide_shared.exceptions import ConnectionError as GlideConnectionError

from tests.utils.utils import wait_for

pytestmark = pytest.mark.anyio

# Heartbeat cadence: small enough that a 300 ms loop stall produces a gap far
# above it, large enough that CI jitter does not produce false positives.
HEARTBEAT_INTERVAL_S = 0.005
# The unfixed code blocks the loop for the full connection timeout; the fixed
# code only competes with the worker thread for the GIL. Anything below half
# the connection timeout distinguishes the two with a wide margin.
MAX_ALLOWED_LOOP_GAP_S = 0.15
CONNECTION_TIMEOUT_MS = 300


def _silent_tls_listener() -> socket.socket:
    """A TCP listener that accepts nothing and answers nothing.

    The kernel completes the TCP handshake (the SYN lands in the listen
    backlog), so the client reaches its TLS handshake, which never completes
    because nobody reads the ClientHello. The connect therefore stalls for the
    full ``connection_timeout`` — deterministically, with no server involved.
    """
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    return listener


def _slow_connect_config(port: int) -> GlideClientConfiguration:
    return GlideClientConfiguration(
        addresses=[NodeAddress("127.0.0.1", port)],
        use_tls=True,
        protocol=ProtocolVersion.RESP3,
        advanced_config=AdvancedGlideClientConfiguration(
            connection_timeout=CONNECTION_TIMEOUT_MS,
            tls_config=TlsAdvancedConfiguration(use_insecure_tls=True),
        ),
    )


def _refused_port_config() -> GlideClientConfiguration:
    """Config pointing at a port the OS refuses immediately (no listener)."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as socket_holder:
        socket_holder.bind(("127.0.0.1", 0))
        refused_port = socket_holder.getsockname()[1]
    return GlideClientConfiguration(
        addresses=[NodeAddress("127.0.0.1", refused_port)],
        protocol=ProtocolVersion.RESP3,
        advanced_config=AdvancedGlideClientConfiguration(
            connection_timeout=CONNECTION_TIMEOUT_MS
        ),
    )


async def _measure_max_loop_gap(
    run_attempt: Callable[[], Awaitable[None]],
) -> float:
    """Run a heartbeat alongside ``run_attempt``; return the max loop gap.

    The heartbeat runs in an anyio task group, so it gets a defined cleanup
    path (cancel scope) if the attempt raises. It ticks every
    ``HEARTBEAT_INTERVAL_S`` before the attempt starts, so the blockage shows
    up as one gap between consecutive ticks roughly as long as the stall.
    """
    gaps: List[float] = []
    last = time.perf_counter()

    async def heartbeat() -> None:
        nonlocal last
        while True:
            await anyio.sleep(HEARTBEAT_INTERVAL_S)
            now = time.perf_counter()
            gaps.append(now - last)
            last = now

    async with anyio.create_task_group() as tg:
        tg.start_soon(heartbeat)
        # Let the heartbeat establish its cadence before the attempt starts.
        await anyio.sleep(0.02)
        await run_attempt()
        tg.cancel_scope.cancel()
    return max(gaps, default=0.0)


async def _heartbeat_stays_free_during(attempt) -> None:
    """Assert the loop gap stays small while ``attempt`` is in flight and
    that the attempt lasts long enough to be a real connection attempt."""
    durations: List[float] = []

    async def wrapped_attempt():
        started = time.perf_counter()
        try:
            await attempt()
        finally:
            durations.append(time.perf_counter() - started)

    max_gap = await _measure_max_loop_gap(wrapped_attempt)
    assert durations, "attempt never ran"
    assert durations[0] >= CONNECTION_TIMEOUT_MS / 1000 * 0.8, (
        f"create attempt finished in {durations[0] * 1000:.0f} ms, expected it "
        f"to stay in flight for ~{CONNECTION_TIMEOUT_MS} ms; an immediate "
        "failure cannot distinguish a blocking implementation from a free loop"
    )
    assert max_gap < MAX_ALLOWED_LOOP_GAP_S, (
        f"Event loop stalled for {max_gap * 1000:.0f} ms during "
        f"GlideClient.create() (allowed < {MAX_ALLOWED_LOOP_GAP_S * 1000:.0f} ms); "
        "the blocking create_client call is not off the loop thread"
    )


class TestCreateDoesNotBlockEventLoop:
    async def test_create_does_not_block_loop_for_connection_duration(self):
        listener = _silent_tls_listener()
        port = listener.getsockname()[1]
        try:
            config = _slow_connect_config(port)

            async def attempt():
                try:
                    # Narrow catch: only the expected connection-timeout
                    # failures are suppressed; TLS ConfigurationError and
                    # other unexpected failures propagate and fail the test.
                    client = await GlideClient.create(config)
                except (GlideClosingError, GlideConnectionError):
                    # Expected: the connect fails once the connection timeout
                    # fires. What matters is that the loop stayed free while
                    # the attempt was in flight.
                    pass
                else:
                    # Should not happen against the silent listener, but make
                    # the test robust if it ever does.
                    await client.close()

            await _heartbeat_stays_free_during(attempt)
        finally:
            listener.close()


def _parse_resp_commands(buffer: bytes) -> Tuple[List[bytes], int]:
    """Parse complete RESP command arrays from the start of ``buffer``.

    Returns the first word of each complete command and the bytes consumed.
    An empty list means no complete command is buffered yet.
    """
    i = 0
    names: List[bytes] = []
    while i < len(buffer):
        start = i
        if buffer[i : i + 1] != b"*":
            return names, start
        eol = buffer.find(b"\r\n", i)
        if eol == -1:
            return names, start
        try:
            nargs = int(buffer[i + 1 : eol])
        except ValueError:
            return names, start
        i = eol + 2
        args: List[bytes] = []
        for _ in range(nargs):
            if i >= len(buffer) or buffer[i : i + 1] != b"$":
                return names, start
            eol = buffer.find(b"\r\n", i)
            if eol == -1:
                return names, start
            try:
                blen = int(buffer[i + 1 : eol])
            except ValueError:
                return names, start
            arg_start = eol + 2
            arg_end = arg_start + blen
            # Require the full payload AND its trailing CRLF before advancing
            # the consumed offset; if either is incomplete, return the
            # command's original start offset.
            if len(buffer) < arg_end + 2 or buffer[arg_end : arg_end + 2] != b"\r\n":
                return names, start
            args.append(buffer[arg_start:arg_end])
            i = arg_end + 2
        names.append(args[0].upper() if args else b"")
    return names, i


def _fake_resp3_server(conn: socket.socket, release: threading.Event) -> bool:
    """Serve one stalled-then-completed RESP3 handshake.

    Phase 1: read the client's HELLO and hold the reply, so the
    ``create_client`` call blocks on the socket with no reply in flight.
    Phase 2: once ``release`` is set (after the awaiting task was cancelled),
    complete the handshake — HELLO, the CLIENT SETINFO pipeline, and the
    INFO REPLICATION the topology discovery runs — so the worker thread
    finishes ``create_client`` with a live connection, then drain commands
    until the client closes the connection.

    Returns True when the accepted socket saw EOF after the handshake
    completed (the client closed the connection it created), False otherwise.
    """
    info_reply = b"$13\r\n" + b"role:master\r\n" + b"\r\n"
    try:
        conn.settimeout(10)
        buf = b""
        released = False
        while True:
            try:
                chunk = conn.recv(4096)
            except socket.timeout:
                return False
            if chunk == b"":
                # EOF: the client closed the connection.
                return released
            buf += chunk
            names, consumed = _parse_resp_commands(buf)
            if not names:
                continue
            if not released:
                if not release.wait(10):
                    return False
                released = True
                # The connection is established; from here the client must
                # close it. Bound how long we wait for the EOF.
                conn.settimeout(5)
            for name in names:
                if name == b"INFO":
                    # glide-core's topology discovery requires a primary role.
                    conn.sendall(info_reply)
                else:
                    conn.sendall(b"+OK\r\n")
            buf = buf[consumed:]
    finally:
        conn.close()


class TestCancelledCreateDoesNotLeakConnection:
    async def test_cancelled_create_closes_the_connection_it_created(self):
        """A create cancelled mid-flight must not leak the live connection
        its worker thread created.

        The fake server holds the HELLO reply, the create is cancelled while
        the worker is blocked on it, and only then does the server complete
        the handshake — so ``create_client`` finishes with a live connection
        after the awaiter was abandoned. The client teardown must close that
        connection: the accepted socket must see EOF within the grace period.
        """
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]
        try:
            config = GlideClientConfiguration(
                addresses=[NodeAddress("127.0.0.1", port)],
                protocol=ProtocolVersion.RESP3,
                advanced_config=AdvancedGlideClientConfiguration(
                    # Generous: the test cancels the create long before this
                    # fires, so the cancellation — not a timeout — drives it.
                    connection_timeout=10_000,
                ),
            )

            release = threading.Event()
            accepted = threading.Event()
            server_result: List[bool] = []

            def _serve() -> None:
                try:
                    conn, _ = listener.accept()
                except OSError:
                    server_result.append(False)
                    return
                accepted.set()
                server_result.append(_fake_resp3_server(conn, release))

            server_thread = threading.Thread(target=_serve, daemon=True)
            server_thread.start()

            async def _run_create() -> None:
                # Backend-neutral cancellation: anyio's task cancellation
                # reaches the offloaded create exactly like a native
                # asyncio.wait_for / trio fail_after would.
                with anyio.move_on_after(0.2) as scope:
                    await GlideClient.create(config)
                    raise AssertionError("create completed before cancellation")
                assert scope.cancelled_caught

            # The kernel backlog completes the TCP handshake even before the
            # server calls accept(), so the client reaches HELLO either way.
            async def _accepted() -> bool:
                return accepted.is_set()

            async def _server_done() -> bool:
                return not server_thread.is_alive()

            async with anyio.create_task_group() as tg:
                tg.start_soon(_run_create)
                await wait_for(
                    _accepted, "fake server never accepted the connection", timeout=5
                )
                # The worker is now blocked on the HELLO reply; the 0.2 s
                # cancel window elapses before the server completes anything.
                await anyio.sleep(0.4)
                # Let the worker finish the handshake it is still in flight in.
                release.set()
                await wait_for(
                    _server_done, "fake server thread never finished", timeout=15
                )

            assert server_result and server_result[0], (
                "the connection created by the cancelled create() was never "
                "closed: the accepted socket did not see EOF — a live server "
                "connection leaked"
            )
        finally:
            listener.close()


class _StubClient:
    """Minimal client surface for shared-pipe routing tests.

    Only the attributes the frame handlers touch — no native client, no
    loop: delivery falls through to inline handling and appends the message
    to ``_pending_push_notifications``.
    """

    def __init__(self):
        self._is_closed = False
        self._loop = None
        self._trio_token = None
        self._pubsub_lock = threading.Lock()
        self._pending_push_notifications = []

        class _Config:
            @staticmethod
            def _get_pubsub_callback_and_context():
                return (None, None)

        self.config = _Config()


def _inline_pubsub_message_payload(message: bytes, channel: bytes) -> bytes:
    """Encode an inline PubSub Message frame payload.

    Format: kind(4) msg_len(4) msg(...) ch_len(4) ch(...) pat_len(4) pat(...
    — see ``glide_shared.ffi_helpers.parse_inline_pubsub``. kind 3 = Message.
    """
    return (
        (3).to_bytes(4, sys.byteorder, signed=True)
        + len(message).to_bytes(4, sys.byteorder)
        + message
        + len(channel).to_bytes(4, sys.byteorder)
        + channel
        + (0).to_bytes(4, sys.byteorder)
    )


class TestCreationRegistersRoutingBeforeOffload:
    """The client id must route on the shared pipe before _setup_pipe runs.

    Once native creation completes, startup frames for the id can reach the
    pipe reader while a sibling client owns it; an id the reader does not
    know gets its frames freed as orphaned. The fix registers the id before
    the offload and rolls back on failure.
    """

    ROUTING_TEST_ID = 0x7C1D7E57

    def test_startup_frame_for_registered_id_reaches_its_client(self):
        """A PubSub frame for an id registered before _setup_pipe is
        delivered to that client instead of being freed as orphaned."""
        import os

        module = sys.modules["glide.glide_client"]
        original_read_fd = module._async_pipe_read_fd
        original_write_fd = module._async_pipe_write_fd
        original_remainder = module._pipe_remainder

        stub = _StubClient()

        read_fd, write_fd = -1, -1
        try:
            read_fd, write_fd = os.pipe()
            os.set_blocking(read_fd, False)
            module._async_pipe_read_fd = read_fd
            module._async_pipe_write_fd = write_fd
            module._pipe_remainder = b""

            _client_registry[self.ROUTING_TEST_ID] = stub
            payload = _inline_pubsub_message_payload(b"msg", b"chan")
            frame = (
                _FRAME_STRUCT.pack(
                    self.ROUTING_TEST_ID, _PUBSUB_SENTINEL, len(payload), 0
                )
                + payload
            )
            os.write(write_fd, frame)
            assert _on_async_pipe_readable(), "pipe reader consumed no frame"
            assert len(stub._pending_push_notifications) == 1, (
                "startup PubSub frame for the early-registered id was not "
                "routed to its client — it would be freed as orphaned"
            )
            delivered = stub._pending_push_notifications[0]
            assert delivered.message == b"msg"
            assert delivered.channel == b"chan"
        finally:
            _client_registry.pop(self.ROUTING_TEST_ID, None)
            module._async_pipe_read_fd = original_read_fd
            module._async_pipe_write_fd = original_write_fd
            module._pipe_remainder = original_remainder
            for fd in (read_fd, write_fd):
                if fd >= 0:
                    try:
                        os.close(fd)
                    except OSError:
                        pass

    def test_failed_direct_create_rolls_back_its_registry_entry(self):
        """A failed create must not leave a _client_registry entry behind.

        Direct (credential-less) path — the provider-backed path shares the
        same two-line registration/rollback in create(); local coverage of it
        needs an IAM credential flow, which the CI integration tests run.
        """
        import anyio as _anyio

        import glide.glide_client as module

        keys_before = set(module._client_registry.keys())
        config = _refused_port_config()

        def attempt():
            with pytest.raises((GlideClosingError, GlideConnectionError)):
                _anyio.run(GlideClient.create, config)

        attempt()
        assert set(module._client_registry.keys()) == keys_before, (
            "a failed create left its client id registered on the shared "
            "pipe — startup frames would route to a dead client object"
        )
