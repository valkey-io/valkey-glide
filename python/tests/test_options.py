# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import struct
from datetime import datetime, timedelta, timezone
from decimal import Inexact, localcontext
from typing import Mapping

import pytest
from glide_shared.commands.batch import Batch
from glide_shared.commands.bitmap import BitmapIndexType, OffsetOptions
from glide_shared.commands.command_args import OrderBy
from glide_shared.commands.core_options import (
    ConditionalChange,
    ExpiryGetEx,
    ExpirySet,
    ExpiryType,
    ExpiryTypeGetEx,
    HashFieldConditionalChange,
    MigrateOptions,
    _build_hsetex_args,
)
from glide_shared.commands.server_modules.ft_options.ft_aggregate_options import (
    FtAggregateOptions,
    FtAggregateReducer,
    FtAggregateSortBy,
    FtAggregateSortProperty,
    FtWithCursor,
    LoadField,
)
from glide_shared.commands.server_modules.ft_options.ft_create_options import (
    FtCreateOptions,
)
from glide_shared.commands.server_modules.ft_options.ft_hybrid_options import (
    FtHybridCombine,
    FtHybridOptions,
    FtHybridSearchArm,
    FtHybridVsimArm,
    FtHybridVsimFilter,
    HybridFilterPolicy,
)
from glide_shared.commands.server_modules.ft_options.ft_search_options import (
    FtSearchLimit,
    FtSearchOptions,
)
from glide_shared.commands.server_modules.json_options import JsonGetOptions
from glide_shared.commands.stream import (
    ExclusiveIdBound,
    StreamClaimOptions,
    TrimByMaxLen,
    TrimByMinId,
)
from glide_shared.constants import TEncodable
from glide_shared.exceptions import RequestError
from glide_shared.routes import SlotIdRoute, SlotType

from tests.utils.ft_test_helpers import json_groupby_column
from tests.utils.utils import is_single_response


class TestCommandsUnitTests:
    def test_expiry_cmd_args(self):
        exp_sec = ExpirySet(ExpiryType.SEC, 5)
        assert exp_sec.get_cmd_args() == ["EX", "5"]

        exp_sec_timedelta = ExpirySet(ExpiryType.SEC, timedelta(seconds=5))
        assert exp_sec_timedelta.get_cmd_args() == ["EX", "5"]

        exp_millsec = ExpirySet(ExpiryType.MILLSEC, 5)
        assert exp_millsec.get_cmd_args() == ["PX", "5"]

        exp_millsec_timedelta = ExpirySet(ExpiryType.MILLSEC, timedelta(seconds=5))
        assert exp_millsec_timedelta.get_cmd_args() == ["PX", "5000"]

        exp_millsec_timedelta = ExpirySet(ExpiryType.MILLSEC, timedelta(seconds=5))
        assert exp_millsec_timedelta.get_cmd_args() == ["PX", "5000"]

        exp_unix_sec = ExpirySet(ExpiryType.UNIX_SEC, 1682575739)
        assert exp_unix_sec.get_cmd_args() == ["EXAT", "1682575739"]

        exp_unix_sec_datetime = ExpirySet(
            ExpiryType.UNIX_SEC,
            datetime(2023, 4, 27, 23, 55, 59, 342380, timezone.utc),
        )
        assert exp_unix_sec_datetime.get_cmd_args() == ["EXAT", "1682639759"]

        exp_unix_millisec = ExpirySet(ExpiryType.UNIX_MILLSEC, 1682586559964)
        assert exp_unix_millisec.get_cmd_args() == ["PXAT", "1682586559964"]

        exp_unix_millisec_datetime = ExpirySet(
            ExpiryType.UNIX_MILLSEC,
            datetime(2023, 4, 27, 23, 55, 59, 342380, timezone.utc),
        )
        assert exp_unix_millisec_datetime.get_cmd_args() == ["PXAT", "1682639759342"]

    def test_get_expiry_cmd_args(self):
        exp_sec = ExpiryGetEx(ExpiryTypeGetEx.SEC, 5)
        assert exp_sec.get_cmd_args() == ["EX", "5"]

        exp_sec_timedelta = ExpiryGetEx(ExpiryTypeGetEx.SEC, timedelta(seconds=5))
        assert exp_sec_timedelta.get_cmd_args() == ["EX", "5"]

        exp_millsec = ExpiryGetEx(ExpiryTypeGetEx.MILLSEC, 5)
        assert exp_millsec.get_cmd_args() == ["PX", "5"]

        exp_millsec_timedelta = ExpiryGetEx(
            ExpiryTypeGetEx.MILLSEC, timedelta(seconds=5)
        )
        assert exp_millsec_timedelta.get_cmd_args() == ["PX", "5000"]

        exp_millsec_timedelta = ExpiryGetEx(
            ExpiryTypeGetEx.MILLSEC, timedelta(seconds=5)
        )
        assert exp_millsec_timedelta.get_cmd_args() == ["PX", "5000"]

        exp_unix_sec = ExpiryGetEx(ExpiryTypeGetEx.UNIX_SEC, 1682575739)
        assert exp_unix_sec.get_cmd_args() == ["EXAT", "1682575739"]

        exp_unix_sec_datetime = ExpiryGetEx(
            ExpiryTypeGetEx.UNIX_SEC,
            datetime(2023, 4, 27, 23, 55, 59, 342380, timezone.utc),
        )
        assert exp_unix_sec_datetime.get_cmd_args() == ["EXAT", "1682639759"]

        exp_unix_millisec = ExpiryGetEx(ExpiryTypeGetEx.UNIX_MILLSEC, 1682586559964)
        assert exp_unix_millisec.get_cmd_args() == ["PXAT", "1682586559964"]

        exp_unix_millisec_datetime = ExpiryGetEx(
            ExpiryTypeGetEx.UNIX_MILLSEC,
            datetime(2023, 4, 27, 23, 55, 59, 342380, timezone.utc),
        )
        assert exp_unix_millisec_datetime.get_cmd_args() == ["PXAT", "1682639759342"]

        exp_persist = ExpiryGetEx(
            ExpiryTypeGetEx.PERSIST,
            None,
        )
        assert exp_persist.get_cmd_args() == ["PERSIST"]

    def test_expiry_raises_on_value_error(self):
        with pytest.raises(ValueError):
            ExpirySet(ExpiryType.SEC, 5.5)

    def test_expiry_equality(self):
        assert ExpirySet(ExpiryType.SEC, 2) == ExpirySet(ExpiryType.SEC, 2)
        assert ExpirySet(
            ExpiryType.UNIX_SEC,
            datetime(2023, 4, 27, 23, 55, 59, 342380, timezone.utc),
        ) == ExpirySet(
            ExpiryType.UNIX_SEC,
            datetime(2023, 4, 27, 23, 55, 59, 342380, timezone.utc),
        )

        assert not ExpirySet(ExpiryType.SEC, 1) == 1

    def test_is_single_response(self):
        assert is_single_response("This is a string value", "")
        assert is_single_response(["value", "value"], [""])
        assert not is_single_response(
            [["value", ["value"]], ["value", ["valued"]]], [""]
        )
        assert is_single_response(None, None)


class TestMigrateOptions:
    def test_no_options(self):
        assert MigrateOptions().to_args() == []

    def test_copy(self):
        assert MigrateOptions(copy=True).to_args() == ["COPY"]

    def test_replace(self):
        assert MigrateOptions(replace=True).to_args() == ["REPLACE"]

    def test_copy_and_replace(self):
        assert MigrateOptions(copy=True, replace=True).to_args() == ["COPY", "REPLACE"]

    def test_password(self):
        assert MigrateOptions(password="secret").to_args() == ["AUTH", "secret"]

    def test_username_and_password(self):
        assert MigrateOptions(username="user", password="secret").to_args() == [
            "AUTH2",
            "user",
            "secret",
        ]

    def test_all_options(self):
        assert MigrateOptions(
            copy=True, replace=True, username="user", password="secret"
        ).to_args() == ["COPY", "REPLACE", "AUTH2", "user", "secret"]


NX = ConditionalChange.ONLY_IF_DOES_NOT_EXIST
XX = ConditionalChange.ONLY_IF_EXISTS
FNX = HashFieldConditionalChange.ONLY_IF_NONE_EXIST
FXX = HashFieldConditionalChange.ONLY_IF_ALL_EXIST
EX_60 = ExpirySet(ExpiryType.SEC, 60)

HSETEX_FIELDS: Mapping[TEncodable, TEncodable] = {"field1": "value1"}
HSETEX_FIELDS_ARGS = ["FIELDS", "1", "field1", "value1"]

# Expected command arguments follow the HSETEX order: [NX | XX] [FNX | FXX] [expiry].
HSETEX_KEY_CONDITIONS = [(None, []), (NX, ["NX"]), (XX, ["XX"])]
HSETEX_FIELD_CONDITIONS = [(None, []), (FNX, ["FNX"]), (FXX, ["FXX"])]
HSETEX_EXPIRIES = [(None, []), (EX_60, ["EX", "60"])]


class TestHSetExArgs:
    @pytest.mark.parametrize("key_condition, key_args", HSETEX_KEY_CONDITIONS)
    @pytest.mark.parametrize("field_condition, field_args", HSETEX_FIELD_CONDITIONS)
    @pytest.mark.parametrize("expiry, expiry_args", HSETEX_EXPIRIES)
    def test_hsetex_args(
        self,
        key_condition,
        key_args,
        field_condition,
        field_args,
        expiry,
        expiry_args,
    ):
        assert _build_hsetex_args(
            "key",
            HSETEX_FIELDS,
            key_conditional_change=key_condition,
            field_conditional_change=field_condition,
            expiry=expiry,
        ) == ["key", *key_args, *field_args, *expiry_args, *HSETEX_FIELDS_ARGS]


class TestFtAggregateReducerUnitTests:

    def test_to_list(self):
        reducer = FtAggregateReducer.to_list("@color")
        assert reducer.to_args() == ["REDUCE", "TOLIST", "1", "@color"]

    def test_to_list_with_name(self):
        reducer = FtAggregateReducer.to_list("@color", name="colors")
        assert reducer.to_args() == [
            "REDUCE",
            "TOLIST",
            "1",
            "@color",
            "AS",
            "colors",
        ]

    def test_first_value_simple(self):
        reducer = FtAggregateReducer.first_value("@title")
        assert reducer.to_args() == ["REDUCE", "FIRST_VALUE", "1", "@title"]

    def test_first_value_by_default_order(self):
        reducer = FtAggregateReducer.first_value("@title", by="@price")
        assert reducer.to_args() == [
            "REDUCE",
            "FIRST_VALUE",
            "3",
            "@title",
            "BY",
            "@price",
        ]

    def test_first_value_by_explicit_asc(self):
        reducer = FtAggregateReducer.first_value(
            "@title", by="@price", order=OrderBy.ASC
        )
        assert reducer.to_args() == [
            "REDUCE",
            "FIRST_VALUE",
            "4",
            "@title",
            "BY",
            "@price",
            "ASC",
        ]

    def test_first_value_by_explicit_desc_with_name(self):
        reducer = FtAggregateReducer.first_value(
            "@title", by="@price", order=OrderBy.DESC, name="most_expensive"
        )
        assert reducer.to_args() == [
            "REDUCE",
            "FIRST_VALUE",
            "4",
            "@title",
            "BY",
            "@price",
            "DESC",
            "AS",
            "most_expensive",
        ]

    def test_first_value_order_without_by_raises(self):
        with pytest.raises(ValueError):
            FtAggregateReducer.first_value("@title", order=OrderBy.DESC)

    def test_random_sample(self):
        reducer = FtAggregateReducer.random_sample("@score", 5)
        assert reducer.to_args() == ["REDUCE", "RANDOM_SAMPLE", "2", "@score", "5"]

    def test_random_sample_with_name(self):
        reducer = FtAggregateReducer.random_sample("@score", 5, name="sample")
        assert reducer.to_args() == [
            "REDUCE",
            "RANDOM_SAMPLE",
            "2",
            "@score",
            "5",
            "AS",
            "sample",
        ]

    def test_random_sample_zero_size(self):
        reducer = FtAggregateReducer.random_sample("@score", 0)
        assert reducer.to_args() == ["REDUCE", "RANDOM_SAMPLE", "2", "@score", "0"]

    def test_count_distinctish(self):
        reducer = FtAggregateReducer.count_distinctish("@user")
        assert reducer.to_args() == ["REDUCE", "COUNT_DISTINCTISH", "1", "@user"]

    def test_count_distinctish_with_name(self):
        reducer = FtAggregateReducer.count_distinctish("@user", name="unique_users")
        assert reducer.to_args() == [
            "REDUCE",
            "COUNT_DISTINCTISH",
            "1",
            "@user",
            "AS",
            "unique_users",
        ]

    def test_quantile(self):
        reducer = FtAggregateReducer.quantile("@latency", 0.95)
        assert reducer.to_args() == ["REDUCE", "QUANTILE", "2", "@latency", "0.95"]

    def test_quantile_with_name(self):
        reducer = FtAggregateReducer.quantile("@latency", 0.5, name="median")
        assert reducer.to_args() == [
            "REDUCE",
            "QUANTILE",
            "2",
            "@latency",
            "0.5",
            "AS",
            "median",
        ]

    @pytest.mark.parametrize(
        "quantile, expected",
        [
            (0.0, "0"),
            (1.0, "1"),
            (1e-7, "0.0000001"),
        ],
    )
    def test_quantile_is_emitted_as_plain_decimal(self, quantile, expected):
        reducer = FtAggregateReducer.quantile("@latency", quantile)
        assert reducer.to_args()[4] == expected

    def test_quantile_ignores_decimal_context(self):
        with localcontext() as ctx:
            ctx.prec = 1
            ctx.traps[Inexact] = True
            reducer = FtAggregateReducer.quantile("@latency", 0.95)
        assert reducer.to_args()[4] == "0.95"

    @pytest.mark.parametrize("quantile", [-0.1, 1.1, float("nan")])
    def test_quantile_out_of_range_raises(self, quantile):
        with pytest.raises(ValueError, match="quantile must be between 0 and 1"):
            FtAggregateReducer.quantile("@latency", quantile)

    def test_name_empty_string_is_not_omitted(self):
        reducer = FtAggregateReducer("COUNT", [], name="")
        assert reducer.to_args() == ["REDUCE", "COUNT", "0", "AS", ""]

    def test_name_none_is_omitted(self):
        reducer = FtAggregateReducer("COUNT", [], name=None)
        assert reducer.to_args() == ["REDUCE", "COUNT", "0"]


class TestFtSearchOptionsInKeys:

    def test_in_keys_absent_by_default(self):
        assert "INKEYS" not in FtSearchOptions().to_args()

    def test_in_keys_populated(self):
        args = FtSearchOptions(in_keys=["key1", "key2", "key3"]).to_args()
        assert args == ["INKEYS", "3", "key1", "key2", "key3"]

    def test_in_keys_empty_list(self):
        args = FtSearchOptions(in_keys=[]).to_args()
        assert args == ["INKEYS", "0"]

    def test_in_keys_combined_with_other_options(self):
        args = FtSearchOptions(in_keys=["key1"], nocontent=True, dialect=2).to_args()
        assert args == ["NOCONTENT", "INKEYS", "1", "key1", "DIALECT", "2"]


class TestFtSearchOptionsScoring:

    def test_with_scores_absent_by_default(self):
        assert "WITHSCORES" not in FtSearchOptions().to_args()

    def test_with_scores_emits_flag(self):
        args = FtSearchOptions(with_scores=True).to_args()
        assert "WITHSCORES" in args

    def test_scorer_emits_keyword_and_value(self):
        args = FtSearchOptions(scorer="BM25STD").to_args()
        assert args == ["SCORER", "BM25STD"]

    def test_with_scores_and_scorer_combined(self):
        args = FtSearchOptions(with_scores=True, scorer="BM25STD").to_args()
        assert args == ["WITHSCORES", "SCORER", "BM25STD"]

    def test_count_maps_to_limit_0_0_not_count_keyword(self):
        args = FtSearchOptions(count=True).to_args()
        assert "COUNT" not in args
        assert args == ["LIMIT", "0", "0"]

    def test_count_and_limit_are_mutually_exclusive(self):
        with pytest.raises(ValueError):
            FtSearchOptions(count=True, limit=FtSearchLimit(0, 5)).to_args()

    def test_count_absent_by_default(self):
        assert "LIMIT" not in FtSearchOptions().to_args()
        assert "COUNT" not in FtSearchOptions().to_args()


class TestFtAggregateOptionsScoring:

    def test_add_scores_absent_by_default(self):
        assert "ADDSCORES" not in FtAggregateOptions().to_args()

    def test_add_scores_emits_flag(self):
        args = FtAggregateOptions(add_scores=True).to_args()
        assert "ADDSCORES" in args

    def test_scorer_emits_keyword_and_value(self):
        args = FtAggregateOptions(scorer="BM25STD").to_args()
        assert args == ["SCORER", "BM25STD"]

    def test_add_scores_and_scorer_combined_after_other_clauses(self):
        args = FtAggregateOptions(
            add_scores=True, scorer="BM25STD", loadFields=["price"]
        ).to_args()
        assert args == ["LOAD", "1", "price", "ADDSCORES", "SCORER", "BM25STD"]


class TestFtAggregateOptionsWithCursor:

    def test_with_cursor_absent_by_default(self):
        assert "WITHCURSOR" not in FtAggregateOptions().to_args()

    def test_with_cursor_bare(self):
        args = FtAggregateOptions(with_cursor=FtWithCursor()).to_args()
        assert args == ["WITHCURSOR"]

    def test_with_cursor_count_and_maxidle(self):
        args = FtAggregateOptions(
            with_cursor=FtWithCursor(count=10, maxidle=5000)
        ).to_args()
        assert args == ["WITHCURSOR", "COUNT", "10", "MAXIDLE", "5000"]

    def test_with_cursor_combined_with_load_and_scoring(self):
        args = FtAggregateOptions(
            loadFields=["price"],
            add_scores=True,
            with_cursor=FtWithCursor(count=5),
        ).to_args()
        assert args == [
            "LOAD",
            "1",
            "price",
            "ADDSCORES",
            "WITHCURSOR",
            "COUNT",
            "5",
        ]


class TestLoadFieldArgs:
    def test_without_alias_emits_field_identifier_only(self):
        assert LoadField("price").to_args() == ["price"]

    def test_with_alias_emits_as_clause(self):
        assert LoadField("price", "cost").to_args() == ["price", "AS", "cost"]


class TestFtHybridSearchArm:

    def test_bare_query(self):
        assert FtHybridSearchArm("hello").to_args() == ["SEARCH", "hello"]

    def test_scorer(self):
        args = FtHybridSearchArm("hello", scorer="BM25STD").to_args()
        assert args == ["SEARCH", "hello", "SCORER", "BM25STD"]

    def test_yield_score_as(self):
        args = FtHybridSearchArm("hello", yield_score_as="ss").to_args()
        assert args == ["SEARCH", "hello", "YIELD_SCORE_AS", "ss"]

    def test_scorer_and_yield_score_as_combined(self):
        args = FtHybridSearchArm(
            "hello", scorer="BM25STD", yield_score_as="ss"
        ).to_args()
        assert args == [
            "SEARCH",
            "hello",
            "SCORER",
            "BM25STD",
            "YIELD_SCORE_AS",
            "ss",
        ]


class TestStreamBytesLikeArgs:
    """Stream options must send bytes-like IDs verbatim, not their Python repr."""

    def test_trim_by_min_id_str_threshold(self):
        assert TrimByMinId(True, "0-1").to_args() == ["MINID", "=", "0-1"]

    @pytest.mark.parametrize(
        "threshold",
        [
            b"100-0000",
            bytearray(b"100-0000"),
            memoryview(b"100-0000"),
            memoryview(b"100-0000").cast("I"),
        ],
        ids=["bytes", "bytearray", "memoryview", "memoryview-cast"],
    )
    def test_trim_by_min_id_bytes_like_threshold(self, threshold: TEncodable):
        args = TrimByMinId(False, threshold, limit=5).to_args()
        assert args == ["MINID", "~", b"100-0000", "LIMIT", "5"]
        assert isinstance(args[2], bytes)

    def test_trim_by_max_len_int_threshold(self):
        assert TrimByMaxLen(True, 10).to_args() == ["MAXLEN", "=", "10"]

    def test_exclusive_id_bound_str(self):
        assert ExclusiveIdBound("0-1").to_arg() == "(0-1"
        assert ExclusiveIdBound.from_timestamp(5).to_arg() == "(5"

    @pytest.mark.parametrize(
        "stream_id",
        [b"0-1", bytearray(b"0-1"), memoryview(b"0-1")],
        ids=["bytes", "bytearray", "memoryview"],
    )
    def test_exclusive_id_bound_bytes_like(self, stream_id: TEncodable):
        assert ExclusiveIdBound(stream_id).to_arg() == b"(0-1"


class TestFtHybridVsimArm:

    def test_param_reference_vector_used_directly(self):
        args = FtHybridVsimArm("vec", "$myvec").to_args()
        assert args == ["VSIM", "@vec", "$myvec"]

    def test_raw_bytes_vector_requires_generated_param_name(self):
        args = FtHybridVsimArm("vec", b"rawbytes").to_args(
            generated_param_name="$generated"
        )
        assert args == ["VSIM", "@vec", "$generated"]

    @pytest.mark.parametrize(
        "field",
        [b"vec", bytearray(b"vec"), memoryview(b"vec")],
        ids=["bytes", "bytearray", "memoryview"],
    )
    def test_bytes_like_field_is_prefixed_as_bytes(self, field: TEncodable):
        args = FtHybridVsimArm(field, "$myvec").to_args()
        assert args == ["VSIM", b"@vec", "$myvec"]

    def test_is_param_reference_detects_dollar_prefixed_string(self):
        assert FtHybridVsimArm("vec", "$myvec").is_param_reference()
        assert not FtHybridVsimArm("vec", "notaparam").is_param_reference()

    def test_is_param_reference_treats_bytes_as_always_raw_vector_data(self):
        packed_vector_starting_with_dollar_byte = struct.pack(
            "2f", 1.0000042915344238, 1.0
        )
        assert packed_vector_starting_with_dollar_byte.startswith(b"$")
        assert not FtHybridVsimArm(
            "vec", packed_vector_starting_with_dollar_byte
        ).is_param_reference()
        assert not FtHybridVsimArm("vec", b"$myvec").is_param_reference()
        assert not FtHybridVsimArm("vec", bytearray(b"$myvec")).is_param_reference()
        assert not FtHybridVsimArm("vec", b"rawbytes").is_param_reference()

    def test_to_args_requires_generated_param_name_for_raw_bytes_starting_with_dollar(
        self,
    ):
        packed_vector_starting_with_dollar_byte = struct.pack(
            "2f", 1.0000042915344238, 1.0
        )
        with pytest.raises(ValueError):
            FtHybridVsimArm("vec", packed_vector_starting_with_dollar_byte).to_args()
        args = FtHybridVsimArm("vec", packed_vector_starting_with_dollar_byte).to_args(
            generated_param_name="$generated"
        )
        assert args == ["VSIM", "@vec", "$generated"]

    def test_knn_block_omitted_when_no_knn_sub_args_given(self):
        args = FtHybridVsimArm("vec", "$q").to_args()
        assert "KNN" not in args

    def test_k_emits_knn_block(self):
        args = FtHybridVsimArm("vec", "$q", k=5).to_args()
        assert args == ["VSIM", "@vec", "$q", "KNN", "2", "K", "5"]

    def test_k_and_ef_runtime(self):
        args = FtHybridVsimArm("vec", "$q", k=5, ef_runtime=100).to_args()
        assert args == [
            "VSIM",
            "@vec",
            "$q",
            "KNN",
            "4",
            "K",
            "5",
            "EF_RUNTIME",
            "100",
        ]

    def test_ef_runtime_rejected_with_adhoc_filter_policy(self):
        with pytest.raises(ValueError):
            FtHybridVsimArm(
                "vec",
                "$q",
                ef_runtime=100,
                filter=FtHybridVsimFilter(
                    "@title:hello", policy=HybridFilterPolicy.ADHOC
                ),
            )

    def test_ef_runtime_allowed_with_batches_filter_policy(self):
        args = FtHybridVsimArm(
            "vec",
            "$q",
            ef_runtime=100,
            filter=FtHybridVsimFilter(
                "@title:hello", policy=HybridFilterPolicy.BATCHES
            ),
        ).to_args()
        assert "EF_RUNTIME" in args

    def test_ef_runtime_allowed_with_unfiltered_vsim(self):
        args = FtHybridVsimArm("vec", "$q", ef_runtime=100).to_args()
        assert "EF_RUNTIME" in args

    def test_yield_score_as_after_knn_block(self):
        args = FtHybridVsimArm("vec", "$q", k=5, yield_score_as="vs").to_args()
        assert args == [
            "VSIM",
            "@vec",
            "$q",
            "KNN",
            "2",
            "K",
            "5",
            "YIELD_SCORE_AS",
            "vs",
        ]

    def test_filter_appended_after_yield_score_as(self):
        args = FtHybridVsimArm(
            "vec",
            "$q",
            yield_score_as="vs",
            filter=FtHybridVsimFilter("@title:hello"),
        ).to_args()
        assert args == [
            "VSIM",
            "@vec",
            "$q",
            "YIELD_SCORE_AS",
            "vs",
            "FILTER",
            "@title:hello",
        ]


class TestFtHybridVsimFilter:

    def test_bare_expression_uses_uncounted_extension_form(self):
        args = FtHybridVsimFilter("@title:hello").to_args()
        assert args == ["FILTER", "@title:hello"]

    def test_policy_forces_counted_form(self):
        args = FtHybridVsimFilter(
            "@title:hello", policy=HybridFilterPolicy.ADHOC
        ).to_args()
        assert args == ["FILTER", "3", "@title:hello", "POLICY", "ADHOC"]

    def test_policy_batches_forces_counted_form(self):
        args = FtHybridVsimFilter(
            "@title:hello", policy=HybridFilterPolicy.BATCHES
        ).to_args()
        assert args == ["FILTER", "3", "@title:hello", "POLICY", "BATCHES"]


class TestFtHybridCombine:

    def test_rrf_bare(self):
        assert FtHybridCombine.RRF().to_args() == ["COMBINE", "RRF", "0"]

    def test_rrf_with_constant(self):
        args = FtHybridCombine.RRF(constant=60).to_args()
        assert args == ["COMBINE", "RRF", "2", "CONSTANT", "60"]

    def test_rrf_negative_constant_rejected(self):
        with pytest.raises(ValueError):
            FtHybridCombine.RRF(constant=-1)

    def test_rrf_with_window_and_yield_score_as(self):
        args = FtHybridCombine.RRF(window=50, yield_score_as="fused").to_args()
        assert args == [
            "COMBINE",
            "RRF",
            "4",
            "WINDOW",
            "50",
            "YIELD_SCORE_AS",
            "fused",
        ]

    def test_linear_bare_defaults_both_server_side(self):
        assert FtHybridCombine.Linear().to_args() == ["COMBINE", "LINEAR", "0"]

    def test_linear_with_both_weights(self):
        args = FtHybridCombine.Linear(alpha=0.5, beta=0.5).to_args()
        assert args == [
            "COMBINE",
            "LINEAR",
            "4",
            "ALPHA",
            "0.5",
            "BETA",
            "0.5",
        ]

    def test_linear_one_weight_without_the_other_rejected(self):
        with pytest.raises(ValueError):
            FtHybridCombine.Linear(alpha=0.5)
        with pytest.raises(ValueError):
            FtHybridCombine.Linear(beta=0.5)

    def test_function_requires_expr(self):
        args = FtHybridCombine.Function("@ss + @vs").to_args()
        assert args == ["COMBINE", "FUNCTION", "2", "EXPR", "@ss + @vs"]

    def test_function_with_window(self):
        args = FtHybridCombine.Function("@ss + @vs", window=1000).to_args()
        assert args == [
            "COMBINE",
            "FUNCTION",
            "4",
            "EXPR",
            "@ss + @vs",
            "WINDOW",
            "1000",
        ]


class TestFtHybridOptions:

    def test_empty_options_emits_nothing(self):
        assert FtHybridOptions().to_args() == []

    def test_load_all(self):
        assert FtHybridOptions(load_all=True).to_args() == ["LOAD", "*"]

    def test_load_fields(self):
        args = FtHybridOptions(load_fields=["title", "price"]).to_args()
        assert args == ["LOAD", "2", "title", "price"]

    def test_local_only_emitted_first_regardless_of_field_order(self):
        args = FtHybridOptions(
            local_only=True, load_fields=["title"], dialect=2
        ).to_args()
        assert args == ["LOCALONLY", "LOAD", "1", "title", "DIALECT", "2"]

    def test_with_cursor(self):
        args = FtHybridOptions(with_cursor=FtWithCursor(count=5)).to_args()
        assert args == ["WITHCURSOR", "COUNT", "5"]

    def test_params(self):
        args = FtHybridOptions(params={"q": "value"}).to_args()
        assert args == ["PARAMS", "2", "q", "value"]

    def test_generated_vsim_param_merged_with_caller_params(self):
        args = FtHybridOptions(params={"other": "x"}).to_args(
            generated_vsim_param={"generated123": b"rawbytes"}
        )
        assert args[0] == "PARAMS"
        assert args[1] == "4"
        pairs = dict(zip(args[2::2], args[3::2]))
        assert pairs == {"other": "x", "generated123": b"rawbytes"}

    def test_generated_vsim_param_name_collision_raises(self):
        with pytest.raises(ValueError):
            FtHybridOptions(params={"q": "caller value"}).to_args(
                generated_vsim_param={"q": b"generated value"}
            )

    def test_timeout(self):
        args = FtHybridOptions(timeout=100).to_args()
        assert args == ["TIMEOUT", "100"]

    def test_clauses_applied_in_order(self):
        from glide_shared.commands.server_modules.ft_options.ft_aggregate_options import (
            FtAggregateLimit,
        )

        args = FtHybridOptions(clauses=[FtAggregateLimit(0, 10)]).to_args()
        assert args == ["LIMIT", "0", "10"]

    def test_params_emitted_before_clauses(self):
        from glide_shared.commands.server_modules.ft_options.ft_aggregate_options import (
            FtAggregateFilter,
        )

        args = FtHybridOptions(
            clauses=[FtAggregateFilter("@price>0")], params={"q": "value"}
        ).to_args()
        assert args == ["PARAMS", "2", "q", "value", "FILTER", "@price>0"]

    def test_local_only_params_and_clauses_order(self):
        from glide_shared.commands.server_modules.ft_options.ft_aggregate_options import (
            FtAggregateLimit,
        )

        args = FtHybridOptions(
            local_only=True,
            load_fields=["title"],
            params={"q": "value"},
            clauses=[FtAggregateLimit(0, 10)],
        ).to_args()
        assert args == [
            "LOCALONLY",
            "LOAD",
            "1",
            "title",
            "PARAMS",
            "2",
            "q",
            "value",
            "LIMIT",
            "0",
            "10",
        ]


class TestFtCreateOptionsScoreField:

    def test_score_field_absent_by_default(self):
        assert "SCORE_FIELD" not in FtCreateOptions().to_args()

    def test_score_field_emits_before_schema_position(self):
        args = FtCreateOptions(filter="@price>0", score_field="price").to_args()
        assert args == ["FILTER", "@price>0", "SCORE_FIELD", "price"]


class TestFtCreateOptionsFilter:
    def test_empty_filter_raises(self):
        with pytest.raises(ValueError, match="filter cannot be empty"):
            FtCreateOptions(filter="").to_args()


class TestJsonGroupbyColumnCompatHelper:
    def test_json_groupby_column_before_alias_level_returns_json_path(self):
        assert json_groupby_column("$.c", "c", "1.0.0") == "$.c"
        assert json_groupby_column("$.c", "c", "1.2.1") == "$.c"

    def test_json_groupby_column_from_alias_level_returns_alias(self):
        assert json_groupby_column("$.c", "c", "1.3.0") == "c"
        assert json_groupby_column("$.c", "c", "1.3.1") == "c"
        assert json_groupby_column("$.c", "c", "2.0.0") == "c"

    def test_json_groupby_column_rejects_non_version_string(self):
        with pytest.raises(ValueError):
            json_groupby_column("$.c", "c", "not-a-version")

    def test_json_groupby_column_release_candidate_below_release_returns_json_path(
        self,
    ):
        assert json_groupby_column("$.c", "c", "1.3.0-rc1") == "$.c"
        assert json_groupby_column("$.c", "c", "1.2.1-rc1") == "$.c"


class TestZeroValuedArgsAreForwarded:
    """
    A legal numeric 0 must reach the wire. Option/argument builders must test `is not None`
    rather than truthiness, otherwise 0 is silently dropped and the server runs a different
    command (e.g. `ZPOPMIN k 0` becomes `ZPOPMIN k`, which pops and removes a member).
    """

    @pytest.mark.parametrize(
        "expiry_type, cmd_arg",
        [
            (ExpiryType.SEC, "EX"),
            (ExpiryType.MILLSEC, "PX"),
            (ExpiryType.UNIX_SEC, "EXAT"),
            (ExpiryType.UNIX_MILLSEC, "PXAT"),
        ],
    )
    def test_expiry_set_zero(self, expiry_type: ExpiryType, cmd_arg: str):
        assert ExpirySet(expiry_type, 0).get_cmd_args() == [cmd_arg, "0"]

    @pytest.mark.parametrize(
        "expiry_type, cmd_arg",
        [
            (ExpiryTypeGetEx.SEC, "EX"),
            (ExpiryTypeGetEx.MILLSEC, "PX"),
            (ExpiryTypeGetEx.UNIX_SEC, "EXAT"),
            (ExpiryTypeGetEx.UNIX_MILLSEC, "PXAT"),
        ],
    )
    def test_expiry_get_ex_zero(self, expiry_type: ExpiryTypeGetEx, cmd_arg: str):
        assert ExpiryGetEx(expiry_type, 0).get_cmd_args() == [cmd_arg, "0"]

    def test_valueless_expiry_types_still_have_no_value(self):
        assert ExpirySet(ExpiryType.KEEP_TTL, None).get_cmd_args() == ["KEEPTTL"]
        assert ExpiryGetEx(ExpiryTypeGetEx.PERSIST, None).get_cmd_args() == ["PERSIST"]

    def test_offset_options_end_zero(self):
        assert OffsetOptions(0, 0).to_args() == ["0", "0"]
        assert OffsetOptions(0, 0, BitmapIndexType.BIT).to_args() == ["0", "0", "BIT"]
        # `end` is still optional.
        assert OffsetOptions(1).to_args() == ["1"]

    def test_stream_claim_options_zero(self):
        assert StreamClaimOptions(idle=0).to_args() == ["IDLE", "0"]
        assert StreamClaimOptions(idle_unix_time=0).to_args() == ["TIME", "0"]
        assert StreamClaimOptions(retry_count=0).to_args() == ["RETRYCOUNT", "0"]
        assert StreamClaimOptions().to_args() == []

    def test_ft_search_timeout_zero(self):
        args = FtSearchOptions(timeout=0).to_args()
        assert args[args.index("TIMEOUT") + 1] == "0"
        assert "TIMEOUT" not in FtSearchOptions().to_args()

    def test_ft_aggregate_timeout_zero(self):
        assert FtAggregateOptions(timeout=0).to_args() == ["TIMEOUT", "0"]
        assert FtAggregateOptions().to_args() == []

    def test_ft_aggregate_sort_by_max_zero(self):
        sort_by = FtAggregateSortBy([FtAggregateSortProperty("@a", OrderBy.ASC)], max=0)
        assert sort_by.to_args()[-2:] == ["MAX", "0"]
        no_max = FtAggregateSortBy([FtAggregateSortProperty("@a", OrderBy.ASC)])
        assert "MAX" not in no_max.to_args()

    def test_json_get_options_empty_strings(self):
        assert JsonGetOptions(indent="", newline="", space="").get_options() == [
            "INDENT",
            "",
            "NEWLINE",
            "",
            "SPACE",
            "",
        ]
        assert JsonGetOptions().get_options() == []

    @pytest.mark.parametrize("command", ["zpopmin", "zpopmax"])
    def test_batch_zpop_count_zero(self, command: str):
        batch = Batch(is_atomic=False)
        getattr(batch, command)("key", 0)
        getattr(batch, command)("key")
        getattr(batch, command)("key", 2)
        assert [cmd[1] for cmd in batch.commands] == [
            ["key", "0"],
            ["key"],
            ["key", "2"],
        ]


class TestSlotIdRoute:
    @pytest.mark.parametrize("slot_id", [0, 16383])
    def test_accepts_slot_ids_in_range(self, slot_id: int):
        assert SlotIdRoute(SlotType.PRIMARY, slot_id).slot_id == slot_id

    @pytest.mark.parametrize("slot_id", [-1, 16384])
    def test_rejects_out_of_range_slot_ids(self, slot_id: int):
        with pytest.raises(
            RequestError,
            match=rf"^Invalid slot ID: {slot_id}\. Slot ID must be between 0 and 16383$",
        ) as excinfo:
            SlotIdRoute(SlotType.PRIMARY, slot_id)
        assert excinfo.type is RequestError
