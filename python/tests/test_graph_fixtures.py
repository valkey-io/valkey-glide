# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Decodes glide-core's shared graph reply fixtures with the Python converter,
so it can't drift from core's tagged form or from the other bindings."""

import dataclasses
import gc
import json
import math
from pathlib import Path
from typing import Any

import pytest
from glide_shared.commands.server_modules.graph import (
    _decode_query_reply,
    _GraphRequest,
    _value,
)
from glide_shared.exceptions import RequestError
from glide_shared.request_type import RequestType

FIXTURES = (
    Path(__file__).resolve().parents[2]
    / "glide-core"
    / "tests"
    / "graph_fixtures"
    / "query_plain_values.json"
)
CASES = json.loads(FIXTURES.read_text(encoding="utf-8"))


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
    assert len(result) == len(expected["rows"])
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
        result = _decode_query_reply(to_python(case["tagged"]))
        list(result)


def test_graph_maps_keep_the_server_key_order():
    # RETURN {b: 1, a: 'c', ...}: the server and core keep insertion order.
    (case,) = [c for c in CASES["cases"] if c["name"] == "collections"]
    m = _decode_query_reply(to_python(case["tagged"])).rows[0][2]
    assert list(m) == ["b", "a", "n"]


def test_graph_iteration_converts_each_row_when_reached():
    result = _decode_query_reply(
        [
            1,
            [b"v"],
            [[[3, 1]], [[99, None]]],
            {b"lines": []},
        ]
    )
    rows = iter(result)
    assert next(rows) == [1]
    with pytest.raises(
        RequestError, match="graph row 2, column 1: unknown graph value tag 99"
    ):
        next(rows)


def test_graph_rows_release_the_undecoded_reply():
    raw_rows = [[[3, 1]], [[3, 2]]]
    result = _decode_query_reply([1, [b"v"], raw_rows, {b"lines": []}])
    started = iter(result)
    assert next(started) == [1]
    assert result.rows == [[1], [2]]
    # The result no longer references the undecoded reply.
    assert all(ref is not raw_rows for ref in gc.get_referents(result))
    # An iterator started before the conversion still reads the raw reply.
    assert next(started) == [2]
    # Later reads use the converted rows.
    raw_rows[1][0][1] = 99
    assert len(result) == 2
    assert list(result) == [[1], [2]]
    assert result.as_dicts() == [{"v": 1}, {"v": 2}]


def test_graph_rows_keep_the_undecoded_reply_when_a_row_fails():
    result = _decode_query_reply([1, [b"v"], [[[3, 1]], [[99, None]]], {b"lines": []}])
    for _ in range(2):
        with pytest.raises(RequestError, match="graph row 2, column 1"):
            result.rows
    assert len(result) == 2
    assert next(iter(result)) == [1]


def test_graph_malformed_cells_raise_request_error_naming_the_position():
    for bad in (
        [2, 5],
        [6, 5],
        [10, [1]],
        [2, b"\xff"],
        # A payload of the wrong type for its tag.
        [3, b"x"],
        [3, True],
        [4, 1],
        [5, 1],
        # An empty payload of the wrong type for a list or a map.
        [6, b""],
        [6, ""],
        [6, {}],
        [6, ()],
        [10, []],
        [10, b""],
        # A null with a payload; core always sends nil.
        [1, 5],
        # A tag that only compares equal to one.
        [True, None],
        [3.0, 1],
        # A list nested deeper than the interpreter recurses.
        _deep_list(5000),
    ):
        result = _decode_query_reply(
            [1, [b"user_secret_column"], [[bad]], {b"lines": []}]
        )
        with pytest.raises(RequestError, match="graph row 1, column 1") as raised:
            list(result)
        assert "user_secret_column" not in str(raised.value)


def _deep_list(depth: int):
    cell = [6, []]
    for _ in range(depth):
        cell = [6, [cell]]
    return cell


def test_graph_malformed_rows_raise_request_error():
    for rows, message in (
        (5, "malformed graph reply"),
        ([5], "graph row 1: malformed row"),
        # A row whose cell count differs from the column count.
        ([[[3, 1], [3, 2]]], "graph row 1: 2 cells for 1 columns"),
        ([[]], "graph row 1: 0 cells for 1 columns"),
    ):
        with pytest.raises(RequestError, match=message):
            result = _decode_query_reply([1, [b"c"], rows, {b"lines": []}])
            len(result)
            list(result)


def test_graph_malformed_replies_raise_request_error():
    for reply, message in (
        (None, "unexpected graph reply"),
        ([1, [], []], "unexpected graph reply"),
        ([1, [], [], {}, None], "unexpected graph reply"),
        # A column name that isn't text.
        ([1, [5], [], {}], "expected a graph string, got int"),
        ([1, [b"\xff"], [], {}], r"malformed graph reply \(UnicodeDecodeError\)"),
        # Statistics that aren't a map, or a counter that isn't a number.
        ([1, [], [], 5], r"malformed graph reply \(AttributeError\)"),
        (
            [1, [], [], {b"nodes_created": b"x"}],
            r"malformed graph reply \(ValueError\)",
        ),
    ):
        with pytest.raises(RequestError, match=message):
            _decode_query_reply(reply)


def test_graph_errors_drop_the_exception_that_held_the_value():
    # A UnicodeDecodeError's `object` is the whole undecoded value; `from None`
    # would only hide it, so the error must not chain to it at all.
    cell_reply = [1, [b"c"], [[[2, b"secret\xff"]]], {}]
    column_reply = [1, [b"secret\xff"], [], {}]
    for read in (
        lambda: _decode_query_reply(cell_reply).rows,
        lambda: list(_decode_query_reply(cell_reply)),
        lambda: _decode_query_reply(column_reply),
    ):
        with pytest.raises(RequestError) as raised:
            read()
        assert raised.value.__context__ is None
        assert raised.value.__cause__ is None
        assert "secret" not in str(raised.value)


def test_graph_statistics_have_their_documented_types():
    # Core sends a bool and a float; an int in either still reads as the
    # documented type.
    stats = _decode_query_reply(
        [1, [], [], {b"cached_execution": 1, b"internal_execution_time": 2}]
    ).statistics
    assert stats.cached_execution is True
    assert type(stats.internal_execution_time) is float
    assert stats.internal_execution_time == 2.0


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
        with pytest.raises(RequestError, match="graph reply format|format version"):
            _decode_query_reply([version, [], [], {b"lines": []}])
    with pytest.raises(RequestError, match="graph reply format 2;"):
        _decode_query_reply([2, [], [], {b"lines": []}])


def test_graph_non_integer_format_version_is_not_echoed():
    for version in (b"user_secret_value", [b"user_secret_value"], "user_secret_value"):
        with pytest.raises(RequestError) as raised:
            _decode_query_reply([version, [], [], {b"lines": []}])
        assert "user_secret_value" not in str(raised.value)


def test_graph_row_fast_path_matches_the_cell_decoder():
    # GraphResult._row decodes well-formed scalar cells inline; every cell
    # must give the same value, or the same error, as `_value`.
    class Text(bytes):
        pass

    cells = [
        [tag, payload]
        for tag in (1, 2, 3, 4, 5, 6, 10, 99, True, False, 3.0, b"3")
        for payload in (
            None,
            0,
            1,
            -1,
            2**63,
            True,
            False,
            0.5,
            -0.0,
            float("nan"),
            float("inf"),
            b"x",
            b"",
            b"\xff",
            Text(b"t"),
            "s",
            [],
            [[3, 1]],
            {},
        )
    ] + [[3], [3, 1, 2], (3, 1), None, 5, b"x", {}]

    def outcome(decode):
        try:
            return ("ok", repr(decode()))
        except RequestError as e:
            return ("error", str(e))

    for cell in cells:
        result = _decode_query_reply([1, [b"c"], [[cell]], {b"lines": []}])
        fast = outcome(lambda: result.rows[0][0])
        slow = outcome(lambda: _value(cell, 1, 1))
        assert fast == slow, cell
