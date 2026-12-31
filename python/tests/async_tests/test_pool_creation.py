# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""A slow but healthy handshake must not turn acquire polls into extra clients."""

from contextlib import asynccontextmanager

import anyio
import pytest
from anyio.abc import SocketAttribute
from glide import AsyncClientPool, PoolConfig
from glide_shared.config import (
    AdvancedGlideClientConfiguration,
    GlideClientConfiguration,
    NodeAddress,
    TlsAdvancedConfiguration,
)
from glide_sync import ClientPool
from glide_sync import PoolConfig as SyncPoolConfig

from tests.utils.utils import get_ca_certificate, get_standalone_address, wait_for

pytestmark = [pytest.mark.anyio, pytest.mark.requires_tcp]


async def _pipe(source, destination):
    async for data in source:
        await destination.send(data)


@asynccontextmanager
async def _slow_pool(request, blocking, min_idle=0):
    """Count sockets at the proxy and hold every handshake until the test lets it go."""
    target = get_standalone_address()
    tls = request.config.getoption("--tls")
    listener = await anyio.create_tcp_listener(local_host="127.0.0.1")
    port = listener.extra(SocketAttribute.local_port)
    accepted = []
    resume = anyio.Event()

    async def proxy(client):
        async with client:
            accepted.append(client.extra(SocketAttribute.remote_port))
            await resume.wait()
            async with await anyio.connect_tcp(target.host, target.port) as server:
                async with anyio.create_task_group() as pipes:
                    pipes.start_soon(_pipe, client, server)
                    await _pipe(server, client)

    config = GlideClientConfiguration(
        [NodeAddress("127.0.0.1", port)],
        use_tls=tls,
        advanced_config=AdvancedGlideClientConfiguration(
            connection_timeout=10_000,
            tls_config=(
                TlsAdvancedConfiguration(root_pem_cacerts=get_ca_certificate())
                if tls
                else None
            ),
        ),
    )
    async with listener, anyio.create_task_group() as tasks:
        tasks.start_soon(listener.serve, proxy)
        # Direct constructors skip the separate connectivity probe in create().
        if blocking:
            pool = ClientPool(config, SyncPoolConfig(max_size=10, min_idle=min_idle))
        else:
            pool = AsyncClientPool(config, PoolConfig(max_size=10, min_idle=min_idle))
        try:
            yield pool, accepted, resume
        finally:
            tasks.cancel_scope.cancel()
            pool.close()


async def _acquire(pool):
    if isinstance(pool, ClientPool):
        return await anyio.to_thread.run_sync(pool.acquire, 8)
    return await pool.acquire(timeout=8)


async def _assert_settled(pool, accepted, expected):
    async def settled():
        counts = pool.metrics()
        return counts["total"] == counts["idle"] + counts["active"]

    await wait_for(settled, "pool still has pending creates", timeout=5)
    assert len(accepted) == pool.total_count == expected


@pytest.mark.parametrize("blocking", [True, False], ids=["sync", "async"])
@pytest.mark.parametrize("callers,min_idle", [(1, 0), (4, 0), (10, 0), (1, 2)])
async def test_slow_pool_creation(request, blocking, callers, min_idle):
    async with _slow_pool(request, blocking, min_idle) as (pool, accepted, resume):
        leases = []
        expected = max(callers, min_idle)

        async def acquire():
            leases.append(await _acquire(pool))

        async def connected():
            return len(accepted) >= expected

        async with anyio.create_task_group() as tasks:
            for _ in range(callers):
                tasks.start_soon(acquire)
            # All callers must connect before *any* handshake completes.
            await wait_for(connected, "pool serialized concurrent connects", timeout=5)
            # Simulate a handshake slower than several 50 ms poll intervals.
            await anyio.sleep(0.2)
            resume.set()

        assert len(set(leases)) == callers
        await _assert_settled(pool, accepted, expected)
        for lease in leases:
            pool.release(lease)


@pytest.mark.parametrize("blocking", [True, False], ids=["timeout", "cancel"])
async def test_abandoned_wait_does_not_inflate_or_stall_creation(request, blocking):
    async with _slow_pool(request, blocking) as (pool, accepted, resume):

        async def connected():
            return len(accepted) > 0

        if blocking:
            with pytest.raises(TimeoutError):
                await anyio.to_thread.run_sync(pool.acquire, 0.15)
        else:
            async with anyio.create_task_group() as tasks:
                tasks.start_soon(_acquire, pool)
                await wait_for(connected, "first create did not start")
                tasks.cancel_scope.cancel()

        await wait_for(connected, "first create did not start")

        async def allow_handshake():
            await anyio.sleep(0.2)
            resume.set()

        # The next waiter can use the pending connection without starting another.
        async with anyio.create_task_group() as tasks:
            tasks.start_soon(allow_handshake)
            first = await _acquire(pool)
        await _assert_settled(pool, accepted, 1)
        # Once seated, it must not suppress the next genuinely needed create.
        second = await _acquire(pool)
        await _assert_settled(pool, accepted, 2)
        pool.release(first)
        pool.release(second)
