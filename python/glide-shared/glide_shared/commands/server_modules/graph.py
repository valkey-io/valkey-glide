# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Types and the reply decoder for FalkorDB graph commands, shared by the async
and sync `glide_graph` modules.

glide-core builds every graph server command and decodes FalkorDB's compact
reply into a versioned tagged form, `[1, columns, rows, statistics]`, with each
cell a `[tag, payload]` pair. This module turns that into Python values.
"""

from dataclasses import dataclass
from typing import Any, Dict, Iterator, List

from glide_shared.constants import TEncodable
from glide_shared.exceptions import RequestError
from glide_shared.request_type import RequestType

# The tagged reply format this client decodes.
_GRAPH_REPLY_FORMAT_VERSION = 1

_NULL = 1
_STRING = 2
_INTEGER = 3
_BOOLEAN = 4
_DOUBLE = 5
_LIST = 6
_MAP = 10

# The tags whose payload is already the Python value: None, int, bool, float.
_AS_SENT = frozenset((_NULL, _INTEGER, _BOOLEAN, _DOUBLE))

_COUNTERS = (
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
_COUNTER_KEYS = tuple((name, name.encode()) for name in _COUNTERS)


@dataclass(frozen=True)
class _GraphRequest:
    """Internal: a typed graph request, `GRAPH.QUERY` or `GRAPH.RO_QUERY` and
    nothing else, so a client's `_graph_command` sends only a graph request.
    Not part of the public API, and free to change."""

    request_type: int
    args: List[TEncodable]

    def __post_init__(self) -> None:
        if self.request_type not in (
            RequestType.GraphQuery,
            RequestType.GraphRoQuery,
        ):
            raise ValueError("not a graph request type")

    @classmethod
    def query(cls, graph: TEncodable, query: str) -> "_GraphRequest":
        """`GRAPH.QUERY graph query`."""
        return cls(RequestType.GraphQuery, [graph, query])

    @classmethod
    def ro_query(cls, graph: TEncodable, query: str) -> "_GraphRequest":
        """`GRAPH.RO_QUERY graph query`."""
        return cls(RequestType.GraphRoQuery, [graph, query])


class GraphStatistics:
    """Query statistics: the counters FalkorDB reports, each 0 when the server
    didn't send its line, and every line as the server sent it.

    Built by `glide_graph`; the constructor's argument is glide-core's internal
    reply format and can change."""

    __slots__ = _COUNTERS + ("cached_execution", "internal_execution_time", "lines")

    #: `Labels added`.
    labels_added: int
    #: `Labels removed`.
    labels_removed: int
    #: `Nodes created`.
    nodes_created: int
    #: `Nodes deleted`.
    nodes_deleted: int
    #: `Properties set`.
    properties_set: int
    #: `Properties removed`.
    properties_removed: int
    #: `Relationships created`.
    relationships_created: int
    #: `Relationships deleted`.
    relationships_deleted: int
    #: `Indices created`.
    indices_created: int
    #: `Indices deleted`.
    indices_deleted: int
    #: Whether the server reused a cached execution plan.
    cached_execution: bool
    #: `Query internal execution time`, in milliseconds.
    internal_execution_time: float
    #: Every statistics line, unchanged.
    lines: List[str]

    def __init__(self, raw: Dict[bytes, Any]) -> None:
        # Core always sends every key, with its documented type, and fills in
        # the ones the server didn't report; keys this client doesn't know
        # are ignored.
        for name, key in _COUNTER_KEYS:
            setattr(self, name, raw[key])
        self.cached_execution = raw[b"cached_execution"]
        self.internal_execution_time = raw[b"internal_execution_time"]
        self.lines = [line.decode() for line in raw[b"lines"]]

    def __repr__(self) -> str:
        return f"GraphStatistics({self.lines!r})"


class GraphResult:
    """A query result: column names, rows and statistics.

    Values are `None`, `str`, `int`, `bool`, `float`, `list` and `dict` (a dict
    keeps the server's key order). Every row is converted before the query
    call returns. Iterating a result iterates `rows`. A result is always
    truthy, even with no rows: count rows with `len(result.rows)`.

    A query that returns a value this client version can't decode, such as a
    node, fails when it is called, with a `RequestError` naming the row and
    column by position (from 1). Errors never quote values or column names,
    which can hold user data.

    Built by `glide_graph`; the constructor's arguments can change.
    """

    __slots__ = ("columns", "rows", "statistics")

    #: The column names, in the order of the `RETURN` clause.
    columns: List[str]
    #: Every row, as a list of values in column order.
    rows: List[List[Any]]
    #: The query statistics.
    statistics: GraphStatistics

    def __init__(
        self, columns: List[str], rows: List[List[Any]], statistics: GraphStatistics
    ) -> None:
        self.columns = columns
        self.rows = rows
        self.statistics = statistics

    def __iter__(self) -> Iterator[List[Any]]:
        return iter(self.rows)

    def as_dicts(self) -> List[Dict[str, Any]]:
        """Every row as a dict from column name to value."""
        return [dict(zip(self.columns, row)) for row in self.rows]

    def __repr__(self) -> str:
        return f"GraphResult(columns={self.columns!r}, rows={len(self.rows)})"


class _UnknownTag(Exception):
    """A cell tag this client doesn't know. `_decode_query_reply` turns it into
    the `RequestError` that names the cell's position."""

    def __init__(self, tag: Any) -> None:
        super().__init__()
        self.tag = tag


def _decode(tag: Any, payload: Any) -> Any:
    """One cell's value, decoded as core's tagged form specifies it. A shape
    core never sends fails here with a TypeError, ValueError, AttributeError
    or KeyError, which `_decode_query_reply` reports as a malformed reply."""
    if tag in _AS_SENT:
        return payload
    if tag == _STRING:
        return payload.decode()
    if tag == _LIST:
        return [_decode(*cell) for cell in payload]
    if tag == _MAP:
        return {key.decode(): _decode(*cell) for key, cell in payload.items()}
    raise _UnknownTag(tag)


def _decode_query_reply(reply: Any) -> GraphResult:
    """Decodes the tagged query reply glide-core returns, as the tagged form in
    `glide-core/src/graph/value.rs` specifies it: it fails a format version or
    a tag it doesn't know, and relies on core for the rest. Each row is
    converted where it sits in the reply's list, so an undecoded row is
    released as its converted row replaces it."""
    row = column = 0
    try:
        version, columns, rows, statistics = reply
        # Exact, so that `True` isn't taken for 1. Not echoed: a malformed
        # reply may hold data in this slot.
        if type(version) is not int:
            raise TypeError
        if version != _GRAPH_REPLY_FORMAT_VERSION:
            raise RequestError(
                f"graph reply format {version}; this client supports "
                f"{_GRAPH_REPLY_FORMAT_VERSION}"
            )
        names = [name.decode() for name in columns]
        for row, cells in enumerate(rows, start=1):
            for column, (tag, payload) in enumerate(cells, start=1):
                # Inline for the common scalar cells; `_decode` for the rest.
                if tag in _AS_SENT:
                    value = payload
                elif tag == _STRING:
                    value = payload.decode()
                else:
                    value = _decode(tag, payload)
                cells[column - 1] = value
        return GraphResult(names, rows, GraphStatistics(statistics))
    except _UnknownTag as e:
        message = (
            f"graph row {row}, column {column}: unknown graph value tag {e.tag}"
            # A tag that isn't an integer is a malformed reply, and may be data.
            if type(e.tag) is int
            else "malformed graph reply"
        )
    except (TypeError, ValueError, AttributeError, KeyError):
        # Any shape core never sends. The message never holds the exception's
        # text, and the error is raised below the `except` blocks, so it has
        # no `__context__`: the exception can hold a value (a
        # UnicodeDecodeError's `object`), and `from None` would only hide it.
        message = "malformed graph reply"
    raise RequestError(message)
