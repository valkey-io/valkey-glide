# Graph reply fixtures

`query_plain_values.json` pins how FalkorDB's compact query replies decode, in
glide-core and in every binding. glide-core's `tests/test_graph_query.rs` reads
all of it; a binding's fixture test reads `cases` and `tagged_errors`. The tagged
form itself is specified in `glide-core/src/graph/value.rs`.

## Top level

- `format_version`: the tagged-form version these fixtures describe
  (`GRAPH_REPLY_FORMAT_VERSION`).
- `cases`: replies that decode.
- `decode_errors`: server replies that glide-core fails to decode.
- `tagged_errors`: tagged replies that a binding must fail to decode.

## Typed JSON

`server_reply` and `tagged` hold RESP values as one-key objects:
`{"nil": null}`, `{"int": 1}`, `{"bulk": "text"}`, `{"simple": "text"}`,
`{"double": 0.5}`, `{"bool": true}`, `{"array": [...]}` and
`{"map": [[key, value], ...]}` (a map keeps its order).

- An `int` can exceed 2^53 (`9223372036854775807` is in `scalars`): parse it as a
  64-bit integer, not a JSON number.
- A non-finite double is a string: `{"double": "inf"}`, `"-inf"` or `"nan"`.

## `cases`

- `name`, `command` (`GRAPH.QUERY` or `GRAPH.RO_QUERY`) and `query`.
- `server_reply`: the compact reply, captured from FalkorDB 6.2.1 under RESP2.
  FalkorDB 6.4.0, the version CI runs, sends the same, and so does RESP3; the
  server test checks both protocols against the running server.
- `tagged`: what glide-core returns the bindings for that reply.
- `expected`: the decoded value every binding must produce:
  - `columns`: the column names.
  - `rows`: plain JSON values. A number with a decimal point or an exponent is
    a double, any other number an integer, so read the number's text: a parser
    that turns every number into a float (JavaScript's `JSON.parse`) loses
    both that and integers past 2^53. A non-finite double is
    `{"double": "inf"}` (or `"-inf"`, `"nan"`); no case has a map that looks
    like that. Maps compare without order (`tagged` pins the order).
  - `statistics` (optional): only the keys listed are checked, by their names
    in the tagged form's statistics map.

The statistics in `server_reply` and `tagged` change on every call, so the
server test compares replies without them.

## `decode_errors`

- `server_reply`: a compact reply.
- `error`: substrings that glide-core's error text must contain. The text names
  the row and column by position and the value's type, never the content.

## `tagged_errors`

- `tagged`: a tagged reply.
- `error`: a substring of the error a binding must raise.

## Updating

- After a change to the tagged form, regenerate every `tagged` field with
  `GRAPH_FIXTURES_BLESS=1 cargo test --features proto --test test_graph_query fixtures`
  and review the diff.
- When the server test reports "the server's reply changed", capture the new
  reply: run the case's `query` with `--compact` under RESP2 (for example
  `redis-cli -p <port> GRAPH.QUERY g "<query>" --compact`), write it into
  `server_reply` as typed JSON, then bless. A server on x86-64 prints the NaN
  of `0.0/0.0` as `-nan`; the fixtures hold `"nan"`, and the server test
  compares the two as equal.
