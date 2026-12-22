# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Decodes glide-core's shared graph reply fixtures with the Python converter,
so it can't drift from core's tagged form or from the other bindings."""

import dataclasses
import json
import math
from pathlib import Path
from typing import Any

import pytest
from glide_shared.commands.server_modules.graph import (
    GraphResult,
    _decode_query_reply,
    _GraphRequest,
)
from glide_shared.exceptions import RequestError
from glide_shared.request_type import RequestType

FIXTURES = (
    Path(__file__).resolve().parents[2] / "glide-core" / "tests" / "graph_fixtures"
)


def _load_fixtures() -> dict:
    # Every fixture file, so one added for a new value type reaches this decoder
    # without a change here.
    files = sorted(FIXTURES.glob("*.json"))
    assert files, f"no graph fixtures in {FIXTURES}"
    merged: dict = {"cases": [], "tagged_errors": []}
    for path in files:
        data = json.loads(path.read_text(encoding="utf-8"))
        for key in merged:
            merged[key] += [
                {**case, "name": f"{path.stem}/{case['name']}"}
                for case in data.get(key, [])
            ]
    return merged


CASES = _load_fixtures()


def to_python(typed: Any) -> Any:
    """A fixture value as the FFI hands it to Python: bulk strings as bytes,
    maps as dicts."""
    ((kind, value),) = typed.items()
    if kind == "nil":
        return None
    if kind == "bulk":
        return value.encode()
    if kind == "double":
        # A non-finite double is "inf", "-inf" or "nan", which float() reads.
        return float(value)
    if kind in ("int", "bool", "simple"):
        return value
    if kind == "array":
        return [to_python(v) for v in value]
    if kind == "map":
        return {to_python(k): to_python(v) for k, v in value}
    raise AssertionError(f"unknown typed value kind {kind}")


def same(actual: Any, expected: Any) -> bool:
    """Equal values of the same types: 1 and 1.0 and True differ here. An
    expected non-finite double is {"double": "inf"} (or "-inf", "nan")."""
    if isinstance(expected, dict) and set(expected) == {"double"}:
        expected = float(expected["double"])
        if math.isnan(expected):
            return isinstance(actual, float) and math.isnan(actual)
    if type(actual) is not type(expected):
        return False
    if isinstance(actual, list):
        return len(actual) == len(expected) and all(
            same(a, e) for a, e in zip(actual, expected)
        )
    if isinstance(actual, dict):
        # The expected JSON doesn't keep key order; the test below checks it.
        return set(actual) == set(expected) and all(
            same(actual[k], expected[k]) for k in actual
        )
    return actual == expected


@pytest.mark.parametrize("case", CASES["cases"], ids=lambda c: c["name"])
def test_graph_fixture_decodes_to_its_expected_value(case):
    result = _decode_query_reply(to_python(case["tagged"]))
    expected = case["expected"]
    assert result.columns == expected["columns"]
    assert same(result.rows, expected["rows"]), result.rows
    assert same(list(result), expected["rows"])
    assert same(
        result.as_dicts(),
        [dict(zip(expected["columns"], row)) for row in expected["rows"]],
    )
    stats = expected.get("statistics")
    if stats:
        # Every key the case lists, by its name in the tagged form.
        for key, value in stats.items():
            assert getattr(result.statistics, key) == value, key
            assert type(getattr(result.statistics, key)) is type(value), key
        assert all(isinstance(line, str) for line in result.statistics.lines)


@pytest.mark.parametrize("case", CASES["tagged_errors"], ids=lambda c: c["name"])
def test_graph_fixture_tagged_error(case):
    with pytest.raises(RequestError, match=case["error"]):
        _decode_query_reply(to_python(case["tagged"]))


def test_graph_maps_keep_the_server_key_order():
    # RETURN {b: 1, a: 'c', ...}: the server and core keep insertion order.
    (case,) = [c for c in CASES["cases"] if c["name"].endswith("/collections")]
    m = _decode_query_reply(to_python(case["tagged"])).rows[0][2]
    assert list(m) == ["b", "a", "n"]


def statistics(**values: Any) -> dict:
    """A statistics map as core sends it: every key, with its type."""
    raw: dict = {key.encode(): 0 for key in _COUNTER_NAMES}
    raw[b"cached_execution"] = False
    raw[b"internal_execution_time"] = 0.0
    raw[b"lines"] = []
    raw.update({key.encode(): value for key, value in values.items()})
    return raw


_COUNTER_NAMES = (
    "labels_added",
    "labels_removed",
    "nodes_created",
    "nodes_deleted",
    "properties_set",
    "properties_removed",
    "relationships_created",
    "relationships_deleted",
    "indices_created",
    "indices_deleted",
)


def test_graph_rows_are_converted_in_place_when_decoded():
    # Each row is converted where it sits in the reply, and the result holds
    # only the converted values: no undecoded reply, one state.
    raw_rows = [[[3, 1], [2, b"a"]], [[6, [[5, 0.5]]], [10, {b"k": [1, None]}]]]
    result = _decode_query_reply([1, [b"x", b"y"], raw_rows, statistics()])
    assert result.rows is raw_rows
    assert raw_rows == [[1, "a"], [[0.5], {"k": None}]]
    assert list(result) == raw_rows
    assert GraphResult.__slots__ == ("columns", "rows", "statistics")


def test_graph_unknown_tag_fails_the_call_naming_its_position():
    # The error comes from the query call, not from reading the rows later.
    with pytest.raises(
        RequestError, match="graph row 2, column 1: unknown graph value tag 99"
    ) as raised:
        _decode_query_reply(
            [1, [b"user_secret_column"], [[[3, 1]], [[99, None]]], statistics()]
        )
    assert "user_secret_column" not in str(raised.value)


def test_graph_result_is_truthy_without_rows():
    # A write that returned no rows still changed the graph.
    result = _decode_query_reply([1, [], [], statistics(nodes_created=2)])
    assert result
    assert len(result.rows) == 0
    with pytest.raises(TypeError):
        len(result)  # type: ignore[arg-type]
    assert repr(result) == "GraphResult(columns=[], rows=0)"


@pytest.mark.parametrize(
    "reply",
    [
        None,
        5,
        [1, [], []],
        [1, [], [], {}, None],
        # Columns: not a list of bytes.
        [1, "user_secret", [], statistics()],
        [1, b"user_secret", [], statistics()],
        [1, ["user_secret"], [], statistics()],
        [1, [5], [], statistics()],
        [1, [b"\xff"], [], statistics()],
        # Statistics: a missing key, `str` keys, not a map, a line not bytes.
        [1, [], [], {b"lines": []}],
        [1, [], [], {k.decode(): v for k, v in statistics().items()}],
        [1, [], [], 5],
        [1, [], [], statistics(lines=["user_secret"])],
        # Rows and cells of a shape core never sends.
        [1, [b"c"], 5, statistics()],
        [1, [b"c"], [5], statistics()],
        [1, [b"c"], [[5]], statistics()],
        [1, [b"c"], [[[3]]], statistics()],
        [1, [b"c"], [[[3, 1, 2]]], statistics()],
        # A string payload that isn't bytes, or isn't UTF-8.
        [1, [b"c"], [[[2, "user_secret"]]], statistics()],
        [1, [b"c"], [[[2, b"user_secret\xff"]]], statistics()],
        # A list or map payload of the wrong shape.
        [1, [b"c"], [[[6, 5]]], statistics()],
        [1, [b"c"], [[[6, [5]]]], statistics()],
        [1, [b"c"], [[[10, []]]], statistics()],
        [1, [b"c"], [[[10, {"user_secret": [3, 1]}]]], statistics()],
        # A tag that isn't an integer isn't echoed as an unknown tag.
        [1, [b"c"], [[[b"user_secret", None]]], statistics()],
    ],
)
def test_graph_malformed_reply_is_one_request_error(reply):
    with pytest.raises(RequestError) as raised:
        _decode_query_reply(reply)
    assert str(raised.value) == "malformed graph reply"
    assert raised.value.__context__ is None
    assert raised.value.__cause__ is None


def test_graph_statistics_read_as_core_sends_them():
    raw = statistics(
        nodes_created=2,
        cached_execution=True,
        internal_execution_time=0.25,
        lines=[b"Nodes created: 2"],
    )
    # A key this client doesn't know is ignored.
    raw[b"a_later_key"] = 7
    stats = _decode_query_reply([1, [], [], raw]).statistics
    assert stats.nodes_created == 2
    assert stats.labels_added == 0
    assert stats.cached_execution is True
    assert stats.internal_execution_time == 0.25
    assert stats.lines == ["Nodes created: 2"]


def test_graph_request_is_built_only_for_graph_queries():
    query = _GraphRequest.query(b"g", "RETURN 1")
    assert (query.request_type, query.args) == (
        RequestType.GraphQuery,
        [b"g", "RETURN 1"],
    )
    ro = _GraphRequest.ro_query("g", "RETURN 1")
    assert (ro.request_type, ro.args) == (RequestType.GraphRoQuery, ["g", "RETURN 1"])
    with pytest.raises(ValueError, match="not a graph request type"):
        _GraphRequest(RequestType.FlushAll, ["g", "RETURN 1"])
    with pytest.raises(ValueError, match="not a graph request type"):
        dataclasses.replace(query, request_type=RequestType.FlushAll)
    with pytest.raises(dataclasses.FrozenInstanceError):
        query.request_type = RequestType.FlushAll  # type: ignore[misc]
    with pytest.raises(dataclasses.FrozenInstanceError):
        query.args = ["g", "RETURN 2"]  # type: ignore[misc]


def test_graph_format_version_must_be_the_integer_one():
    for version in (True, 1.0, b"1"):
        with pytest.raises(RequestError, match="^malformed graph reply$"):
            _decode_query_reply([version, [], [], statistics()])
    with pytest.raises(RequestError, match="graph reply format 2;"):
        _decode_query_reply([2, [], [], statistics()])


def test_graph_non_integer_format_version_is_not_echoed():
    for version in (b"user_secret_value", [b"user_secret_value"], "user_secret_value"):
        with pytest.raises(RequestError) as raised:
            _decode_query_reply([version, [], [], statistics()])
        assert "user_secret_value" not in str(raised.value)
