# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Types and the reply decoder for FalkorDB graph commands, shared by the async
and sync `glide_graph` modules.

glide-core builds every graph server command and decodes FalkorDB's compact
reply into a versioned tagged form, `[1, columns, rows, statistics]`, with each
cell a `[tag, payload]` pair. This module turns that into Python values.
"""

from typing import Any, Dict, Iterator, List, Union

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

# The exact Python type of each scalar tag's payload. Exact, so that `True`
# isn't taken for an integer.
_SCALAR_TYPES = {_INTEGER: int, _DOUBLE: float, _BOOLEAN: bool}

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


class _GraphRequest:
    """Internal: a typed graph request. Built only by `query` and `ro_query`,
    so a client's `_graph_command` sends nothing but a graph request. Not part
    of the public API, and free to change."""

    __slots__ = ("request_type", "args")

    request_type: int
    args: List[TEncodable]

    def __init__(self) -> None:
        raise TypeError("use _GraphRequest.query() or _GraphRequest.ro_query()")

    @classmethod
    def _new(cls, request_type: int, graph: TEncodable, query: str) -> "_GraphRequest":
        request = object.__new__(cls)
        request.request_type = request_type
        request.args = [graph, query]
        return request

    @classmethod
    def query(cls, graph: TEncodable, query: str) -> "_GraphRequest":
        """`GRAPH.QUERY graph query`."""
        return cls._new(RequestType.GraphQuery, graph, query)

    @classmethod
    def ro_query(cls, graph: TEncodable, query: str) -> "_GraphRequest":
        """`GRAPH.RO_QUERY graph query`."""
        return cls._new(RequestType.GraphRoQuery, graph, query)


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
        for name in _COUNTERS:
            setattr(self, name, int(raw.get(name.encode(), 0)))
        self.cached_execution = bool(raw.get(b"cached_execution", False))
        self.internal_execution_time = float(raw.get(b"internal_execution_time", 0.0))
        self.lines = [_text(line) for line in raw.get(b"lines", [])]

    def __repr__(self) -> str:
        return f"GraphStatistics({self.lines!r})"


class _Converted:
    """A `GraphResult`'s rows once converted. A separate type, so one store of
    `_rows` tells converted rows from the undecoded reply (always a `list`)."""

    __slots__ = ("rows",)

    def __init__(self, rows: List[List[Any]]) -> None:
        self.rows = rows


class GraphResult:
    """A query result: column names, rows and statistics.

    Values are `None`, `str`, `int`, `bool`, `float`, `list` and `dict` (a dict
    keeps the server's key order). Iterating converts each row when it is
    reached, on every pass, until `rows` or `as_dicts()` is first used: they
    convert every row and then release the undecoded reply, so later passes
    read the converted rows. Use `rows` to read the result more than once.
    Threads that call `rows` for the first time at once may each convert;
    they get equal values.

    A query that returns a value this client version can't decode, such as a
    node, fails when it is called, with a `RequestError` naming the row and
    column by position (from 1). Errors never quote values or column names,
    which can hold user data.

    Built by `glide_graph`; the constructor's arguments are glide-core's
    internal reply format and can change.
    """

    __slots__ = ("columns", "statistics", "_rows")

    columns: List[str]
    statistics: GraphStatistics

    def __init__(
        self, columns: List[str], raw_rows: List[Any], statistics: GraphStatistics
    ) -> None:
        self.columns = columns
        self.statistics = statistics
        # The undecoded rows until `rows` converts them, then `_Converted`.
        # One attribute, so a single store switches it and a reader on
        # another thread (free-threaded 3.14t) sees one state or the other.
        self._rows: Union[List[Any], _Converted] = raw_rows

    def _row(self, raw_row: List[Any], row: int) -> List[Any]:
        if type(raw_row) is not list:
            raise RequestError(f"graph row {row}: malformed row")
        if len(raw_row) != len(self.columns):
            raise RequestError(
                f"graph row {row}: {len(raw_row)} cells for {len(self.columns)} columns"
            )
        values: List[Any] = []
        append = values.append
        for column, cell in enumerate(raw_row, start=1):
            # Inline fast path for a well-formed scalar cell, the common case;
            # anything else takes `_value`, which checks it and names the
            # position on an error.
            if type(cell) is list and len(cell) == 2:
                tag, payload = cell
                if type(tag) is int:
                    kind = type(payload)
                    if _SCALAR_TYPES.get(tag) is kind or (
                        tag == _NULL and payload is None
                    ):
                        append(payload)
                        continue
                    if tag == _STRING and kind is bytes:
                        try:
                            append(payload.decode())
                            continue
                        except UnicodeDecodeError:
                            pass  # `_value` raises it with the position.
            append(_value(cell, row, column))
        return values

    @property
    def rows(self) -> List[List[Any]]:
        """Every row, as a list of values in column order."""
        data = self._rows
        if isinstance(data, _Converted):
            return data.rows
        rows = [self._row(raw, row) for row, raw in enumerate(data, start=1)]
        # Drops the undecoded reply; an iterator already in progress holds its
        # own reference. A failed conversion raises above and keeps it.
        self._rows = _Converted(rows)
        return rows

    def __iter__(self) -> Iterator[List[Any]]:
        data = self._rows
        if isinstance(data, _Converted):
            return iter(data.rows)
        return (self._row(raw, row) for row, raw in enumerate(data, start=1))

    def __len__(self) -> int:
        """The number of rows. A write that returns no rows is falsy even when
        its statistics show changes."""
        data = self._rows
        return len(data.rows if isinstance(data, _Converted) else data)

    def as_dicts(self) -> List[Dict[str, Any]]:
        """Every row as a dict from column name to value."""
        return [dict(zip(self.columns, row)) for row in self.rows]

    def __repr__(self) -> str:
        return f"GraphResult(columns={self.columns!r}, rows={len(self)})"


def _text(value: Any) -> str:
    if isinstance(value, bytes):
        return value.decode()
    if isinstance(value, str):
        return value
    raise RequestError(f"expected a graph string, got {type(value).__name__}")


def _value(cell: Any, row: int, column: int) -> Any:
    # The error is raised after the `except` block, so it has no `__context__`:
    # the original exception can hold the cell's value (a UnicodeDecodeError's
    # `object`), and `from None` only hides it.
    try:
        return _decode(cell)
    except RequestError as e:
        message = str(e)
    except (TypeError, ValueError, AttributeError, KeyError, RecursionError) as e:
        # A shape core never sends; still a RequestError naming the position.
        message = f"malformed cell ({type(e).__name__})"
    raise RequestError(f"graph row {row}, column {column}: {message}")


def _decode(cell: Any) -> Any:
    # Exact type checks keep `True` from passing as the tag 1 or as an
    # integer payload.
    if type(cell) is not list or len(cell) != 2:
        raise RequestError("expected a [tag, payload] graph cell")
    tag, payload = cell
    if type(tag) is not int:
        raise RequestError("expected an integer graph tag")
    scalar = _SCALAR_TYPES.get(tag)
    if scalar is not None:
        if type(payload) is not scalar:
            raise RequestError(
                f"tag {tag}: unexpected payload type {type(payload).__name__}"
            )
        return payload
    if tag == _STRING:
        return _text(payload)
    if tag == _NULL:
        if payload is None:
            return None
        raise RequestError(
            f"tag {tag}: unexpected payload type {type(payload).__name__}"
        )
    if tag == _LIST and type(payload) is list:
        return [_decode(item) for item in payload]
    if tag == _MAP and type(payload) is dict:
        return {_text(key): _decode(value) for key, value in payload.items()}
    if tag in (_LIST, _MAP):
        raise RequestError(
            f"tag {tag}: unexpected payload type {type(payload).__name__}"
        )
    raise RequestError(f"unknown graph value tag {tag}")


def _decode_query_reply(reply: Any) -> GraphResult:
    """Decodes the tagged query reply glide-core returns. The rows are
    converted when read (see `GraphResult`)."""
    if not isinstance(reply, list) or len(reply) != 4:
        raise RequestError("unexpected graph reply from glide-core")
    version, columns, rows, statistics = reply
    if type(version) is not int:
        # Not echoed: a malformed reply may hold data in this slot.
        raise RequestError("malformed graph reply (format version)")
    if version != _GRAPH_REPLY_FORMAT_VERSION:
        raise RequestError(
            f"graph reply format {version}; this client supports "
            f"{_GRAPH_REPLY_FORMAT_VERSION}"
        )
    if type(rows) is not list:
        raise RequestError("malformed graph reply (rows)")
    try:
        return GraphResult(
            [_text(c) for c in columns], rows, GraphStatistics(statistics)
        )
    except (TypeError, ValueError, AttributeError) as e:
        # Raised below, without a `__context__` (see `_value`).
        error = type(e).__name__
    raise RequestError(f"malformed graph reply ({error})")
