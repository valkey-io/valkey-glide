# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import socket
import threading
import time
from typing import Tuple

import anyio
import pytest
from glide import MonitorClient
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

pytestmark = pytest.mark.anyio

HEARTBEAT_INTERVAL_S = 0.005
# Well under the connection timeout, which a blocking create stalls the loop for.
MAX_ALLOWED_LOOP_GAP_S = 0.15
CONNECTION_TIMEOUT_MS = 300


def _refused_port() -> int:
    """A local port with no listener, so connects are refused."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as socket_holder:
        socket_holder.bind(("127.0.0.1", 0))
        return socket_holder.getsockname()[1]


async def test_create_does_not_block_loop_for_connection_duration():
    gaps = []

    async def heartbeat() -> None:
        last = time.perf_counter()
        while True:
            await anyio.sleep(HEARTBEAT_INTERVAL_S)
            now = time.perf_counter()
            gaps.append(now - last)
            last = now

    # Nobody reads the ClientHello, so the connect stalls for connection_timeout.
    with socket.create_server(("127.0.0.1", 0)) as listener:
        config = GlideClientConfiguration(
            addresses=[NodeAddress("127.0.0.1", listener.getsockname()[1])],
            use_tls=True,
            protocol=ProtocolVersion.RESP3,
            advanced_config=AdvancedGlideClientConfiguration(
                connection_timeout=CONNECTION_TIMEOUT_MS,
                tls_config=TlsAdvancedConfiguration(use_insecure_tls=True),
            ),
        )
        async with anyio.create_task_group() as tg:
            tg.start_soon(heartbeat)
            while len(gaps) < 3:
                await anyio.sleep(HEARTBEAT_INTERVAL_S)
            started = time.perf_counter()
            with pytest.raises((GlideClosingError, GlideConnectionError)):
                await GlideClient.create(config)
            duration = time.perf_counter() - started
            # On trio, cancelling now would drop the gap that spans the attempt.
            ticks = len(gaps)
            while len(gaps) == ticks:
                await anyio.sleep(0)
            tg.cancel_scope.cancel()
    assert (
        duration >= CONNECTION_TIMEOUT_MS / 1000 * 0.8
    ), f"create failed after {duration * 1000:.0f} ms, before its connection timeout"
    assert (
        max(gaps) < MAX_ALLOWED_LOOP_GAP_S
    ), f"event loop stalled for {max(gaps) * 1000:.0f} ms during create()"


def _read_command(reader) -> bytes:
    """Read one RESP command and return its name, or b"" at EOF."""
    header = reader.readline()
    if not header:
        return b""
    words = []
    for _ in range(int(header[1:])):
        size = int(reader.readline()[1:])
        words.append(reader.read(size + 2)[:size])
    return words[0].upper()


def _serve_handshake(
    listener: socket.socket, received: threading.Event, release: threading.Event
) -> bool:
    """Hold the first reply until ``release``, then answer every command.

    Return True if the client closes the connection after the release."""
    conn, _ = listener.accept()
    conn.settimeout(10)
    with conn, conn.makefile("rb") as reader:
        while True:
            try:
                name = _read_command(reader)
            except socket.timeout:
                return False
            if not name:
                return release.is_set()
            if not received.is_set():
                received.set()
                if not release.wait(10):
                    return False
                conn.settimeout(5)
            if name == b"INFO":
                # Topology discovery needs a primary.
                conn.sendall(b"$13\r\nrole:master\r\n\r\n")
            else:
                conn.sendall(b"+OK\r\n")


async def test_cancelled_create_closes_the_connection_it_created():
    """The server answers only after the create is cancelled, so the worker
    connects after the caller left; that connection must still be closed."""
    received = threading.Event()
    release = threading.Event()
    closed = []
    scope = anyio.CancelScope()
    cancelled = anyio.Event()

    async def _run_create(config: GlideClientConfiguration) -> None:
        with scope:
            await GlideClient.create(config)
            raise AssertionError("create completed before cancellation")
        assert scope.cancelled_caught
        cancelled.set()

    with socket.create_server(("127.0.0.1", 0)) as listener:
        server = threading.Thread(
            target=lambda: closed.append(_serve_handshake(listener, received, release)),
            daemon=True,
        )
        server.start()
        config = GlideClientConfiguration(
            addresses=[NodeAddress("127.0.0.1", listener.getsockname()[1])],
            protocol=ProtocolVersion.RESP3,
            advanced_config=AdvancedGlideClientConfiguration(
                # Long enough that only the cancel ends the create.
                connection_timeout=10_000,
            ),
        )
        async with anyio.create_task_group() as tg:
            tg.start_soon(_run_create, config)
            got_hello = await anyio.to_thread.run_sync(received.wait, 5)
            assert got_hello, "fake server never got HELLO"
            scope.cancel()
            with anyio.fail_after(5):
                await cancelled.wait()
            release.set()
            await anyio.to_thread.run_sync(server.join, 15)
    assert closed == [
        True
    ], "the cancelled create() leaked its connection: the server saw no EOF"


@pytest.mark.parametrize("provider", [False, True], ids=["direct", "provider"])
async def test_create_routes_its_id_while_connecting_and_rolls_back(provider):
    """While native creation runs, the id routes to a client that knows its
    loop; a failed create removes the id."""
    before = set(_client_registry.keys())
    seen = []

    def resolver(host: str, port: int) -> Tuple[str, int]:
        # Runs inside the native call; holding the client exposes a missed rollback.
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


def _monitor_config(port: int, connection_timeout_ms: int) -> GlideClientConfiguration:
    return GlideClientConfiguration(
        addresses=[NodeAddress("127.0.0.1", port)],
        advanced_config=AdvancedGlideClientConfiguration(
            connection_timeout=connection_timeout_ms
        ),
    )


async def test_monitor_create_times_out_against_silent_server():
    """A server that accepts TCP but never replies must not hang create()."""
    with socket.create_server(("127.0.0.1", 0)) as listener:
        started = time.perf_counter()
        with pytest.raises(RuntimeError, match="timed out"):
            await MonitorClient.create(
                _monitor_config(listener.getsockname()[1], CONNECTION_TIMEOUT_MS)
            )
        duration = time.perf_counter() - started
    assert (
        duration >= CONNECTION_TIMEOUT_MS / 1000 * 0.8
    ), f"create failed after {duration * 1000:.0f} ms, before its connection timeout"
    assert (
        duration < 1.5
    ), f"create() took {duration:.1f} s instead of its 300 ms timeout"


async def test_monitor_create_does_not_block_loop():
    """While the monitor handshake is in flight, other coroutines keep running."""
    gaps = []

    async def heartbeat() -> None:
        last = time.perf_counter()
        while True:
            await anyio.sleep(HEARTBEAT_INTERVAL_S)
            now = time.perf_counter()
            gaps.append(now - last)
            last = now

    received = threading.Event()
    release = threading.Event()
    created = {}
    with socket.create_server(("127.0.0.1", 0)) as listener:
        server = threading.Thread(
            target=lambda: _serve_handshake(listener, received, release), daemon=True
        )
        server.start()
        config = _monitor_config(listener.getsockname()[1], 10_000)

        async def _create() -> None:
            created["monitor"] = await MonitorClient.create(config)

        async with anyio.create_task_group() as tg:
            tg.start_soon(heartbeat)
            tg.start_soon(_create)
            got_hello = await anyio.to_thread.run_sync(received.wait, 5)
            assert got_hello, "fake server never got MONITOR"
            # The handshake is held; the loop must keep ticking while create waits.
            await anyio.sleep(0.3)
            release.set()
            with anyio.fail_after(5):
                while "monitor" not in created:
                    await anyio.sleep(0.01)
            tg.cancel_scope.cancel()
        await created["monitor"].stop()
        server.join(15)
    assert (
        max(gaps) < MAX_ALLOWED_LOOP_GAP_S
    ), f"event loop stalled for {max(gaps) * 1000:.0f} ms during create()"


async def test_cancelled_monitor_create_closes_the_connection_it_created():
    """A create cancelled before the worker finishes must not leak its connection."""
    received = threading.Event()
    release = threading.Event()
    closed = []
    scope = anyio.CancelScope()
    cancelled = anyio.Event()

    async def _run_create(config: GlideClientConfiguration) -> None:
        with scope:
            await MonitorClient.create(config)
            raise AssertionError("create completed before cancellation")
        assert scope.cancelled_caught
        cancelled.set()

    with socket.create_server(("127.0.0.1", 0)) as listener:
        server = threading.Thread(
            target=lambda: closed.append(_serve_handshake(listener, received, release)),
            daemon=True,
        )
        server.start()
        # Long enough that only the cancel ends the create.
        config = _monitor_config(listener.getsockname()[1], 10_000)
        async with anyio.create_task_group() as tg:
            tg.start_soon(_run_create, config)
            got_hello = await anyio.to_thread.run_sync(received.wait, 5)
            assert got_hello, "fake server never got MONITOR"
            scope.cancel()
            with anyio.fail_after(5):
                await cancelled.wait()
            release.set()
            await anyio.to_thread.run_sync(server.join, 15)
    assert closed == [
        True
    ], "the cancelled create() leaked its connection: the server saw no EOF"
