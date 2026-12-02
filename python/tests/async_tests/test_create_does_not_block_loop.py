# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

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

HEARTBEAT_INTERVAL_S = 0.005
# Well under the connection timeout, which a blocking create stalls the loop for.
MAX_ALLOWED_LOOP_GAP_S = 0.15
CONNECTION_TIMEOUT_MS = 300


def _silent_tls_listener() -> socket.socket:
    """A listener nobody reads, so a TLS connect stalls for connection_timeout."""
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
    """Return the longest gap between heartbeat ticks while ``run_attempt`` runs."""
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
        while len(gaps) < 3:
            await anyio.sleep(HEARTBEAT_INTERVAL_S)
        await run_attempt()
        # On trio, cancelling now would drop the gap that spans the attempt.
        ticks = len(gaps)
        while len(gaps) == ticks:
            await anyio.sleep(0)
        tg.cancel_scope.cancel()
    return max(gaps, default=0.0)


async def _heartbeat_stays_free_during(attempt) -> None:
    durations: List[float] = []

    async def wrapped_attempt():
        started = time.perf_counter()
        try:
            await attempt()
        finally:
            durations.append(time.perf_counter() - started)

    max_gap = await _measure_max_loop_gap(wrapped_attempt)
    assert durations, "attempt never ran"
    assert (
        durations[0] >= CONNECTION_TIMEOUT_MS / 1000 * 0.8
    ), f"create failed after {durations[0] * 1000:.0f} ms, before its connection timeout"
    assert (
        max_gap < MAX_ALLOWED_LOOP_GAP_S
    ), f"event loop stalled for {max_gap * 1000:.0f} ms during create()"


class TestCreateDoesNotBlockEventLoop:
    async def test_create_does_not_block_loop_for_connection_duration(self):
        listener = _silent_tls_listener()
        port = listener.getsockname()[1]
        try:
            config = _slow_connect_config(port)

            async def attempt():
                try:
                    client = await GlideClient.create(config)
                except (GlideClosingError, GlideConnectionError):
                    pass
                else:
                    await client.close()

            await _heartbeat_stays_free_during(attempt)
        finally:
            listener.close()


def _parse_resp_commands(buffer: bytes) -> Tuple[List[bytes], int]:
    """Return the name of each complete RESP command in ``buffer`` and the bytes used."""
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
            if len(buffer) < arg_end + 2 or buffer[arg_end : arg_end + 2] != b"\r\n":
                return names, start
            args.append(buffer[arg_start:arg_end])
            i = arg_end + 2
        names.append(args[0].upper() if args else b"")
    return names, i


def _fake_resp3_server(
    conn: socket.socket, received: threading.Event, release: threading.Event
) -> bool:
    """Hold the first reply until ``release``, then answer every command.

    Return True if the client closes the connection after the release."""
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
                conn.settimeout(5)
            for name in names:
                if name == b"INFO":
                    # Topology discovery needs a primary.
                    conn.sendall(info_reply)
                else:
                    conn.sendall(b"+OK\r\n")
            buf = buf[consumed:]
    finally:
        conn.close()


class TestCancelledCreateDoesNotLeakConnection:
    async def test_cancelled_create_closes_the_connection_it_created(self):
        """The server answers only after the create is cancelled, so the worker
        connects after the caller left; that connection must still be closed."""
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
                    # Long enough that only the cancel ends the create.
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
                scope.cancel()
                with anyio.fail_after(5):
                    await cancelled.wait()
                release.set()
                await wait_for(
                    _server_done, "fake server thread never finished", timeout=15
                )

            assert (
                server_result and server_result[0]
            ), "the cancelled create() leaked its connection: the server saw no EOF"
        finally:
            listener.close()


class TestCreateRegistersItsIdBeforeOffload:
    @pytest.mark.parametrize("provider", [False, True], ids=["direct", "provider"])
    async def test_create_routes_its_id_while_connecting_and_rolls_back(self, provider):
        """While native creation runs, the id routes to a client that knows its
        loop; a failed create removes the id."""
        before = set(_client_registry.keys())
        seen: List[dict] = []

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

    def test_fork_reset_keeps_ids_registered_in_this_process(self, monkeypatch):
        """A forked child's pipe reset keeps the entries of its own creates."""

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
