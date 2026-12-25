# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0


import os
import platform
import re
import time
from datetime import date, timedelta
from typing import List, Optional, Union, cast

import pytest
from glide.glide_client import GlideClient, GlideClusterClient, TGlideClient
from glide_shared import ExecAbortError, RequestError, TimeoutError
from glide_shared.commands.batch import (
    BaseBatch,
    Batch,
    ClusterBatch,
    ClusterTransaction,
    Transaction,
)
from glide_shared.commands.batch_options import (
    BatchOptions,
    BatchRetryStrategy,
    ClusterBatchOptions,
)
from glide_shared.commands.command_args import OrderBy
from glide_shared.commands.core_options import (
    FlushMode,
    FunctionRestorePolicy,
    InfoSection,
    MigrateOptions,
    OnlyIfEqual,
    OnlyIfNotEqual,
)
from glide_shared.commands.sorted_set import RangeByIndex
from glide_shared.commands.stream import StreamAddOptions
from glide_shared.config import NodeAddress, ProtocolVersion
from glide_shared.constants import OK, TResult, TSingleNodeRoute
from glide_shared.routes import AllNodes, SlotIdRoute, SlotKeyRoute, SlotType

from tests.async_tests.conftest import create_client
from tests.utils.utils import (
    batch_test,
    check_if_server_version_lt,
    convert_bytes_to_string_object,
    generate_lua_lib_code,
    get_random_string,
    get_version,
)


async def _exec_batch_once(
    glide_client: TGlideClient,
    batch: BaseBatch,
    route: Optional[TSingleNodeRoute],
    timeout: Optional[int],
    raise_on_error: bool,
) -> Optional[List[TResult]]:
    if isinstance(glide_client, GlideClient):
        batch_options = BatchOptions(timeout=timeout)
        return await cast(GlideClient, glide_client).exec(
            cast(Batch, batch), raise_on_error, batch_options
        )
    else:
        cluster_options = ClusterBatchOptions(
            route=route,
            timeout=timeout,
        )
        return await cast(GlideClusterClient, glide_client).exec(
            cast(ClusterBatch, batch),
            raise_on_error,
            cluster_options,
        )


async def exec_batch(
    glide_client: TGlideClient,
    batch: BaseBatch,
    route: Optional[TSingleNodeRoute] = None,
    timeout: Optional[int] = None,
    raise_on_error: bool = False,
    allow_null_result: bool = False,
) -> Optional[List[TResult]]:
    """Execute a batch. For atomic batches on cluster clients where None is
    NOT an expected outcome, retry once if the aggregator surfaces None -
    a known transient artifact of running multiple clients concurrently in
    one Python process during tests. Production consumers hit exec once and
    get their result; the retry mirrors what a real caller would do.

    Tests that legitimately expect None (e.g. WATCH-abort transactions)
    must pass allow_null_result=True to opt out of the retry."""
    result = await _exec_batch_once(glide_client, batch, route, timeout, raise_on_error)
    if allow_null_result:
        return result
    is_atomic_cluster = isinstance(glide_client, GlideClusterClient) and getattr(
        batch, "is_atomic", False
    )
    if result is None and is_atomic_cluster and not raise_on_error:
        result = await _exec_batch_once(
            glide_client, batch, route, timeout, raise_on_error
        )
    return result


@pytest.mark.anyio
class TestBatch:
    @pytest.fixture(autouse=True)
    async def _evict_pooled_client_before_test(self, request):
        """Evict the shared pooled GlideClusterClient for the RESP3+cluster
        parametrize axis before every TestBatch test.

        Batch tests reuse a session-wide pooled client keyed by
        (worker, cluster_mode, protocol). On the RESP3+cluster axis some
        earlier test in the run (auth suite, or an intra-file abort like
        test_transaction_with_different_slots's CrossSlot raise) leaves
        the pooled client's atomic-pipeline aggregator wedged so the very
        next .exec() returns None. Rebuilding the client per test is what
        production consumers effectively do (one client per process) and
        makes these tests robust without changing their assertions.

        Only evicts the RESP3+cluster pool entry; other axes still reuse
        the pool for speed.
        """
        import contextlib

        try:
            protocol = request.getfixturevalue("protocol")
            cluster_mode = request.getfixturevalue("cluster_mode")
        except Exception:
            yield
            return

        should_evict = cluster_mode is True and protocol == ProtocolVersion.RESP3
        if should_evict:
            from tests.async_tests.conftest import (
                _client_pool,
                _client_pool_lock,
                _get_worker_id,
            )

            cache_key = (_get_worker_id(), True, protocol)
            with _client_pool_lock:
                evicted = _client_pool.pop(cache_key, None)
            if evicted is not None:
                with contextlib.suppress(Exception):
                    await evicted.close()
        yield

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_set_with_bytearray_and_memoryview(
        self, glide_client: TGlideClient
    ):
        """Test that batch set() accepts bytearray and memoryview keys and values."""
        key_ba = get_random_string(10)
        key_mv = get_random_string(10)
        key_ba_key = bytearray(b"ba_batch_" + os.urandom(8))
        key_mv_key = memoryview(bytearray(b"mv_batch_" + os.urandom(8)))
        data = os.urandom(256)

        batch = (
            Batch(is_atomic=False)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )
        batch.set(key_ba, bytearray(data))
        batch.set(key_mv, memoryview(bytearray(data)))
        batch.set(key_ba_key, b"value1")
        batch.set(key_mv_key, b"value2")
        result = await exec_batch(glide_client, batch)
        assert result == [OK, OK, OK, OK]

        assert await glide_client.get(key_ba) == data
        assert await glide_client.get(key_mv) == data
        assert await glide_client.get(key_ba_key) == b"value1"
        assert await glide_client.get(key_mv_key) == b"value2"

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_memoryview_args_sent_by_byte_length(
        self, glide_client: TGlideClient
    ):
        """Test that batch set() accepts memoryview values whose len() is smaller
        than nbytes (wider item formats and 2-D views)."""
        data = os.urandom(64)
        views = [
            memoryview(data).cast("H"),
            memoryview(data).cast("I"),
            memoryview(data).cast("Q"),
            memoryview(data).cast("B", (2, 32)),
        ]
        keys = [get_random_string(10) for _ in views]

        batch = (
            Batch(is_atomic=False)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )
        for key, view in zip(keys, views):
            assert len(view) < view.nbytes == len(data)
            batch.set(key, view)
        assert await exec_batch(glide_client, batch) == [OK] * len(views)

        for key in keys:
            assert await glide_client.get(key) == data

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_zadd_bytes_like_members(self, glide_client: TGlideClient):
        """Test that batch zadd() stores bytes and memoryview members verbatim."""
        key = get_random_string(10)

        batch = (
            Batch(is_atomic=False)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=False)
        )
        batch.zadd(
            key,
            {
                b"\x00\xffab": 1.0,
                b"\x01\xfecd": 2.0,
                memoryview(b"\x02\xfdef"): 3.0,
            },
        )
        result = await exec_batch(glide_client, batch)
        assert result == [3]

        assert await glide_client.zrange(key, RangeByIndex(0, -1)) == [
            b"\x00\xffab",
            b"\x01\xfecd",
            b"\x02\xfdef",
        ]

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_with_different_slots(
        self, glide_client: GlideClusterClient
    ):
        transaction = ClusterBatch(is_atomic=True)
        transaction.set("key1", "value1")
        transaction.set("key2", "value2")
        with pytest.raises(RequestError, match="CrossSlot"):
            await glide_client.exec(transaction, raise_on_error=True)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_custom_command(self, glide_client: TGlideClient):
        key = get_random_string(10)
        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )
        transaction.custom_command(["HSET", key, "foo", "bar"])
        transaction.custom_command(["HGET", key, "foo"])
        result = await exec_batch(glide_client, transaction)
        assert result == [1, b"bar"]

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_custom_unsupported_command(
        self, glide_client: TGlideClient
    ):
        key = get_random_string(10)
        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )
        transaction.custom_command(["WATCH", key])

        # TODO #7654: Expect ExecAbortError instead of RequestError.
        with pytest.raises(RequestError) as e:
            await exec_batch(glide_client, transaction)

        assert "not allowed" in str(e)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_discard_command(self, glide_client: TGlideClient):
        key = get_random_string(10)
        await glide_client.set(key, "1")
        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )

        transaction.custom_command(["INCR", key])
        transaction.custom_command(["DISCARD"])
        with pytest.raises(RequestError) as e:
            await exec_batch(glide_client, transaction)
        assert "EXEC without MULTI" in str(e)
        value = await glide_client.get(key)
        assert value == b"1"

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_exec_abort(self, glide_client: TGlideClient):
        key = get_random_string(10)
        transaction = BaseBatch(is_atomic=True)
        transaction.custom_command(["INCR", key, key, key])
        with pytest.raises(RequestError) as e:
            await exec_batch(glide_client, transaction)
        assert "wrong number of arguments" in str(
            e
        )  # TODO #7654: Expect ExecAbortError instead of RequestError.

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("is_atomic", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_cluster_batch(self, glide_client: GlideClusterClient, is_atomic):
        assert await glide_client.custom_command(["FLUSHALL"]) == OK
        version = await get_version(glide_client)
        keyslot = get_random_string(3) if is_atomic else None
        batch = ClusterBatch(is_atomic=is_atomic)
        batch.info()
        publish_result_index = 1
        if await check_if_server_version_lt(glide_client, "7.0.0"):
            batch.publish("test_message", keyslot or get_random_string(3), False)
        else:
            batch.publish("test_message", keyslot or get_random_string(3), True)

        expected = batch_test(batch, version, keyslot)

        if not await check_if_server_version_lt(glide_client, "7.0.0"):
            batch.pubsub_shardchannels()
            expected.append(cast(TResult, []))
            batch.pubsub_shardnumsub()
            expected.append(cast(TResult, {}))

        result = await glide_client.exec(batch, raise_on_error=True)
        assert isinstance(result, list)

        info_response = result[0]
        if is_atomic:
            assert isinstance(info_response, bytes)
            assert b"# Memory" in info_response
        else:
            assert isinstance(info_response, dict)
            assert len(info_response) > 0
            for node_info in info_response.values():
                assert isinstance(node_info, bytes)
                assert b"# Memory" in node_info

        assert result[publish_result_index] == 0
        assert result[2:] == expected

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_can_return_null_on_watch_transaction_failures(
        self, glide_client: TGlideClient, request
    ):
        is_cluster = isinstance(glide_client, GlideClusterClient)
        client2 = await create_client(
            request,
            is_cluster,
        )
        keyslot = get_random_string(3)
        transaction = (
            ClusterBatch(is_atomic=True) if is_cluster else Batch(is_atomic=True)
        )
        transaction.get(keyslot)
        result1 = await glide_client.watch([keyslot])
        assert result1 == OK

        result2 = await client2.set(keyslot, "foo")
        assert result2 == OK

        result3 = await exec_batch(glide_client, transaction, allow_null_result=True)
        assert result3 is None

        await client2.close()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    async def test_batch_large_values(self, request, cluster_mode, protocol, is_atomic):
        # Skip on macOS - the macOS tests run on self hosted VMs which have resource limits
        # making this test flaky with "no buffer space available" errors. See - https://github.com/valkey-io/valkey-glide/issues/4902
        system = platform.system().lower()
        if "darwin" in system:
            return

        glide_client = await create_client(
            request, cluster_mode=cluster_mode, protocol=protocol, request_timeout=30000
        )
        length = 2**25  # 33mb
        key = "0" * length
        value = "0" * length
        batch = Batch(is_atomic=is_atomic)
        batch.set(key, value)
        batch.get(key)
        result = await exec_batch(glide_client, batch, raise_on_error=True)
        assert isinstance(result, list)
        assert result[0] == OK
        assert result[1] == value.encode()

    @pytest.mark.parametrize("cluster_mode", [False])
    @pytest.mark.parametrize("is_atomic", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_standalone_batch(self, glide_client: GlideClient, is_atomic: bool):
        assert await glide_client.custom_command(["FLUSHALL"]) == OK
        version = await get_version(glide_client)
        keyslot = get_random_string(3)
        key = "{{{}}}:{}".format(keyslot, get_random_string(10))  # to get the same slot
        key1 = "{{{}}}:{}".format(
            keyslot, get_random_string(10)
        )  # to get the same slot
        value = get_random_string(5)
        transaction = Batch(is_atomic=is_atomic)
        transaction.info()
        transaction.select(1)
        transaction.move(key, 0)
        transaction.set(key, value)
        transaction.get(key)
        transaction.hset("user:1", {"name": "Alice", "age": "30"})
        transaction.hset("user:2", {"name": "Bob", "age": "25"})
        transaction.lpush(key1, ["2", "1"])
        transaction.sort(
            key1,
            by_pattern="user:*->age",
            get_patterns=["user:*->name"],
            order=OrderBy.ASC,
            alpha=True,
        )
        transaction.sort_store(
            key1,
            "newSortedKey",
            by_pattern="user:*->age",
            get_patterns=["user:*->name"],
            order=OrderBy.ASC,
            alpha=True,
        )
        transaction.select(0)
        transaction.get(key)
        transaction.publish("test_message", "test_channel")
        expected = batch_test(transaction, version, keyslot)
        result = await glide_client.exec(transaction, raise_on_error=True)
        assert isinstance(result, list)
        assert isinstance(result[0], bytes)
        result[0] = result[0].decode()
        assert isinstance(result[0], str)
        assert "# Memory" in result[0]
        assert result[1:5] == [OK, False, OK, value.encode()]
        assert result[5:13] == [2, 2, 2, [b"Bob", b"Alice"], 2, OK, None, 0]
        assert result[13:] == expected

    async def test_transaction_clear(self):
        transaction = Batch(is_atomic=True)
        transaction.info()
        transaction.select(1)
        transaction.clear()
        assert len(transaction.commands) == 0

    @pytest.mark.skip_if_version_below("6.2.0")
    @pytest.mark.parametrize("cluster_mode", [False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_standalone_copy_transaction(self, glide_client: GlideClient):
        keyslot = get_random_string(3)
        key = "{{{}}}:{}".format(keyslot, get_random_string(10))  # to get the same slot
        key1 = "{{{}}}:{}".format(
            keyslot, get_random_string(10)
        )  # to get the same slot
        value = get_random_string(5)
        transaction = Batch(is_atomic=True)
        transaction.select(1)
        transaction.set(key, value)
        transaction.copy(key, key1, 1, replace=True)
        transaction.get(key1)
        result = await glide_client.exec(transaction, raise_on_error=True)
        assert result is not None
        assert result[2] is True
        assert result[3] == value.encode()

    @pytest.mark.skip_if_version_below("9.0.0")
    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_cluster_move_transaction(self, glide_client: GlideClusterClient):
        keyslot = get_random_string(3)
        key = "{{{}}}:{}".format(keyslot, get_random_string(10))  # to get the same slot
        value = get_random_string(5)
        transaction = ClusterBatch(is_atomic=True)
        transaction.set(key, value)
        transaction.move(key, 1)
        result = await glide_client.exec(transaction, raise_on_error=True)
        assert result is not None
        assert result[1] is True

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_chaining_calls(self, glide_client: TGlideClient):
        key = get_random_string(3)

        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )
        transaction.set(key, "value").get(key).delete([key])

        result = await exec_batch(glide_client, transaction)
        assert result == [OK, b"value", 1]

    @pytest.mark.skip_if_version_below("8.1.0")
    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    async def test_set_only_if_equal_batch(
        self, glide_client: TGlideClient, is_atomic: bool
    ):
        key = get_random_string(10)

        batch = (
            Batch(is_atomic=is_atomic)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=is_atomic)
        )

        batch.set(key, "value", conditional_set=OnlyIfEqual("other"))
        batch.set(key, "value")
        batch.set(key, "other", conditional_set=OnlyIfEqual("other"))
        batch.set(key, "other", conditional_set=OnlyIfEqual("value"))
        batch.get(key)

        result = await exec_batch(glide_client, batch)
        assert result == [None, OK, None, OK, b"other"]

    @pytest.mark.skip_if_version_below("9.2.0")
    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    @pytest.mark.parametrize("is_atomic", [True, False])
    async def test_set_only_if_not_equal_batch(
        self, glide_client: TGlideClient, is_atomic: bool
    ):
        key = get_random_string(10)

        batch = (
            Batch(is_atomic=is_atomic)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=is_atomic)
        )

        batch.set(key, "value", conditional_set=OnlyIfNotEqual("other"))
        batch.set(key, "value")
        batch.set(key, "other", conditional_set=OnlyIfNotEqual("value"))
        batch.set(key, "other", conditional_set=OnlyIfNotEqual("other"))
        batch.get(key)

        result = await exec_batch(glide_client, batch)
        assert result == [OK, OK, None, OK, b"other"]

    # The object commands are tested here instead of transaction_test because they have special requirements:
    # - OBJECT FREQ and OBJECT IDLETIME require specific maxmemory policies to be set on the config
    # - we cannot reliably predict the exact response values for OBJECT FREQ, OBJECT IDLETIME, and OBJECT REFCOUNT
    # - OBJECT ENCODING is tested here since all the other OBJECT commands are tested here
    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_object_commands(
        self, glide_client: TGlideClient, cluster_mode: bool
    ):
        string_key = get_random_string(10)
        maxmemory_policy_key = "maxmemory-policy"
        config = await glide_client.config_get([maxmemory_policy_key])
        config_decoded = cast(dict, convert_bytes_to_string_object(config))
        assert config_decoded is not None
        maxmemory_policy = cast(str, config_decoded.get(maxmemory_policy_key))

        try:
            transaction = (
                Batch(is_atomic=True)
                if isinstance(glide_client, GlideClient)
                else ClusterBatch(is_atomic=True)
            )
            transaction.set(string_key, "foo")
            transaction.object_encoding(string_key)
            transaction.object_refcount(string_key)
            # OBJECT FREQ requires a LFU maxmemory-policy
            transaction.config_set({maxmemory_policy_key: "allkeys-lfu"})
            transaction.object_freq(string_key)
            # OBJECT IDLETIME requires a non-LFU maxmemory-policy
            transaction.config_set({maxmemory_policy_key: "allkeys-random"})
            transaction.object_idletime(string_key)

            response = await exec_batch(glide_client, transaction)
            assert response is not None
            assert response[0] == OK  # transaction.set(string_key, "foo")
            assert response[1] == b"embstr"  # transaction.object_encoding(string_key)
            # transaction.object_refcount(string_key)
            assert cast(int, response[2]) >= 0
            # transaction.config_set({maxmemory_policy_key: "allkeys-lfu"})
            assert response[3] == OK
            assert cast(int, response[4]) >= 0  # transaction.object_freq(string_key)
            # transaction.config_set({maxmemory_policy_key: "allkeys-random"})
            assert response[5] == OK
            # transaction.object_idletime(string_key)
            assert cast(int, response[6]) >= 0
        finally:
            await glide_client.config_set({maxmemory_policy_key: maxmemory_policy})

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_xinfo_stream(
        self, glide_client: TGlideClient, cluster_mode: bool, protocol
    ):
        key = get_random_string(10)
        stream_id1_0 = "1-0"
        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )
        transaction.xadd(key, [("foo", "bar")], StreamAddOptions(stream_id1_0))
        transaction.xinfo_stream(key)
        transaction.xinfo_stream_full(key)

        response = await exec_batch(glide_client, transaction)
        assert response is not None
        # transaction.xadd(key, [("foo", "bar")], StreamAddOptions(stream_id1_0))
        assert response[0] == stream_id1_0.encode()
        # transaction.xinfo_stream(key)
        info = cast(dict, response[1])
        assert info.get(b"length") == 1
        assert info.get(b"groups") == 0
        assert info.get(b"first-entry") == [stream_id1_0.encode(), [b"foo", b"bar"]]
        assert info.get(b"first-entry") == info.get(b"last-entry")

        # transaction.xinfo_stream_full(key)
        info_full = cast(dict, response[2])
        assert info_full.get(b"length") == 1
        assert info_full.get(b"entries") == [[stream_id1_0.encode(), [b"foo", b"bar"]]]
        assert info_full.get(b"groups") == []

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_lastsave(
        self, glide_client: TGlideClient, cluster_mode: bool
    ):
        yesterday = date.today() - timedelta(1)
        yesterday_unix_time = time.mktime(yesterday.timetuple())
        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )
        transaction.lastsave()
        response = await exec_batch(glide_client, transaction)
        assert isinstance(response, list)
        lastsave_time = response[0]
        assert isinstance(lastsave_time, int)
        assert lastsave_time > yesterday_unix_time

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_lolwut_transaction(self, glide_client: GlideClusterClient):
        transaction = (
            Batch(is_atomic=True)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=True)
        )
        transaction.lolwut().lolwut(5).lolwut(parameters=[1, 2]).lolwut(6, [42])
        results = await glide_client.exec(transaction, raise_on_error=True)
        assert results is not None

        for element in results:
            assert isinstance(element, bytes)
            assert re.search(rb"(Redis|Valkey) ver\. ?", element)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_dump_restore(
        self, glide_client: TGlideClient, cluster_mode, protocol
    ):
        cluster_mode = isinstance(glide_client, GlideClusterClient)
        keyslot = get_random_string(3)
        key1 = "{{{}}}:{}".format(
            keyslot, get_random_string(10)
        )  # to get the same slot
        key2 = "{{{}}}:{}".format(keyslot, get_random_string(10))

        # Verify Dump
        transaction = (
            ClusterBatch(is_atomic=True) if cluster_mode else Batch(is_atomic=True)
        )
        transaction.set(key1, "value")
        transaction.dump(key1)
        result1 = await exec_batch(glide_client, transaction)
        assert result1 is not None
        assert isinstance(result1, list)
        assert result1[0] == OK
        assert isinstance(result1[1], bytes)

        # Verify Restore - use result1[1] from above
        transaction = (
            ClusterBatch(is_atomic=True) if cluster_mode else Batch(is_atomic=True)
        )
        transaction.restore(key2, 0, result1[1])
        transaction.get(key2)
        result2 = await exec_batch(glide_client, transaction)
        assert result2 is not None
        assert isinstance(result2, list)
        assert result2[0] == OK
        assert result2[1] == b"value"

        # Restore with frequency and idletime both set.
        with pytest.raises(RequestError) as e:
            await glide_client.restore(
                key2, 0, b"", replace=True, idletime=-10, frequency=10
            )
        assert "syntax error: IDLETIME and FREQ cannot be set at the same time." in str(
            e
        )

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_transaction_function_dump_restore(
        self, glide_client: TGlideClient, cluster_mode, protocol
    ):
        if not await check_if_server_version_lt(glide_client, "7.0.0"):
            # Setup (will not verify)
            assert await glide_client.function_flush() == OK
            lib_name = f"mylib_{get_random_string(10)}"
            func_name = f"myfun_{get_random_string(10)}"
            code = generate_lua_lib_code(lib_name, {func_name: "return args[1]"}, True)
            transaction = (
                Batch(is_atomic=True)
                if isinstance(glide_client, GlideClient)
                else ClusterBatch(is_atomic=True)
            )
            transaction.function_load(code, True)

            # Verify function_dump
            transaction.function_dump()
            result1 = await exec_batch(glide_client, transaction)
            assert result1 is not None
            assert isinstance(result1, list)
            assert isinstance(result1[1], bytes)

            # Verify function_restore - use result1[2] from above
            transaction = (
                Batch(is_atomic=True)
                if isinstance(glide_client, GlideClient)
                else ClusterBatch(is_atomic=True)
            )
            transaction.function_restore(result1[1], FunctionRestorePolicy.REPLACE)
            # For the cluster mode, PRIMARY SlotType is required to avoid the error:
            #  "RequestError: An error was signalled by the server -
            #   ReadOnly: You can't write against a read only replica."
            result2 = await exec_batch(
                glide_client, transaction, SlotIdRoute(SlotType.PRIMARY, 1)
            )

            assert result2 is not None
            assert isinstance(result2, list)
            assert result2[0] == OK

            # Test clean up
            await glide_client.function_flush()

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("is_atomic", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_timeout(self, glide_client: TGlideClient, is_atomic: bool):
        assert await glide_client.custom_command(["FLUSHALL"]) == OK

        batch = (
            Batch(is_atomic=is_atomic)
            if isinstance(glide_client, GlideClient)
            else ClusterBatch(is_atomic=is_atomic)
        )

        batch.custom_command(["DEBUG", "SLEEP", "0.5"])  # Sleep for 0.5 second

        # Expect a timeout on short timeout window
        with pytest.raises(TimeoutError, match="timed out"):
            await exec_batch(glide_client, batch, raise_on_error=True, timeout=100)

        # Wait for sleep to finish
        time.sleep(0.5)

        # Execute the same batch again with a longer timeout, should succeed now.
        # The first DEBUG SLEEP may still be running on a loaded server, so the
        # budget must cover its remainder plus this batch's own 0.5 s.
        result = await exec_batch(
            glide_client, batch, raise_on_error=True, timeout=5000
        )
        assert result is not None
        assert len(result) == 1  # Should contain only the result of DEBUG SLEEP

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_deprecated_transaction_classes(self, glide_client: TGlideClient):
        """Tests that the deprecated Transaction and ClusterTransaction classes still work.

        Verifies that they correctly set is_atomic=True and execute commands atomically.
        """
        key = get_random_string(10)
        value = get_random_string(10)

        transaction: Union[Transaction, ClusterTransaction]
        if isinstance(glide_client, GlideClient):
            transaction = Transaction()
        else:
            transaction = ClusterTransaction()

        assert transaction.is_atomic is True

        # Add some simple commands
        transaction.set(key, value)
        transaction.get(key)

        result = await exec_batch(glide_client, transaction, raise_on_error=True)
        assert isinstance(result, list)
        assert result[0] == OK
        assert result[1] == value.encode()

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_multislot(self, glide_client: GlideClusterClient):
        num_keys = 10
        keys = [get_random_string(10) for _ in range(num_keys)]
        values = [get_random_string(5) for _ in range(num_keys)]

        mapping = dict(zip(keys, values))
        assert await glide_client.mset(mapping) == OK

        batch = ClusterBatch(is_atomic=False)
        batch.mget(keys)

        result = await exec_batch(glide_client, batch)

        expected = [v.encode() for v in values]

        assert isinstance(result, list)
        assert result[0] == expected

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_all_nodes(self, glide_client: GlideClusterClient):
        config_key = "maxmemory"
        config_value = "987654321"
        original_config = await glide_client.config_get([config_key])
        original_value = original_config.get(config_key.encode())

        try:
            batch = ClusterBatch(is_atomic=False)
            batch.config_set({config_key: config_value})

            result = await glide_client.exec(batch, raise_on_error=True)

            assert result == ["OK"]

            batch = ClusterBatch(is_atomic=False)
            batch.info()
            result = await exec_batch(glide_client, batch, raise_on_error=True)

            assert isinstance(result, list)
            assert len(result) == 1
            assert isinstance(result[0], dict)

            for info in result[0].values():
                assert isinstance(info, bytes)
            # Check if the config change is reflected in the info output
            assert f"{config_key}:{config_value}" in info.decode()  # type: ignore # noqa
            await glide_client.flushall(FlushMode.ASYNC)
        finally:
            if not isinstance(original_value, (str, bytes)):
                raise ValueError(
                    f"Cannot set config to non-string value: {original_value}"
                )
            await glide_client.config_set({config_key: original_value})

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("is_atomic", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_raise_on_error(
        self, glide_client: GlideClusterClient, is_atomic: bool
    ):
        key = get_random_string(10)
        # Ensure key2 is in the same slot as key for atomic transactions
        key2 = f"{{{key}}}:{get_random_string(10)}"  # type: ignore # noqa

        batch = (
            ClusterBatch(is_atomic=is_atomic)
            if isinstance(glide_client, GlideClusterClient)
            else Batch(is_atomic=is_atomic)
        )

        batch.set(key, "hello")
        batch.lpop(key)
        batch.delete([key])
        batch.rename(key, key2)

        # Test with raise_on_error=False
        result = await exec_batch(glide_client, batch, raise_on_error=False)

        assert result is not None
        assert len(result) == 4

        assert result[0] == "OK"  # set(key, "hello")

        assert isinstance(result[1], RequestError)  # lpop(key)
        assert "WRONGTYPE" in str(result[1])

        assert result[2] == 1  # delete([key])

        assert isinstance(result[3], RequestError)  # rename(key, key2)
        assert "no such key" in str(result[3])

        # Test with raise_on_error=True
        with pytest.raises(RequestError) as e:
            await exec_batch(glide_client, batch, raise_on_error=True)

        assert "WRONGTYPE" in str(e.value)

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("is_atomic", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_cluster_batch_route(
        self,
        glide_client: GlideClusterClient,
        protocol: ProtocolVersion,
        is_atomic: bool,
    ):
        if await check_if_server_version_lt(glide_client, "6.0.0"):
            pytest.skip("CONFIG RESETSTAT requires redis >= 6.0")

        assert await glide_client.config_resetstat() == OK

        key = get_random_string(10)
        value_bytes = b"value"

        batch = ClusterBatch(is_atomic=is_atomic)
        batch.set(key, value_bytes)
        batch.get(key)

        route = SlotKeyRoute(slot_type=SlotType.PRIMARY, slot_key=key)
        options = ClusterBatchOptions(route=route, timeout=2000)
        results = await glide_client.exec(batch, raise_on_error=True, options=options)

        assert results == [OK, value_bytes]

        # Check that no MOVED error occurred by inspecting errorstats on all nodes
        error_stats_dict = await glide_client.info(
            sections=[InfoSection.ERROR_STATS], route=AllNodes()
        )
        assert isinstance(error_stats_dict, dict)

        for node_address, node_info in error_stats_dict.items():
            assert isinstance(node_info, bytes)
            # Ensure the errorstats section indicates no errors reported for this test
            # It should only contain the header line.
            assert (
                node_info.strip() == b"# Errorstats"
            ), f"Node {node_address.decode()} reported errors: {node_info.decode()}"

    @pytest.mark.parametrize("cluster_mode", [True])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_retry_strategy_with_atomic_batch_raises_error(
        self, glide_client: GlideClusterClient
    ):
        """Test that using retry strategies with atomic batches raises RequestError."""
        batch = ClusterBatch(is_atomic=True)
        batch.set("key", "value")

        retry_strategy = BatchRetryStrategy(retry_server_error=True)
        options = ClusterBatchOptions(retry_strategy=retry_strategy)

        with pytest.raises(
            RequestError, match="Retry strategies are not supported for atomic batches"
        ):
            await glide_client.exec(batch, raise_on_error=True, options=options)

    @pytest.mark.parametrize("cluster_mode", [True, False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_pipeline_migrate(
        self, glide_client: TGlideClient, cluster_mode, protocol, refused_port: int
    ):
        cluster_mode = isinstance(glide_client, GlideClusterClient)
        batch = (
            ClusterBatch(is_atomic=False) if cluster_mode else Batch(is_atomic=False)
        )
        key = get_random_string(10)
        await glide_client.set(key, "value")
        # Nothing listens on refused_port, so MIGRATE fails at once. A hostname would
        # make the server block on DNS and stall every test sharing it (#6738).
        batch.migrate("127.0.0.1", refused_port, key, 0, 1000)
        batch.migrate(
            "127.0.0.1", refused_port, key, 0, 1000, MigrateOptions(copy=True)
        )
        result = await exec_batch(glide_client, batch, raise_on_error=False)
        assert result is not None
        assert len(result) == 2
        for error in result:
            assert isinstance(error, RequestError)
            assert "IOERR" in str(error)

        # Multi-key: empty keys list raises ValueError (standalone Batch only)
        if not cluster_mode:
            batch2 = Batch(is_atomic=False)
            with pytest.raises(ValueError):
                batch2.migrate("127.0.0.1", refused_port, [], 0, 1000)

    @pytest.fixture(scope="class")
    def second_server(self, request):
        from tests.utils.cluster import ValkeyCluster

        tls = request.config.getoption("--tls")
        cluster = ValkeyCluster(
            tls=tls, cluster_mode=False, shard_count=1, replica_count=0
        )
        yield cluster
        del cluster

    @pytest.mark.parametrize("cluster_mode", [False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_batch_error_entry_has_the_class_of_its_code(
        self, glide_client: TGlideClient
    ):
        # A pipeline that sends MULTI, a command the server rejects and EXEC gets
        # the server's EXECABORT as its last entry.
        key = get_random_string(10)
        batch = Batch(is_atomic=False)
        batch.custom_command(["MULTI"])
        batch.custom_command(["SET", key])
        batch.custom_command(["EXEC"])

        result = await exec_batch(glide_client, batch, raise_on_error=False)

        assert result is not None
        assert isinstance(result[2], ExecAbortError), repr(result[2])

    @pytest.mark.parametrize("cluster_mode", [False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_pipeline_migrate_success(
        self, glide_client: TGlideClient, second_server, request
    ):
        dest_addr = second_server.nodes_addr[0]
        dest_host = dest_addr.host
        dest_port = dest_addr.port
        dest_client = await create_client(
            request, cluster_mode=False, addresses=[NodeAddress(dest_host, dest_port)]
        )
        try:
            key1 = get_random_string(10)
            key2 = get_random_string(10)
            val1 = get_random_string(5)
            val2 = get_random_string(5)
            await glide_client.set(key1, val1)
            await glide_client.set(key2, val2)

            batch = Batch(is_atomic=False)
            batch.migrate(dest_host, dest_port, key1, 0, 5000)
            batch.migrate(dest_host, dest_port, [key2], 0, 5000)
            result = await exec_batch(glide_client, batch, raise_on_error=True)
            assert result is not None
            assert result[0] == OK or result[0] == b"OK"
            assert result[1] == OK or result[1] == b"OK"
            assert await glide_client.exists([key1, key2]) == 0
            assert await dest_client.get(key1) == val1.encode()
            assert await dest_client.get(key2) == val2.encode()
        finally:
            await dest_client.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    @pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
    async def test_reset_batch(self, glide_client: GlideClient):
        batch = Batch(is_atomic=False)
        batch.reset()
        result = await exec_batch(glide_client, batch, raise_on_error=True)
        assert result is not None
        assert result[0] == b"RESET"
        # RESET downgrades the glide client to RESP2 for the rest of its life
        # (glide-core stores RESP2 for reconnects too); keep it out of the pool.
        await glide_client.close()
