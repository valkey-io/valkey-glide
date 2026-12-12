# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

from typing import cast

import glide_sync.glide_client as sync_glide_client
import pytest
from glide_shared._fast_response import parse_value, value_abi_token
from glide_shared.config import ProtocolVersion
from glide_sync.glide_client import GlideClusterClient, TGlideClient

from tests.utils.utils import get_random_string, sync_check_if_server_version_lt


@pytest.mark.parametrize("cluster_mode", [True, False])
@pytest.mark.parametrize("protocol", [ProtocolVersion.RESP2, ProtocolVersion.RESP3])
class TestValueParsing:
    """Replies are converted straight from the core's parsed value (``parse_value``)."""

    def test_value_path_is_active(
        self, glide_sync_client: TGlideClient, monkeypatch: pytest.MonkeyPatch
    ):
        """The sync suites pass on both reply paths.

        The client opts into value results only when both native libraries report
        the same ``Value`` token, and stays on the arena when they disagree, so the
        suites would keep passing while ``parse_value`` never ran. This is the test
        that says a reply came back as a value.
        """
        assert value_abi_token() == glide_sync_client._lib.value_abi_token()
        parsed = []

        def counting_parse_value(ptr):
            parsed.append(ptr)
            return parse_value(ptr)

        monkeypatch.setattr(
            sync_glide_client, "_fast_parse_value", counting_parse_value
        )
        glide_sync_client.get(get_random_string(10))
        assert parsed

    @pytest.mark.parametrize(
        "reply, resp3, resp2",
        [
            (
                "bignum",
                1234567999999999999999999999999999999,
                b"1234567999999999999999999999999999999",
            ),
            (
                "attrib",
                {
                    "value": b"Some real reply following the attribute",
                    "attributes": {b"key-popularity": [b"key:123", 90]},
                },
                b"Some real reply following the attribute",
            ),
        ],
    )
    def test_reply_shape_the_arena_did_not_encode(
        self, glide_sync_client: TGlideClient, protocol, reply, resp3, resp2
    ):
        """The arena path answered RESP3 big numbers and attributes with ``todo!()``.

        Here a big number becomes a Python int and an attribute a
        ``{"value", "attributes"}`` dict, the shapes ``resp_value_to_py`` gives
        them; under RESP2 the server sends neither type, so the same command
        returns a plain bulk string.
        """
        if sync_check_if_server_version_lt(glide_sync_client, "7.0.0"):
            pytest.skip("DEBUG PROTOCOL needs Redis 7.0 / Valkey 7.2")
        result = glide_sync_client.custom_command(["DEBUG", "PROTOCOL", reply])
        if isinstance(glide_sync_client, GlideClusterClient):
            # A keyless command fans out to every node on a cluster client.
            result = next(iter(cast(dict, result).values()))
        assert result == (resp3 if protocol == ProtocolVersion.RESP3 else resp2)
