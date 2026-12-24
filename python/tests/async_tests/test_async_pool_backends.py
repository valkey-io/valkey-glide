# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""Pool borrow under every supported async backend.

Runs under the ``anyio_backend`` fixture (asyncio by default; add
``--async-backend=trio`` to include trio), unlike ``test_async_pool.py``,
which is pinned to pytest-asyncio.
"""

import uuid

import anyio
import pytest
from glide import (
    AsyncClientPool,
    GlideClient,
    GlideClientConfiguration,
    GlideClusterClient,
    GlideClusterClientConfiguration,
    PoolConfig,
    SlotKeyRoute,
    SlotType,
)
from glide_shared.exceptions import ClosingError

from tests.utils.utils import (
    get_standalone_address,
    require_cluster_addresses,
    wait_for,
)


def _config(cluster_mode: bool):
    if cluster_mode:
        return GlideClusterClientConfiguration(addresses=require_cluster_addresses())
    return GlideClientConfiguration(addresses=[get_standalone_address()])


async def _connection_id(client, cluster_mode: bool, key: str) -> int:
    """The server-side id of ``client``'s connection to ``key``'s node."""
    if cluster_mode:
        route = SlotKeyRoute(SlotType.PRIMARY, key)
        return await client.custom_command(["CLIENT", "ID"], route=route)
    return await client.custom_command(["CLIENT", "ID"])


def _client_list(observer, cluster_mode: bool, key: str, connection_id: int):
    """Returns a probe for ``connection_id``'s ``CLIENT LIST`` line on ``key``'s node."""

    async def _line() -> str:
        args = ["CLIENT", "LIST", "ID", str(connection_id)]
        if cluster_mode:
            reply = await observer.custom_command(
                args, route=SlotKeyRoute(SlotType.PRIMARY, key)
            )
        else:
            reply = await observer.custom_command(args)
        return reply.decode() if isinstance(reply, bytes) else str(reply)

    return _line


async def _observer(cluster_mode: bool):
    client_class = GlideClusterClient if cluster_mode else GlideClient
    return await client_class.create(_config(cluster_mode))


@pytest.mark.anyio
class TestPoolBorrowBackends:
    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_borrow_waits_for_native_client_creation(self, cluster_mode):
        pool = await AsyncClientPool.create(
            _config(cluster_mode), PoolConfig(max_size=1, min_idle=0)
        )
        try:
            key = f"{{pool-backends}}-{uuid.uuid4().hex[:8]}"
            with anyio.fail_after(10):
                async with pool.borrow() as client:
                    await client.set(key, "value")
                    assert await client.get(key) == b"value"
                    await client.delete([key])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_borrow_waits_for_release(self, cluster_mode):
        pool = await AsyncClientPool.create(
            _config(cluster_mode), PoolConfig(max_size=1, min_idle=0)
        )
        try:
            replies = []
            failed_attempts = []

            class _CountingLib:
                # cffi lib attributes can't be patched, so wrap the pool's lib.
                def __init__(self, lib):
                    self._lib = lib

                def __getattr__(self, name):
                    return getattr(self._lib, name)

                def glide_pool_try_acquire(self, pool_id):
                    client_id = self._lib.glide_pool_try_acquire(pool_id)
                    if client_id < 0:
                        failed_attempts.append(client_id)
                    return client_id

            pool._lib = _CountingLib(pool._lib)

            async def _second_borrower():
                async with pool.borrow(timeout=5.0) as client:
                    replies.append(await client.ping())

            async def _waiting() -> bool:
                return len(failed_attempts) >= 2

            with anyio.fail_after(10):
                held = await pool.acquire()
                failed_attempts.clear()
                async with anyio.create_task_group() as tg:
                    tg.start_soon(_second_borrower)
                    # Two failed attempts mean it re-checked and is waiting.
                    await wait_for(_waiting, "second borrower never waited")
                    assert replies == []
                    pool.release(held)
            assert replies == [b"PONG"]
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_waiting_acquire_takes_a_release_at_once(self, cluster_mode):
        """A release wakes an acquire waiting on an exhausted pool; it does not
        wait out a polling back-off."""
        pool = await AsyncClientPool.create(
            _config(cluster_mode), PoolConfig(max_size=1, min_idle=1)
        )
        try:
            leases = []

            async def _acquire():
                leases.append(await pool.acquire(timeout=10))

            with anyio.fail_after(10):
                held = await pool.acquire()
                async with anyio.create_task_group() as tg:
                    tg.start_soon(_acquire)
                    while not pool._waiters:  # until the acquire waits
                        await anyio.sleep(0)

                    pool.release(held)
                    # A few scheduler turns, far less than the back-off's 5 ms.
                    for _ in range(10):
                        if leases:
                            break
                        await anyio.sleep(0)
                    assert leases, "the waiting acquire did not wake on the release"
            pool.release(leases[0])
        finally:
            pool.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    async def test_release_with_blocking_command_does_not_take_later_data(
        self, cluster_mode
    ):
        """A borrow that ends while its BLPOP waits closes the connection, so the
        abandoned BLPOP can't take data pushed for the next borrower."""
        pool = await AsyncClientPool.create(
            _config(cluster_mode), PoolConfig(max_size=1, min_idle=0)
        )
        observer = await _observer(cluster_mode)
        key = f"{{pool-backends}}-jobs-{uuid.uuid4().hex[:8]}"
        abandoned = []

        async def _abandoned_blpop(client):
            try:
                await client.blpop([key], 0)
            except ClosingError as e:
                abandoned.append(e)

        async def _blocked(line) -> bool:
            return "cmd=blpop " in await line()

        try:
            with anyio.fail_after(20):
                async with anyio.create_task_group() as tg:
                    async with pool.borrow() as client:
                        first = _client_list(
                            observer,
                            cluster_mode,
                            key,
                            await _connection_id(client, cluster_mode, key),
                        )
                        tg.start_soon(_abandoned_blpop, client)
                        await wait_for(lambda: _blocked(first), "BLPOP never blocked")

                    async with pool.borrow() as client:
                        second = _client_list(
                            observer,
                            cluster_mode,
                            key,
                            await _connection_id(client, cluster_mode, key),
                        )
                        replies = []

                        async def _second_blpop():
                            replies.append(await client.blpop([key], 5))

                        tg.start_soon(_second_blpop)
                        await wait_for(
                            lambda: _blocked(second), "second BLPOP never blocked"
                        )
                        await observer.lpush(key, ["job-1"])
                        await wait_for(
                            lambda: _replied(replies), "second BLPOP never returned"
                        )
            assert replies == [[key.encode(), b"job-1"]]
            assert len(abandoned) == 1
        finally:
            await observer.delete([key])
            await observer.close()
            pool.close()

    async def test_cancelled_borrow_does_not_leave_blocking_command(self):
        """A BLPOP cancelled by a timeout scope inside a borrow leaves no waiter on
        the server once the borrow ends."""
        pool = await AsyncClientPool.create(
            _config(False), PoolConfig(max_size=1, min_idle=0)
        )
        observer = await _observer(False)
        key = f"pool-backends-cancelled-{uuid.uuid4().hex[:8]}"
        try:
            with anyio.fail_after(20):
                async with pool.borrow() as client:
                    line = _client_list(
                        observer, False, key, await _connection_id(client, False, key)
                    )
                    with anyio.move_on_after(0.5):
                        await client.blpop([key], 0)

                async def _gone() -> bool:
                    return await line() == ""

                await wait_for(_gone, "the cancelled borrow's connection is still open")
                await observer.lpush(key, ["later"])
                assert await observer.llen(key) == 1
        finally:
            await observer.delete([key])
            await observer.close()
            pool.close()


async def _replied(replies) -> bool:
    return bool(replies)


@pytest.mark.parametrize("backend", ["asyncio", "trio"])
@pytest.mark.parametrize("borrow_in_first_run", [False, True])
def test_borrow_in_later_event_loop_run(request, backend, borrow_in_first_run):
    # A pipe reader dies with its event-loop run, so a pooled client borrowed in
    # a later run, new or cached from an earlier borrow, must register a new one.
    if backend not in request.config.async_backends:
        pytest.skip(f"{backend} is excluded")
    pools = []

    async def _borrow():
        with anyio.fail_after(5):
            async with pools[0].borrow() as client:
                return await client.ping()

    async def _create():
        pools.append(
            await AsyncClientPool.create(
                _config(False), PoolConfig(max_size=1, min_idle=0)
            )
        )
        if borrow_in_first_run:
            assert await _borrow() == b"PONG"

    anyio.run(_create, backend=backend)
    try:
        assert anyio.run(_borrow, backend=backend) == b"PONG"
    finally:
        pools[0].close()
