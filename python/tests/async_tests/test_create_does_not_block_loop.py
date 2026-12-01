# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""Regression tests for issue #7773.

``GlideClient.create()`` used to run the blocking CFFI ``create_client`` call
on the event-loop thread, stalling every coroutine in the process for the
entire connection attempt. These tests pin the offloaded behavior: while a
create attempt is in flight, a heartbeat coroutine on the same event loop
must keep running; a create cancelled mid-flight must not leak the live
connection its worker created; and the client id must be registered for
shared-pipe routing before the offload, with rollback on failure, and stay
registered when a forked child resets its inherited pipe.
"""

import os
import socket
import threading
import time
import weakref
from typing import Awaitable, Callable, List, Tuple

import anyio
import pytest
from glide import glide_client
from glide.glide_client import GlideClient, _client_registry
from glide_shared.config import (
    AdvancedGlideClientConfiguration,
    AwsCredentials,
    GlideClientConfiguration,
    IamAuthConfig,
    NodeAddress,
    ProtocolVersion,
    ServerCredentials,
    ServiceType,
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


def _refused_port() -> int:
    """A local port with no listener, so connects are refused."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as socket_holder:
        socket_holder.bind(("127.0.0.1", 0))
        return socket_holder.getsockname()[1]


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
        while len(gaps) < 3:
            await anyio.sleep(HEARTBEAT_INTERVAL_S)
        await run_attempt()
        # Wait for one more tick: on trio the cancel would otherwise land
        # before the heartbeat records the gap that spans the attempt.
        ticks = len(gaps)
        while len(gaps) == ticks:
            await anyio.sleep(0)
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


def _fake_resp3_server(
    conn: socket.socket, received: threading.Event, release: threading.Event
) -> bool:
    """Serve one stalled-then-completed RESP3 handshake.

    Phase 1: read the client's HELLO, set ``received`` and hold the reply, so
    the ``create_client`` call blocks on the socket with no reply in flight.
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
                received.set()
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

            received = threading.Event()
            release = threading.Event()
            server_result: List[bool] = []

            def _serve() -> None:
                try:
                    conn, _ = listener.accept()
                except OSError:
                    server_result.append(False)
                    return
                server_result.append(_fake_resp3_server(conn, received, release))

            server_thread = threading.Thread(target=_serve, daemon=True)
            server_thread.start()

            scope = anyio.CancelScope()
            cancelled = anyio.Event()

            async def _run_create() -> None:
                # Backend-neutral cancellation: anyio's task cancellation
                # reaches the offloaded create exactly like a native
                # asyncio.wait_for / trio fail_after would.
                with scope:
                    await GlideClient.create(config)
                    raise AssertionError("create completed before cancellation")
                assert scope.cancelled_caught
                cancelled.set()

            async def _received() -> bool:
                return received.is_set()

            async def _server_done() -> bool:
                return not server_thread.is_alive()

            async with anyio.create_task_group() as tg:
                tg.start_soon(_run_create)
                await wait_for(_received, "fake server never got HELLO", timeout=5)
                # The worker is blocked on the HELLO reply. Cancel the create,
                # then release the server, so the worker finishes its
                # handshake after the caller gave up.
                scope.cancel()
                with anyio.fail_after(5):
                    await cancelled.wait()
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


class TestCreateRegistersItsIdBeforeOffload:
    @pytest.mark.parametrize("provider", [False, True], ids=["direct", "provider"])
    async def test_create_routes_its_id_while_connecting_and_rolls_back(self, provider):
        """While native creation runs, the client id must already route on the
        shared pipe and the client must know its event loop, so startup frames
        are neither freed as orphaned nor handled on the pipe reader's thread.
        A failed create must remove the id again."""
        before = set(_client_registry.keys())
        seen: List[dict] = []

        def resolver(host: str, port: int) -> Tuple[str, int]:
            # Runs inside the native create call, before _setup_pipe. Holding
            # the entries keeps the client alive, so a missed rollback shows.
            seen.append({k: v for k, v in _client_registry.items() if k not in before})
            return host, port

        iam = ServerCredentials(
            username="iam-user",
            iam_config=IamAuthConfig(
                "cluster",
                ServiceType.ELASTICACHE,
                "us-east-1",
                credential_provider=lambda: AwsCredentials("access", "secret"),
            ),
        )
        config = GlideClientConfiguration(
            [NodeAddress("127.0.0.1", _refused_port())],
            # IAM refuses plaintext before it connects.
            use_tls=provider,
            credentials=iam if provider else None,
            address_resolver=resolver,
            advanced_config=AdvancedGlideClientConfiguration(
                connection_timeout=CONNECTION_TIMEOUT_MS
            ),
        )
        with pytest.raises((GlideClosingError, GlideConnectionError)):
            await GlideClient.create(config)
        assert seen and len(seen[0]) == 1, "client id was not routable while connecting"
        (client,) = seen[0].values()
        has_loop = client._loop is not None or client._trio_token is not None
        assert has_loop, "a routable client must know its event loop"
        leftover = set(seen[0]) & set(_client_registry.keys())
        assert not leftover, "failed create left its id"

    def test_fork_reset_keeps_ids_registered_in_this_process(self, monkeypatch):
        """In a forked child, the first _setup_pipe resets the inherited pipe
        while other creates may already be registered; it must keep them."""

        class Client:
            def __init__(self, create_pid: int) -> None:
                self._create_pid = create_pid

        read_fd, write_fd = os.pipe()
        parent_pid = os.getpid() + 1
        inherited = Client(parent_pid)
        connecting = Client(os.getpid())
        registry: "weakref.WeakValueDictionary[int, Client]" = (
            weakref.WeakValueDictionary({1: inherited, 2: connecting})
        )
        monkeypatch.setattr(glide_client, "_client_registry", registry)
        monkeypatch.setattr(glide_client, "_async_pipe_read_fd", read_fd)
        monkeypatch.setattr(glide_client, "_async_pipe_write_fd", write_fd)
        monkeypatch.setattr(glide_client, "_async_pipe_init_pid", parent_pid)
        for name in (
            "_async_pipe_registered",
            "_async_pipe_loop",
            "_pipe_remainder",
            "_trio_pipe_token",
        ):
            monkeypatch.setattr(glide_client, name, getattr(glide_client, name))

        glide_client._detect_fork_and_reset()

        assert dict(registry) == {2: connecting}
