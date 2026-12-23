// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Decodes FalkorDB's compact query replies into [`GraphReply`].

use super::error::{GraphError, GraphResult};
use super::value::{GraphReply, GraphStatistics, GraphValue, tag};
use bytes::Bytes;
use redis::{RedisResult, Value};

/// The deepest nesting of lists and maps the decoder follows. It matches the
/// parser's cap of 256 levels: a compact reply's cell is the fourth level and
/// each list or map adds two, so the parser stops a reply at
/// (256 - 4) / 2 = 126 of them, and this only bounds a `Value` built outside
/// the parser.
const MAX_DEPTH: usize = 126;

/// A reply that doesn't decode. The server has run the query by then, as
/// [`GraphError::Undecodable`]'s message says: a write is not undone, and
/// sending it again repeats it.
fn decode_error(detail: String) -> GraphError {
    GraphError::Undecodable(detail)
}

/// `value`'s elements, its server error, or a decode error naming `what`.
fn array(value: Value, what: &str) -> GraphResult<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items),
        Value::ServerError(err) => Err(err.into()),
        other => Err(decode_error(format!(
            "expected {what} to be an array, got {}",
            kind(&other)
        ))),
    }
}

/// Decodes a compact `GRAPH.QUERY` or `GRAPH.RO_QUERY` reply:
/// `[header, rows, statistics]`, or `[statistics]` when the query has no
/// `RETURN` clause. String values keep the reply's buffers: they are checked
/// for UTF-8 in place, not copied.
///
/// A server error in place of a header entry, a column name or type, a row, a
/// cell, a tag, a value, a map key or a statistics line fails the call with
/// that error.
///
/// Errors found here never quote the reply's content, which can hold user
/// data: they name the row and column by position, and the value's type.
pub fn decode_query_reply(reply: Value) -> RedisResult<GraphReply> {
    decode_reply(reply).map_err(Into::into)
}

/// [`decode_query_reply`], with the graph module's own error.
pub(crate) fn decode_reply(reply: Value) -> GraphResult<GraphReply> {
    let mut parts = array(reply, "the reply")?;
    // A run-time error arrives as the whole reply, so `send_command` has
    // already returned it; an error element inside the array is treated the
    // same way, should a server send one.
    if let Some(i) = parts
        .iter()
        .position(|p| matches!(p, Value::ServerError(_)))
        && let Value::ServerError(err) = parts.swap_remove(i)
    {
        return Err(err.into());
    }
    let len = parts.len();
    let mut parts = parts.into_iter();
    match (len, parts.next(), parts.next(), parts.next()) {
        (1, Some(stats), None, None) => Ok(GraphReply::new(
            Vec::new(),
            Vec::new(),
            decode_statistics(stats)?,
        )),
        (3, Some(header), Some(rows), Some(stats)) => {
            let columns = decode_header(header)?;
            let rows = decode_rows(rows, columns.len())?;
            Ok(GraphReply::new(columns, rows, decode_statistics(stats)?))
        }
        _ => Err(decode_error(format!("expected 1 or 3 elements, got {len}"))),
    }
}

fn decode_header(header: Value) -> GraphResult<Vec<String>> {
    array(header, "the header")?
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            let column = i + 1;
            // [column type, name]; FalkorDB always sends type 1.
            let [column_type, name]: [Value; 2] = match entry {
                Value::Array(pair) => pair.try_into().map_err(|pair: Vec<Value>| {
                    decode_error(format!(
                        "header entry {column}: expected [type, name], got {} elements",
                        pair.len()
                    ))
                })?,
                Value::ServerError(err) => return Err(err.into()),
                other => {
                    return Err(decode_error(format!(
                        "header entry {column}: expected [type, name], got {}",
                        kind(&other)
                    )));
                }
            };
            match (column_type, name) {
                (Value::ServerError(err), _) | (_, Value::ServerError(err)) => Err(err.into()),
                (_, name) => text(name)
                    .map_err(|e| decode_error(format!("header entry {column}: name: {e}"))),
            }
        })
        .collect()
}

fn decode_rows(rows: Value, columns: usize) -> GraphResult<Vec<Vec<GraphValue>>> {
    array(rows, "the rows")?
        .into_iter()
        .enumerate()
        .map(|(i, row)| decode_row(row, i + 1, columns))
        .collect()
}

/// Decodes row number `row` (from 1).
fn decode_row(row_value: Value, row: usize, columns: usize) -> GraphResult<Vec<GraphValue>> {
    let cells = match row_value {
        Value::Array(cells) => cells,
        Value::ServerError(err) => return Err(err.into()),
        other => {
            return Err(decode_error(format!(
                "row {row}: expected an array, got {}",
                kind(&other)
            )));
        }
    };
    if cells.len() != columns {
        return Err(decode_error(format!(
            "row {row}: {} cells for {columns} columns",
            cells.len()
        )));
    }
    cells
        .into_iter()
        .enumerate()
        .map(|(i, cell)| decode_cell(cell, 0, Position { row, column: i + 1 }))
        .collect()
}

/// A cell's row and column, from 1 (columns in `RETURN` order), which its
/// errors name. Not the column's name: a column without an alias is named
/// after its expression, which can hold user data.
#[derive(Clone, Copy)]
struct Position {
    row: usize,
    column: usize,
}

impl Position {
    fn error(self, detail: impl std::fmt::Display) -> GraphError {
        decode_error(format!(
            "row {}, column {}: {detail}",
            self.row, self.column
        ))
    }
}

/// Decodes one `[tag, payload]` cell at `at`; nested cells share its position.
/// A payload error names the tag. A server error in the cell's place fails the
/// call with that error, as a whole-reply error does.
fn decode_cell(cell: Value, depth: usize, at: Position) -> GraphResult<GraphValue> {
    if depth > MAX_DEPTH {
        return Err(at.error(format_args!("a value nests deeper than {MAX_DEPTH} levels")));
    }
    let [tag, payload]: [Value; 2] = match cell {
        Value::Array(pair) => pair.try_into().map_err(|pair: Vec<Value>| {
            at.error(format_args!(
                "expected a [tag, payload] cell, got {} elements",
                pair.len()
            ))
        })?,
        Value::ServerError(err) => return Err(err.into()),
        other => {
            return Err(at.error(format_args!(
                "expected a [tag, payload] cell, got {}",
                kind(&other)
            )));
        }
    };
    let tag = match tag {
        Value::Int(tag) => tag,
        Value::ServerError(err) => return Err(err.into()),
        other => {
            return Err(at.error(format_args!(
                "expected an integer tag, got {}",
                kind(&other)
            )));
        }
    };
    if let Value::ServerError(err) = payload {
        return Err(err.into());
    }
    // Errors found at this level name the tag; nested cells name their own.
    let here = |m: String| at.error(format_args!("tag {tag}: {m}"));
    match tag {
        tag::NULL => match payload {
            Value::Nil => Ok(GraphValue::Null),
            other => Err(here(expected("a nil", &other))),
        },
        tag::STRING => text_bytes(payload).map(GraphValue::String).map_err(here),
        tag::INTEGER => match payload {
            Value::Int(i) => Ok(GraphValue::Integer(i)),
            other => Err(here(expected("an integer", &other))),
        },
        tag::BOOLEAN => match payload {
            Value::Boolean(b) => Ok(GraphValue::Boolean(b)),
            other => match borrowed_text(&other).map_err(here)? {
                "true" => Ok(GraphValue::Boolean(true)),
                "false" => Ok(GraphValue::Boolean(false)),
                _ => Err(here("expected \"true\" or \"false\"".to_string())),
            },
        },
        tag::DOUBLE => match payload {
            Value::Double(d) => Ok(GraphValue::Double(d)),
            other => borrowed_text(&other)
                .map_err(here)?
                .parse()
                .map(GraphValue::Double)
                .map_err(|_| here("expected a double, got a string that isn't one".to_string())),
        },
        tag::LIST => match payload {
            Value::Array(items) => items
                .into_iter()
                .map(|item| decode_cell(item, depth + 1, at))
                .collect::<Result<_, _>>()
                .map(GraphValue::List),
            other => Err(here(expected("a list", &other))),
        },
        tag::MAP => decode_map(payload, depth, at, here),
        _ => Err(at.error(match unsupported_tag_name(tag) {
            Some(name) => format!(
                "graph value type {name} (tag {tag}) is not supported by this client version"
            ),
            None => format!("unknown graph value tag {tag}"),
        })),
    }
}

/// A map is a flat `[key, cell, key, cell, …]` array; its keys are plain
/// strings. FalkorDB 6.2 sends that form under RESP2 and RESP3 alike (the
/// fixture test checks the raw reply); a RESP3 map is accepted as well, should
/// a later server send one. A key that appears twice is an error: Cypher maps
/// have unique keys, and the bindings' map types would keep only one value.
fn decode_map(
    payload: Value,
    depth: usize,
    at: Position,
    here: impl Fn(String) -> GraphError,
) -> GraphResult<GraphValue> {
    let entry = |(key, cell): (Value, Value)| -> GraphResult<(String, GraphValue)> {
        let key = match key {
            Value::ServerError(err) => return Err(err.into()),
            key => text(key).map_err(|m| here(format!("map key: {m}")))?,
        };
        Ok((key, decode_cell(cell, depth + 1, at)?))
    };
    let entries: Vec<(String, GraphValue)> = match payload {
        Value::Array(flat) => {
            if flat.len() % 2 != 0 {
                return Err(here(format!(
                    "expected a map of key and value pairs, got {} elements",
                    flat.len()
                )));
            }
            let mut flat = flat.into_iter();
            let mut entries = Vec::with_capacity(flat.len() / 2);
            while let (Some(key), Some(cell)) = (flat.next(), flat.next()) {
                entries.push(entry((key, cell))?);
            }
            entries
        }
        Value::Map(pairs) => pairs.into_iter().map(entry).collect::<Result<_, _>>()?,
        other => return Err(here(expected("a map", &other))),
    };
    if has_duplicate_key(&entries) {
        return Err(here("a map has a duplicate key".to_string()));
    }
    Ok(GraphValue::Map(entries))
}

/// Whether two entries share a key. Small maps are compared pairwise, with no
/// allocation; larger ones through a set.
fn has_duplicate_key(entries: &[(String, GraphValue)]) -> bool {
    const PAIRWISE_UP_TO: usize = 16;
    if entries.len() <= PAIRWISE_UP_TO {
        return entries
            .iter()
            .enumerate()
            .any(|(i, (key, _))| entries[i + 1..].iter().any(|(other, _)| other == key));
    }
    let mut seen = std::collections::HashSet::with_capacity(entries.len());
    !entries.iter().all(|(key, _)| seen.insert(key.as_str()))
}

/// The statistics lines. A line that isn't valid UTF-8 is kept with its
/// invalid bytes replaced, so it can't fail a query that has already run.
fn decode_statistics(stats: Value) -> GraphResult<GraphStatistics> {
    let lines = array(stats, "the statistics")?
        .into_iter()
        .map(|line| match line {
            Value::BulkString(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
            Value::SimpleString(s) => Ok(s),
            Value::VerbatimString { text, .. } => Ok(text),
            Value::ServerError(err) => Err(err.into()),
            other => Err(decode_error(format!(
                "statistics line: {}",
                expected("a string", &other)
            ))),
        })
        .collect::<GraphResult<_>>()?;
    Ok(GraphStatistics::from_lines(lines))
}

const NOT_UTF8: &str = "a string is not valid UTF-8";

/// A string payload, keeping the reply's buffer. Cypher strings are text, so
/// invalid UTF-8 is an error.
fn text_bytes(value: Value) -> Result<Bytes, String> {
    match value {
        Value::BulkString(bytes) => match std::str::from_utf8(&bytes) {
            Ok(_) => Ok(bytes),
            Err(_) => Err(NOT_UTF8.to_string()),
        },
        Value::SimpleString(s) => Ok(Bytes::from(s.into_bytes())),
        Value::VerbatimString { text, .. } => Ok(Bytes::from(text.into_bytes())),
        other => Err(expected("a string", &other)),
    }
}

/// A string payload as an owned `String`, for column names and map keys.
fn text(value: Value) -> Result<String, String> {
    match value {
        Value::SimpleString(s) => Ok(s),
        Value::VerbatimString { text, .. } => Ok(text),
        other => borrowed_text(&other).map(str::to_owned),
    }
}

/// A string payload, borrowed, to parse without allocating.
fn borrowed_text(value: &Value) -> Result<&str, String> {
    match value {
        Value::BulkString(bytes) => std::str::from_utf8(bytes).map_err(|_| NOT_UTF8.to_string()),
        Value::SimpleString(s) => Ok(s),
        Value::VerbatimString { text, .. } => Ok(text),
        other => Err(expected("a string", other)),
    }
}

fn expected(what: &str, got: &Value) -> String {
    format!("expected {what}, got {}", kind(got))
}

/// The name of a value type FalkorDB sends that this version doesn't decode
/// yet, or `None` for a tag that isn't one.
fn unsupported_tag_name(tag: i64) -> Option<&'static str> {
    Some(match tag {
        tag::EDGE => "edge",
        tag::NODE => "node",
        tag::PATH => "path",
        tag::POINT => "point",
        tag::VECTOR_F32 => "vector_f32",
        tag::DATETIME => "datetime",
        tag::DATE => "date",
        tag::TIME => "time",
        tag::DURATION => "duration",
        _ => return None,
    })
}

/// The value's RESP kind, for error messages; never its content, which can
/// hold user data.
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Nil => "nil",
        Value::Int(_) => "integer",
        Value::BulkString(_) => "bulk string",
        Value::Array(_) => "array",
        Value::SimpleString(_) => "simple string",
        Value::Okay => "OK",
        Value::Map(_) => "map",
        Value::Attribute { .. } => "attribute",
        Value::Set(_) => "set",
        Value::Double(_) => "double",
        Value::Boolean(_) => "boolean",
        Value::VerbatimString { .. } => "verbatim string",
        Value::BigNumber(_) => "big number",
        Value::Push { .. } => "push",
        Value::ServerError(_) => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis::ErrorKind;

    fn bulk(s: &str) -> Value {
        Value::BulkString(s.as_bytes().to_vec().into())
    }
    fn cell(tag: i64, payload: Value) -> Value {
        Value::Array(vec![Value::Int(tag), payload])
    }
    fn header(names: &[&str]) -> Value {
        Value::Array(
            names
                .iter()
                .map(|n| Value::Array(vec![Value::Int(1), bulk(n)]))
                .collect(),
        )
    }
    fn stats() -> Value {
        Value::Array(vec![
            bulk("Cached execution: 0"),
            bulk("Query internal execution time: 0.05 milliseconds"),
        ])
    }
    fn reply(names: &[&str], rows: Vec<Vec<Value>>) -> Value {
        Value::Array(vec![
            header(names),
            Value::Array(rows.into_iter().map(Value::Array).collect()),
            stats(),
        ])
    }
    /// A reply with one column and one row holding `cell`.
    fn one_cell_reply(cell: Value) -> Value {
        reply(&["c"], vec![vec![cell]])
    }
    fn one_cell(cell: Value) -> RedisResult<GraphReply> {
        decode_query_reply(one_cell_reply(cell))
    }
    fn server_error() -> Value {
        redis::parse_redis_value(b"-ERR inner failure\r\n").unwrap()
    }

    #[test]
    fn decodes_every_plain_value_as_the_server_sends_it() {
        // RETURN 1, 'x', 0.1+0.2, true, null, [1,'a',[2]], {a:1, b:'c'}, as
        // captured from FalkorDB 6.2.1; RESP2 and RESP3 send the same.
        let got = decode_query_reply(reply(
            &["i", "s", "d", "b", "z", "l", "m"],
            vec![vec![
                cell(3, Value::Int(1)),
                cell(2, bulk("x")),
                cell(5, bulk("0.3")),
                cell(4, bulk("true")),
                cell(1, Value::Nil),
                cell(
                    6,
                    Value::Array(vec![
                        cell(3, Value::Int(1)),
                        cell(2, bulk("a")),
                        cell(6, Value::Array(vec![cell(3, Value::Int(2))])),
                    ]),
                ),
                cell(
                    10,
                    Value::Array(vec![
                        bulk("a"),
                        cell(3, Value::Int(1)),
                        bulk("b"),
                        cell(2, bulk("c")),
                    ]),
                ),
            ]],
        ))
        .unwrap();
        assert_eq!(got.columns(), ["i", "s", "d", "b", "z", "l", "m"]);
        assert_eq!(
            got.rows(),
            vec![vec![
                GraphValue::Integer(1),
                GraphValue::String(Bytes::from_static(b"x")),
                GraphValue::Double(0.3),
                GraphValue::Boolean(true),
                GraphValue::Null,
                GraphValue::List(vec![
                    GraphValue::Integer(1),
                    GraphValue::String(Bytes::from_static(b"a")),
                    GraphValue::List(vec![GraphValue::Integer(2)]),
                ]),
                GraphValue::Map(vec![
                    ("a".into(), GraphValue::Integer(1)),
                    ("b".into(), GraphValue::String(Bytes::from_static(b"c"))),
                ]),
            ]]
        );
        assert!(!got.statistics().cached_execution());
    }

    #[test]
    fn accepts_resp3_native_booleans_doubles_and_maps() {
        let got = decode_query_reply(reply(
            &["b", "d", "m"],
            vec![vec![
                cell(4, Value::Boolean(false)),
                cell(5, Value::Double(1.5)),
                cell(10, Value::Map(vec![(bulk("k"), cell(1, Value::Nil))])),
            ]],
        ))
        .unwrap();
        assert_eq!(
            got.rows()[0],
            vec![
                GraphValue::Boolean(false),
                GraphValue::Double(1.5),
                GraphValue::Map(vec![("k".into(), GraphValue::Null)]),
            ]
        );
    }

    #[test]
    fn non_finite_doubles_decode_with_either_nan_sign() {
        // FalkorDB sends a non-finite double as a string. glibc prints the NaN
        // that x86-64 computes for 0.0/0.0 as "-nan", and ARM's as "nan".
        let got = decode_query_reply(reply(
            &["a", "b", "c", "d"],
            vec![
                ["inf", "-inf", "nan", "-nan"]
                    .map(|s| cell(5, bulk(s)))
                    .to_vec(),
            ],
        ))
        .unwrap();
        let doubles: Vec<f64> = got.rows()[0]
            .iter()
            .map(|v| match v {
                GraphValue::Double(d) => *d,
                other => panic!("a double, got {other:?}"),
            })
            .collect();
        assert_eq!(doubles[..2], [f64::INFINITY, f64::NEG_INFINITY]);
        assert!(doubles[2..].iter().all(|d| d.is_nan()), "{doubles:?}");
    }

    #[test]
    fn a_reply_without_rows_has_only_statistics() {
        let got = decode_query_reply(Value::Array(vec![Value::Array(vec![
            bulk("Nodes created: 2"),
            bulk("Cached execution: 0"),
        ])]))
        .unwrap();
        assert!(got.columns().is_empty());
        assert!(got.rows().is_empty());
        assert_eq!(got.statistics().nodes_created(), 2);
    }

    #[test]
    fn an_empty_result_keeps_its_columns() {
        let got = decode_query_reply(reply(&["n"], vec![])).unwrap();
        assert_eq!(got.columns(), ["n"]);
        assert!(got.rows().is_empty());
    }

    #[test]
    fn an_entity_names_the_column_and_the_tag() {
        let err = decode_query_reply(reply(
            &["a"],
            vec![vec![cell(
                8,
                Value::Array(vec![
                    Value::Int(0),
                    Value::Array(vec![]),
                    Value::Array(vec![]),
                ]),
            )]],
        ))
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TypeError);
        let text = err.to_string();
        assert!(text.contains("row 1, column 1"), "{text}");
        assert!(text.contains("node (tag 8)"), "{text}");
        assert!(text.contains("ran on the server"), "{text}");
    }

    #[test]
    fn an_unknown_tag_inside_a_list_names_the_column() {
        let err = decode_query_reply(reply(
            &["l"],
            vec![vec![cell(6, Value::Array(vec![cell(99, Value::Nil)]))]],
        ))
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("row 1, column 1"), "{text}");
        assert!(text.contains("unknown graph value tag 99"), "{text}");
    }

    #[test]
    fn malformed_cells_are_errors_that_name_the_position_and_the_problem() {
        for (bad, problem) in [
            (
                bulk("not a cell"),
                "expected a [tag, payload] cell, got bulk string",
            ),
            (Value::Array(vec![Value::Int(3)]), "got 1 elements"),
            (
                Value::Array(vec![Value::Int(3), Value::Int(1), Value::Int(2)]),
                "got 3 elements",
            ),
            (Value::Array(vec![bulk("3"), Value::Int(1)]), "integer tag"),
            (cell(1, Value::Int(0)), "tag 1: expected a nil"),
            (cell(2, Value::Int(1)), "tag 2: expected a string"),
            (
                cell(2, Value::BulkString(vec![0xff, 0xfe].into())),
                "not valid UTF-8",
            ),
            (cell(3, bulk("1")), "tag 3: expected an integer"),
            (cell(4, bulk("yes")), "tag 4"),
            (cell(5, bulk("abc")), "tag 5"),
            (cell(6, Value::Int(1)), "tag 6: expected a list"),
            (cell(6, Value::Array(vec![cell(5, Value::Int(1))])), "tag 5"),
            (
                cell(10, Value::Array(vec![bulk("k")])),
                "key and value pairs",
            ),
            (
                cell(10, Value::Array(vec![Value::Int(1), cell(1, Value::Nil)])),
                "map key",
            ),
            (
                cell(10, Value::Map(vec![(Value::Int(1), cell(1, Value::Nil))])),
                "map key",
            ),
        ] {
            let err = one_cell(bad.clone()).expect_err(&format!("{bad:?} must fail"));
            assert_eq!(err.kind(), ErrorKind::TypeError, "{bad:?}");
            let text = err.to_string();
            assert!(text.contains("row 1, column 1"), "{text}");
            assert!(text.contains(problem), "{problem:?} in {text}");
        }
    }

    #[test]
    fn errors_never_quote_cell_content_or_column_names() {
        let secret = "s3cr3t-value";
        let not_utf8 = [secret.as_bytes(), &[0xff]].concat();
        for bad in [
            cell(3, bulk(secret)),
            cell(4, bulk(secret)),
            cell(5, bulk(secret)),
            cell(2, Value::BulkString(not_utf8.into())),
            cell(10, Value::Array(vec![bulk(secret)])),
            cell(10, Value::Array(vec![bulk(secret), bulk(secret)])),
        ] {
            // A column without an alias is named after its expression.
            let column = format!("'{secret}'");
            let err = decode_query_reply(reply(&[&column], vec![vec![bad]])).unwrap_err();
            assert!(!err.to_string().contains(secret), "{err}");
        }
    }

    #[test]
    fn a_server_error_anywhere_fails_the_call_with_that_error() {
        let rows = || Value::Array(vec![]);
        for bad in [
            // In place of the reply's parts.
            Value::Array(vec![server_error()]),
            Value::Array(vec![header(&["a"]), rows(), server_error()]),
            // In the header: an entry, a column type, a column name.
            Value::Array(vec![Value::Array(vec![server_error()]), rows(), stats()]),
            Value::Array(vec![
                Value::Array(vec![Value::Array(vec![server_error(), bulk("a")])]),
                rows(),
                stats(),
            ]),
            Value::Array(vec![
                Value::Array(vec![Value::Array(vec![Value::Int(1), server_error()])]),
                rows(),
                stats(),
            ]),
            // A row, a statistics line.
            Value::Array(vec![
                header(&["a"]),
                Value::Array(vec![server_error()]),
                stats(),
            ]),
            Value::Array(vec![
                header(&["a"]),
                rows(),
                Value::Array(vec![server_error()]),
            ]),
            // A cell, a tag, a payload, a list item, a map key.
            one_cell_reply(server_error()),
            one_cell_reply(Value::Array(vec![server_error(), Value::Nil])),
            one_cell_reply(cell(3, server_error())),
            one_cell_reply(cell(
                6,
                Value::Array(vec![cell(3, Value::Int(1)), server_error()]),
            )),
            one_cell_reply(cell(
                10,
                Value::Array(vec![server_error(), cell(1, Value::Nil)]),
            )),
        ] {
            let err = decode_query_reply(bad.clone()).unwrap_err();
            assert!(err.is_server_reply(), "{bad:?}: {err}");
            assert!(err.to_string().contains("inner failure"), "{err}");
        }
    }

    #[test]
    fn malformed_replies_are_errors_not_panics() {
        let bad_replies = [
            Value::Nil,
            Value::Okay,
            Value::Array(vec![]),
            Value::Array(vec![header(&["a"]), stats()]),
            Value::Array(vec![header(&["a"]), Value::Array(vec![]), stats(), stats()]),
            Value::Array(vec![Value::Int(1), Value::Array(vec![]), stats()]),
            Value::Array(vec![header(&["a"]), Value::Int(1), stats()]),
            Value::Array(vec![header(&["a"]), Value::Array(vec![]), Value::Int(1)]),
            Value::Array(vec![Value::Array(vec![Value::Int(1)])]),
            reply(&["a", "b"], vec![vec![cell(1, Value::Nil)]]),
            Value::Array(vec![
                header(&["a"]),
                Value::Array(vec![Value::Int(1)]),
                stats(),
            ]),
            Value::Array(vec![
                Value::Array(vec![Value::Array(vec![Value::Int(1), Value::Int(2)])]),
                Value::Array(vec![]),
                stats(),
            ]),
        ];
        for bad in bad_replies {
            let err = decode_query_reply(bad.clone()).expect_err(&format!("{bad:?} must fail"));
            assert_eq!(err.kind(), ErrorKind::TypeError, "{bad:?}");
        }
    }

    #[test]
    fn errors_name_the_row_and_column_by_position() {
        let err = decode_query_reply(reply(
            &["a", "b"],
            vec![
                vec![cell(3, Value::Int(1)), cell(3, Value::Int(2))],
                vec![cell(3, Value::Int(3)), cell(3, bulk("4"))],
            ],
        ))
        .unwrap_err();
        assert!(err.to_string().contains("row 2, column 2"), "{err}");
    }

    #[test]
    fn every_unsupported_tag_is_named_and_others_are_unknown() {
        for (tag, name) in [
            (7, "edge"),
            (8, "node"),
            (9, "path"),
            (11, "point"),
            (12, "vector_f32"),
            (13, "datetime"),
            (14, "date"),
            (15, "time"),
            (16, "duration"),
        ] {
            let err = one_cell(cell(tag, Value::Nil)).unwrap_err();
            let text = err.to_string();
            assert!(text.contains(&format!("{name} (tag {tag})")), "{text}");
            assert!(text.contains("not supported"), "{text}");
        }
        for tag in [0, 17, -1, i64::MAX] {
            let err = one_cell(cell(tag, Value::Nil)).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("unknown graph value tag {tag}")),
                "{err}"
            );
        }
    }

    #[test]
    fn a_map_with_a_duplicate_key_is_an_error() {
        let flat = |keys: &[String]| {
            Value::Array(
                keys.iter()
                    .flat_map(|k| [bulk(k), cell(1, Value::Nil)])
                    .collect(),
            )
        };
        // Pairwise for small maps, through a set for larger ones.
        for size in [2, 40] {
            let mut keys: Vec<String> = (0..size).map(|i| format!("k{i}")).collect();
            assert!(
                decode_query_reply(reply(&["m"], vec![vec![cell(10, flat(&keys))]])).is_ok(),
                "{size} distinct keys"
            );
            keys.push("k0".to_string());
            let err =
                decode_query_reply(reply(&["m"], vec![vec![cell(10, flat(&keys))]])).unwrap_err();
            assert!(err.to_string().contains("duplicate key"), "{err}");
        }
        let resp3 = Value::Map(vec![
            (bulk("k"), cell(1, Value::Nil)),
            (bulk("k"), cell(1, Value::Nil)),
        ]);
        let err = decode_query_reply(reply(&["m"], vec![vec![cell(10, resp3)]])).unwrap_err();
        assert!(err.to_string().contains("duplicate key"), "{err}");
    }

    #[test]
    fn nesting_up_to_the_limit_decodes_through_lists_and_maps() {
        let list = |inner| cell(6, Value::Array(vec![inner]));
        let map = |inner| cell(10, Value::Array(vec![bulk("k"), inner]));
        for wrap in [list, map] {
            let mut value = cell(3, Value::Int(1));
            for _ in 0..MAX_DEPTH {
                value = wrap(value);
            }
            assert!(one_cell(value.clone()).is_ok(), "{MAX_DEPTH} levels");
            let err = one_cell(wrap(value)).unwrap_err();
            assert!(err.to_string().contains("nests deeper"), "{err}");
        }
    }

    #[test]
    fn string_payloads_of_every_string_kind_decode() {
        for payload in [
            bulk("x"),
            Value::SimpleString("x".to_string()),
            Value::VerbatimString {
                format: redis::VerbatimFormat::Text,
                text: "x".to_string(),
            },
        ] {
            let got = decode_query_reply(reply(&["s"], vec![vec![cell(2, payload)]])).unwrap();
            assert_eq!(
                got.rows()[0][0],
                GraphValue::String(Bytes::from_static(b"x"))
            );
        }
    }

    #[test]
    fn a_statistics_line_that_is_not_utf8_is_kept_lossily() {
        let got = decode_query_reply(Value::Array(vec![Value::Array(vec![
            bulk("Nodes created: 1"),
            Value::BulkString(vec![b'N', 0xff, b':', b' ', b'1'].into()),
        ])]))
        .unwrap();
        assert_eq!(got.statistics().nodes_created(), 1);
        assert_eq!(got.statistics().lines()[1], "N\u{fffd}: 1");
    }
}
