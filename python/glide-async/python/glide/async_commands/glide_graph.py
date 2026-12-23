# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""Glide module for FalkorDB graph commands (`GRAPH.*`).

The graph name is an argument of every call, as a key is for `glide_json`.
glide-core builds each server command and decodes FalkorDB's reply, so results
hold Python values, not raw replies.

Examples:

    >>> from glide import glide_graph
    >>> result = await glide_graph.query(client, "social", "UNWIND range(1, 3) AS n RETURN n")
    >>> [row[0] for row in result]
        [1, 2, 3]
    >>> result.statistics.nodes_created
        0

Raw `GRAPH.*` commands sent with `custom_command` keep FalkorDB's raw replies.

This version decodes null, string, integer, boolean, double, list and map
values. A query that returns a node, an edge, a path, a point, a vector or a
temporal value fails with a `RequestError` that gives the cell's row and column
by position, counting from 1. The query still runs on the server, so a write is applied even
when its result can't be decoded: return properties (`n.name`) rather than the
node itself.

GLIDE's reply parser caps a reply at 100 nested RESP levels, and a list or map
in the compact reply takes two, so a value can nest at most 48 lists or maps. A
deeper value fails the call with a `ConnectionError` after the query has run on
the server, and it also fails the other requests in flight on that connection.

Every call waits for the client's request timeout. A longer query fails with a
`TimeoutError` while it keeps running on the server, so a write's outcome is
then unknown; use a client with a larger request timeout for long queries.

A graph name or a query that holds a NUL byte is refused before anything is
sent, since FalkorDB would cut it there. While a raw `MULTI` is open on the
client, a graph call fails, normally before it is sent. If the client missed
the `MULTI` and the server queued the query, the call fails all the same, and
`EXEC` runs the query.

Graph queries can't be added to a batch yet; use raw `GRAPH.*` commands there.
"""

from glide_shared.commands.server_modules.graph import (
    GraphResult,
    _decode_query_reply,
    _GraphRequest,
)
from glide_shared.constants import TEncodable

from ..glide_client import TGlideClient


async def query(client: TGlideClient, graph: TEncodable, query: str) -> GraphResult:
    """
    Runs a Cypher query on `graph` (`GRAPH.QUERY`), on the primary that owns the
    graph's key.

    A `glide.TimeoutError` or `glide.ConnectionError` after a write was sent
    means its outcome is unknown: check before retrying.

    Args:
        client (TGlideClient): The client to execute the command.
        graph (TEncodable): The graph name, a key.
        query (str): The Cypher query.

    Returns:
        GraphResult: The columns, rows and statistics.

    Examples:
        >>> result = await glide_graph.query(client, "social", "CREATE (:Person {name: 'Alice'})")
        >>> result.statistics.nodes_created
            1
    """
    reply = await client._graph_command(_GraphRequest.query(graph, query))
    return _decode_query_reply(reply)


async def ro_query(client: TGlideClient, graph: TEncodable, query: str) -> GraphResult:
    """
    Runs a read-only Cypher query on `graph` (`GRAPH.RO_QUERY`). It follows the
    client's read-from setting, so it may run on a replica. The server rejects a
    query that writes, and a graph that doesn't exist.

    Args:
        client (TGlideClient): The client to execute the command.
        graph (TEncodable): The graph name, a key.
        query (str): The Cypher query.

    Returns:
        GraphResult: The columns, rows and statistics.

    Examples:
        >>> result = await glide_graph.ro_query(client, "social", "MATCH (p:Person) RETURN p.name AS name")
        >>> result.as_dicts()
            [{'name': 'Alice'}]
    """
    reply = await client._graph_command(_GraphRequest.ro_query(graph, query))
    return _decode_query_reply(reply)
