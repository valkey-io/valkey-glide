# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import warnings
from typing import Any, Callable, List
from unittest.mock import AsyncMock, MagicMock

import pytest
from glide.async_commands import ft as async_ft
from glide_shared.commands.server_modules.ft_options.ft_aggregate_options import (
    FtAggregateOptions,
)
from glide_shared.commands.server_modules.ft_options.ft_constants import CommandNames
from glide_shared.commands.server_modules.ft_options.ft_create_options import (
    DistanceMetricType,
    FtCreateOptions,
    NumericField,
    TagField,
    TextField,
    VectorAlgorithm,
    VectorField,
    VectorFieldAttributesFlat,
    VectorType,
)
from glide_shared.commands.server_modules.ft_options.ft_hybrid_options import (
    FtHybridOptions,
    FtHybridSearchArm,
    FtHybridVsimArm,
)
from glide_shared.commands.server_modules.ft_options.ft_profile_options import (
    FtProfileOptions,
    QueryType,
)
from glide_shared.commands.server_modules.ft_options.ft_search_options import (
    FtSearchOptions,
)
from glide_sync.sync_commands import ft as sync_ft

REMOVAL_NOTICE = "is deprecated and will be removed in the next major release"


def _vector_attributes() -> VectorFieldAttributesFlat:
    return VectorFieldAttributesFlat(
        dimensions=2,
        distance_metric=DistanceMetricType.L2,
        type=VectorType.FLOAT32,
    )


DEPRECATED_OPTIONS = [
    pytest.param(
        lambda: FtSearchOptions(dialect=2),
        "FtSearchOptions dialect",
        id="search-dialect",
    ),
    pytest.param(
        lambda: FtSearchOptions(scorer="BM25STD"),
        "FtSearchOptions scorer",
        id="search-scorer",
    ),
    pytest.param(
        lambda: FtAggregateOptions(dialect=2),
        "FtAggregateOptions dialect",
        id="aggregate-dialect",
    ),
    pytest.param(
        lambda: FtAggregateOptions(scorer="BM25STD"),
        "FtAggregateOptions scorer",
        id="aggregate-scorer",
    ),
    pytest.param(
        lambda: FtHybridOptions(dialect=2),
        "FtHybridOptions dialect",
        id="hybrid-dialect",
    ),
    pytest.param(
        lambda: FtHybridOptions(local_only=True),
        "FtHybridOptions local_only",
        id="hybrid-local-only",
    ),
    pytest.param(
        lambda: FtHybridSearchArm("q", scorer="BM25STD"),
        "FtHybridSearchArm scorer",
        id="hybrid-scorer",
    ),
    pytest.param(
        lambda: FtHybridVsimArm("vec", b"\x00\x01"),
        "FtHybridVsimArm raw-bytes vector",
        id="hybrid-raw-bytes",
    ),
    pytest.param(
        lambda: FtHybridVsimArm("vec", "notaparam"),
        "FtHybridVsimArm raw-bytes vector",
        id="hybrid-unprefixed-str",
    ),
    pytest.param(
        lambda: FtCreateOptions(withoffsets=True),
        "FtCreateOptions withoffsets",
        id="create-withoffsets",
    ),
    pytest.param(
        lambda: TextField("t", weight=2.0), "TextField weight", id="text-weight"
    ),
    pytest.param(
        lambda: TextField("t", sortable=True), "TextField sortable", id="text-sortable"
    ),
    pytest.param(
        lambda: TagField("t", sortable=True), "TagField sortable", id="tag-sortable"
    ),
    pytest.param(
        lambda: NumericField("n", sortable=True),
        "NumericField sortable",
        id="numeric-sortable",
    ),
    pytest.param(
        lambda: VectorField(
            "v", VectorAlgorithm.FLAT, _vector_attributes(), sortable=True
        ),
        "VectorField sortable",
        id="vector-sortable",
    ),
    pytest.param(
        lambda: FtProfileOptions("*", QueryType.SEARCH),
        "FtProfileOptions",
        id="profile-options",
    ),
    pytest.param(
        lambda: FtProfileOptions.from_query_options("*", FtSearchOptions()),
        "FtProfileOptions",
        id="profile-from-query-options",
    ),
    pytest.param(
        lambda: FtProfileOptions.from_query_type("*", QueryType.AGGREGATE),
        "FtProfileOptions",
        id="profile-from-query-type",
    ),
    pytest.param(
        lambda: FtHybridVsimArm("vec", "$v").is_param_reference(),
        "FtHybridVsimArm.is_param_reference",
        id="is-param-reference",
    ),
]

SUPPORTED_OPTIONS = [
    pytest.param(FtSearchOptions, id="search"),
    pytest.param(FtAggregateOptions, id="aggregate"),
    pytest.param(FtHybridOptions, id="hybrid"),
    pytest.param(lambda: FtHybridSearchArm("q"), id="hybrid-search-arm"),
    pytest.param(
        lambda: FtHybridVsimArm("vec", "$v").to_args(),
        id="hybrid-vsim-arm-param-reference",
    ),
    pytest.param(FtCreateOptions, id="create"),
    pytest.param(lambda: TextField("t"), id="text"),
    pytest.param(lambda: TagField("t"), id="tag"),
    pytest.param(lambda: NumericField("n"), id="numeric"),
    pytest.param(
        lambda: VectorField("v", VectorAlgorithm.FLAT, _vector_attributes()),
        id="vector",
    ),
]

DEPRECATED_COMMANDS = [
    pytest.param("aliasadd", ["alias", "idx"], CommandNames.FT_ALIASADD, id="aliasadd"),
    pytest.param("aliasdel", ["alias"], CommandNames.FT_ALIASDEL, id="aliasdel"),
    pytest.param(
        "aliasupdate", ["alias", "idx"], CommandNames.FT_ALIASUPDATE, id="aliasupdate"
    ),
    pytest.param("aliaslist", [], CommandNames.FT_ALIASLIST, id="aliaslist"),
    pytest.param("explain", ["idx", "*"], CommandNames.FT_EXPLAIN, id="explain"),
    pytest.param(
        "explaincli", ["idx", "*"], CommandNames.FT_EXPLAINCLI, id="explaincli"
    ),
    pytest.param("profile", ["idx", None], CommandNames.FT_PROFILE, id="profile"),
]


def _command_args(name: str, args: List[Any]) -> List[Any]:
    if name != "profile":
        return args
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", DeprecationWarning)
        return [args[0], FtProfileOptions("*", QueryType.SEARCH)]


class TestDeprecatedSearchOptions:
    @pytest.mark.parametrize("build,name", DEPRECATED_OPTIONS)
    def test_deprecated_option_warns_at_the_caller(
        self, build: Callable[[], Any], name: str
    ):
        with pytest.warns(
            DeprecationWarning, match=f"{name} {REMOVAL_NOTICE}"
        ) as record:
            build()
        assert [w.filename for w in record] == [__file__]

    def test_query_type_is_marked_deprecated(self):
        assert QueryType.__deprecated__ == f"QueryType {REMOVAL_NOTICE}."

    @pytest.mark.parametrize("build", SUPPORTED_OPTIONS)
    def test_supported_options_do_not_warn(self, build: Callable[[], Any]):
        with warnings.catch_warnings():
            warnings.simplefilter("error", DeprecationWarning)
            build()


class TestDeprecatedSearchCommands:
    @pytest.mark.parametrize("name,args,command", DEPRECATED_COMMANDS)
    def test_sync_command_warns_and_still_sends(
        self, name: str, args: List[Any], command: str
    ):
        client = MagicMock()
        call_args = _command_args(name, args)
        with pytest.warns(DeprecationWarning, match=f"ft.{name} {REMOVAL_NOTICE}"):
            getattr(sync_ft, name)(client, *call_args)
        assert client.custom_command.call_args.args[0][0] == command

    @pytest.mark.anyio
    @pytest.mark.parametrize("name,args,command", DEPRECATED_COMMANDS)
    async def test_async_command_warns_and_still_sends(
        self, name: str, args: List[Any], command: str
    ):
        client = MagicMock()
        client.custom_command = AsyncMock()
        call_args = _command_args(name, args)
        with pytest.warns(DeprecationWarning, match=f"ft.{name} {REMOVAL_NOTICE}"):
            await getattr(async_ft, name)(client, *call_args)
        assert client.custom_command.call_args.args[0][0] == command

    def test_sync_hybrid_with_param_reference_does_not_warn(self):
        client = MagicMock()
        with warnings.catch_warnings():
            warnings.simplefilter("error", DeprecationWarning)
            sync_ft.hybrid(
                client,
                "idx",
                FtHybridSearchArm("q"),
                FtHybridVsimArm("vec", "$v"),
                FtHybridOptions(params={"v": b"\x00\x01"}),
            )
        assert client.custom_command.call_args.args[0][:2] == [
            CommandNames.FT_HYBRID,
            "idx",
        ]

    @pytest.mark.anyio
    async def test_async_hybrid_with_param_reference_does_not_warn(self):
        client = MagicMock()
        client.custom_command = AsyncMock()
        with warnings.catch_warnings():
            warnings.simplefilter("error", DeprecationWarning)
            await async_ft.hybrid(
                client,
                "idx",
                FtHybridSearchArm("q"),
                FtHybridVsimArm("vec", "$v"),
                FtHybridOptions(params={"v": b"\x00\x01"}),
            )
        assert client.custom_command.call_args.args[0][:2] == [
            CommandNames.FT_HYBRID,
            "idx",
        ]
