# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Types and the reply decoder for FalkorDB graph commands, shared by the async
and sync `glide_graph` modules.

glide-core builds every graph server command and decodes FalkorDB's compact
reply into a versioned tagged form, `[1, columns, rows, statistics]`, with each
cell a `[tag, payload]` pair. This module turns that into Python values.
"""

from typing import Any, Dict, Iterator, List, Optional, cast

from glide_shared.constants import TEncodable
from glide_shared.exceptions import RequestError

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
    """Internal: a graph request type and its arguments. Only `glide_graph`
    builds one; not part of the public API, and free to change."""

    __slots__ = ("request_type", "args")

    def __init__(self, request_type: int, args: List[TEncodable]) -> None:
        self.request_type = request_type
        self.args = args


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


class GraphResult:
    """A query result: column names, rows and statistics.

    Values are `None`, `str`, `int`, `bool`, `float`, `list` and `dict` (a dict
    keeps the server's key order). Iterating converts each row when it is
    reached, on every pass, until `rows` or `as_dicts()` is first used: they
    convert every row once and then release the undecoded reply, so later
    passes read the converted rows.

    A query that returns a value this client version can't decode, such as a
    node, fails when it is called, with a `RequestError` naming the row and
    column by position (from 1). Errors never quote values or column names,
    which can hold user data.

    Built by `glide_graph`; the constructor's arguments are glide-core's
    internal reply format and can change.
    """

    __slots__ = ("columns", "statistics", "_raw_rows", "_rows")

    columns: List[str]
    statistics: GraphStatistics

    def __init__(
        self, columns: List[str], raw_rows: List[Any], statistics: GraphStatistics
    ) -> None:
        self.columns = columns
        self.statistics = statistics
        # Released once `rows` has converted every row. `_rows` is set before
        # it is released, so a reader that finds it released finds `_rows`.
        self._raw_rows: Optional[List[Any]] = raw_rows
        self._rows: Optional[List[List[Any]]] = None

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
        rows = self._rows
        if rows is None:
            raw_rows = self._raw_rows
            if raw_rows is None:
                # Another thread converted them after the check above.
                return self._converted()
            rows = [self._row(raw, row) for row, raw in enumerate(raw_rows, start=1)]
            self._rows = rows
            # An iterator already in progress holds its own reference.
            self._raw_rows = None
        return rows

    def _converted(self) -> List[List[Any]]:
        # Only called once `_raw_rows` is released, which `rows` does after
        # setting `_rows`.
        return cast(List[List[Any]], self._rows)

    def __iter__(self) -> Iterator[List[Any]]:
        raw_rows = self._raw_rows
        if raw_rows is None:
            return iter(self._converted())
        return (self._row(raw, row) for row, raw in enumerate(raw_rows, start=1))

    def __len__(self) -> int:
        """The number of rows. A write that returns no rows is falsy even when
        its statistics show changes."""
        raw_rows = self._raw_rows
        return len(self._converted() if raw_rows is None else raw_rows)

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
    try:
        return _decode(cell)
    except RequestError as e:
        raise RequestError(f"graph row {row}, column {column}: {e}") from None
    except (TypeError, ValueError, AttributeError, KeyError, RecursionError) as e:
        # A shape core never sends; still a RequestError naming the position.
        raise RequestError(
            f"graph row {row}, column {column}: malformed cell ({type(e).__name__})"
        ) from None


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
    if type(version) is not int or version != _GRAPH_REPLY_FORMAT_VERSION:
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
        raise RequestError(f"malformed graph reply ({type(e).__name__})") from None
