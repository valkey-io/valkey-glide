# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Decodes glide-core's shared graph reply fixtures with the Python converter,
so it can't drift from core's tagged form or from the other bindings."""

import json
from pathlib import Path
from typing import Any

import pytest
from glide_shared.commands.server_modules.graph import _decode_query_reply
from glide_shared.exceptions import RequestError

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
    if kind in ("int", "double", "bool", "simple"):
        return value
    if kind == "array":
        return [to_python(v) for v in value]
    if kind == "map":
        return {to_python(k): to_python(v) for k, v in value}
    raise AssertionError(f"unknown typed value kind {kind}")


def same(actual: Any, expected: Any) -> bool:
    """Equal values of the same types: 1 and 1.0 and True differ here."""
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
    assert result.as_dicts() == [
        dict(zip(expected["columns"], row)) for row in expected["rows"]
    ]
    assert len(result) == len(expected["rows"])
    stats = expected.get("statistics")
    if stats:
        assert result.statistics.cached_execution is stats["cached_execution"]
        assert (
            result.statistics.internal_execution_time
            == stats["internal_execution_time"]
        )
        assert result.statistics.nodes_created == stats["nodes_created"]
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
        RequestError, match="graph column `v`: unknown graph value tag 99"
    ):
        next(rows)


def test_graph_malformed_cells_raise_request_error_naming_the_column():
    for bad in ([2, 5], [6, 5], [10, [1]], [2, b"\xff"]):
        result = _decode_query_reply([1, [b"c"], [[bad]], {b"lines": []}])
        with pytest.raises(RequestError, match="graph column `c`"):
            list(result)
