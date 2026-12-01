// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Decodes FalkorDB's compact query replies into [`GraphReply`].

use super::value::{GraphReply, GraphStatistics, GraphValue, tag};
use bytes::Bytes;
use redis::{ErrorKind, RedisError, RedisResult, Value};

/// The deepest nesting of lists and maps the decoder follows. The parser
/// already caps a reply at 100 levels, two per compact list or map, so this
/// only bounds a `Value` built outside the parser.
const MAX_DEPTH: usize = 128;

fn decode_error(detail: String) -> RedisError {
    RedisError::from((
        ErrorKind::TypeError,
        "Could not decode the graph reply",
        detail,
    ))
}

/// Decodes a compact `GRAPH.QUERY` or `GRAPH.RO_QUERY` reply:
/// `[header, rows, statistics]`, or `[statistics]` when the query returns
/// nothing. String values keep the reply's buffers: they are checked for
/// UTF-8 in place, not copied.
pub(crate) fn decode_query_reply(reply: Value) -> RedisResult<GraphReply> {
    let Value::Array(parts) = reply else {
        return Err(decode_error(format!(
            "expected an array, got {}",
            kind(&reply)
        )));
    };
    // A run-time error arrives as the whole reply, so `send_command` has
    // already returned it; an error element inside the array is treated the
    // same way, should a server send one.
    let mut parts = parts;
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
        (1, Some(stats), None, None) => Ok(GraphReply {
            statistics: decode_statistics(stats)?,
            ..Default::default()
        }),
        (3, Some(header), Some(rows), Some(stats)) => {
            let columns = decode_header(header)?;
            let rows = decode_rows(rows, &columns)?;
            Ok(GraphReply {
                columns,
                rows,
                statistics: decode_statistics(stats)?,
            })
        }
        _ => Err(decode_error(format!("expected 1 or 3 elements, got {len}"))),
    }
}

fn decode_header(header: Value) -> RedisResult<Vec<String>> {
    let Value::Array(entries) = header else {
        return Err(decode_error(format!(
            "expected the header to be an array, got {}",
            kind(&header)
        )));
    };
    entries
        .into_iter()
        .map(|entry| match entry {
            // [column type, name]; FalkorDB always sends type 1.
            Value::Array(pair) if pair.len() == 2 => {
                let mut pair = pair.into_iter();
                pair.next();
                let name = pair.next().unwrap_or(Value::Nil);
                text(name).map_err(|e| decode_error(format!("column name: {e}")))
            }
            other => Err(decode_error(format!(
                "expected a header entry [type, name], got {}",
                kind(&other)
            ))),
        })
        .collect()
}

fn decode_rows(rows: Value, columns: &[String]) -> RedisResult<Vec<Vec<GraphValue>>> {
    let Value::Array(rows) = rows else {
        return Err(decode_error(format!(
            "expected the rows to be an array, got {}",
            kind(&rows)
        )));
    };
    rows.into_iter()
        .map(|row| decode_row(row, columns))
        .collect()
}

/// Decodes one row; the error names the column of the cell that failed.
fn decode_row(row: Value, columns: &[String]) -> RedisResult<Vec<GraphValue>> {
    let Value::Array(cells) = row else {
        return Err(decode_error(format!(
            "expected a row to be an array, got {}",
            kind(&row)
        )));
    };
    if cells.len() != columns.len() {
        return Err(decode_error(format!(
            "a row has {} cells for {} columns",
            cells.len(),
            columns.len()
        )));
    }
    cells
        .into_iter()
        .zip(columns)
        .map(|(cell, column)| {
            decode_cell(cell, 0).map_err(|e| match e {
                // A server error inside the reply fails the call with that
                // error, as a whole-reply error does.
                CellError::Server(err) => err.into(),
                CellError::Message(m) => decode_error(format!("column `{column}`: {m}")),
            })
        })
        .collect()
}

/// Why a cell didn't decode: a server error sent in its place, or a shape the
/// decoder doesn't accept (completed with the column by [`decode_row`]).
enum CellError {
    Server(redis::ServerError),
    Message(String),
}

impl From<String> for CellError {
    fn from(message: String) -> Self {
        CellError::Message(message)
    }
}

/// Decodes one `[tag, payload]` cell. A payload error names the tag.
fn decode_cell(cell: Value, depth: usize) -> Result<GraphValue, CellError> {
    if depth > MAX_DEPTH {
        return Err(format!("a value nests deeper than {MAX_DEPTH} levels").into());
    }
    let pair = match cell {
        Value::Array(pair) => pair,
        Value::ServerError(err) => return Err(CellError::Server(err)),
        other => {
            return Err(format!("expected a [tag, payload] cell, got {}", kind(&other)).into());
        }
    };
    if pair.len() != 2 {
        return Err(format!(
            "expected a [tag, payload] cell, got {} elements",
            pair.len()
        )
        .into());
    }
    let mut pair = pair.into_iter();
    let (Some(tag), Some(payload)) = (pair.next(), pair.next()) else {
        unreachable!("the length is checked above");
    };
    let Value::Int(tag) = tag else {
        return Err(format!("expected an integer tag, got {}", kind(&tag)).into());
    };
    if let Value::ServerError(err) = payload {
        return Err(CellError::Server(err));
    }
    // Errors found at this level name the tag; nested cells name their own.
    let here = |m: String| CellError::Message(format!("tag {tag}: {m}"));
    match tag {
        tag::NULL => Ok(GraphValue::Null),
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
                .map(|item| decode_cell(item, depth + 1))
                .collect::<Result<_, _>>()
                .map(GraphValue::List),
            other => Err(here(expected("a list", &other))),
        },
        tag::MAP => decode_map(payload, depth, here),
        tag::EDGE
        | tag::NODE
        | tag::PATH
        | tag::POINT
        | tag::VECTOR_F32
        | tag::DATETIME
        | tag::DATE
        | tag::TIME
        | tag::DURATION => Err(format!(
            "graph value type {} (tag {tag}) is not supported by this client version",
            tag_name(tag)
        )
        .into()),
        _ => Err(format!("unknown graph value tag {tag}").into()),
    }
}

/// A map is a flat `[key, cell, key, cell, …]` array; its keys are plain
/// strings. A RESP3 map is accepted too.
fn decode_map(
    payload: Value,
    depth: usize,
    here: impl Fn(String) -> CellError,
) -> Result<GraphValue, CellError> {
    let entry = |(key, cell): (Value, Value)| -> Result<(String, GraphValue), CellError> {
        let key = text(key).map_err(|m| here(format!("map key: {m}")))?;
        Ok((key, decode_cell(cell, depth + 1)?))
    };
    match payload {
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
            Ok(GraphValue::Map(entries))
        }
        Value::Map(pairs) => pairs
            .into_iter()
            .map(entry)
            .collect::<Result<_, _>>()
            .map(GraphValue::Map),
        other => Err(here(expected("a map", &other))),
    }
}

fn decode_statistics(stats: Value) -> RedisResult<GraphStatistics> {
    let Value::Array(lines) = stats else {
        return Err(decode_error(format!(
            "expected the statistics to be an array, got {}",
            kind(&stats)
        )));
    };
    let lines = lines
        .into_iter()
        .map(|line| text(line).map_err(|e| decode_error(format!("statistics: {e}"))))
        .collect::<RedisResult<_>>()?;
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

/// A string payload as an owned `String`, for column names, map keys and
/// statistics lines.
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
    format!("expected {what} payload, got {}", kind(got))
}

fn tag_name(tag: i64) -> &'static str {
    match tag {
        tag::EDGE => "edge",
        tag::NODE => "node",
        tag::PATH => "path",
        tag::POINT => "point",
        tag::VECTOR_F32 => "vector_f32",
        tag::DATETIME => "datetime",
        tag::DATE => "date",
        tag::TIME => "time",
        tag::DURATION => "duration",
        _ => "unknown",
    }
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
    fn error_text(err: RedisError) -> String {
        err.to_string()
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
        assert_eq!(got.columns, ["i", "s", "d", "b", "z", "l", "m"]);
        assert_eq!(
            got.rows,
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
        assert!(!got.statistics.cached_execution());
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
            got.rows[0],
            vec![
                GraphValue::Boolean(false),
                GraphValue::Double(1.5),
                GraphValue::Map(vec![("k".into(), GraphValue::Null)]),
            ]
        );
    }

    #[test]
    fn a_reply_without_rows_has_only_statistics() {
        let got = decode_query_reply(Value::Array(vec![Value::Array(vec![
            bulk("Nodes created: 2"),
            bulk("Cached execution: 0"),
        ])]))
        .unwrap();
        assert!(got.columns.is_empty());
        assert!(got.rows.is_empty());
        assert_eq!(got.statistics.nodes_created(), 2);
    }

    #[test]
    fn an_empty_result_keeps_its_columns() {
        let got = decode_query_reply(reply(&["n"], vec![])).unwrap();
        assert_eq!(got.columns, ["n"]);
        assert!(got.rows.is_empty());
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
        let text = error_text(err);
        assert!(text.contains("column `a`"), "{text}");
        assert!(text.contains("node (tag 8)"), "{text}");
    }

    #[test]
    fn an_unknown_tag_inside_a_list_names_the_column() {
        let err = decode_query_reply(reply(
            &["l"],
            vec![vec![cell(6, Value::Array(vec![cell(99, Value::Nil)]))]],
        ))
        .unwrap_err();
        let text = error_text(err);
        assert!(text.contains("column `l`"), "{text}");
        assert!(text.contains("unknown graph value tag 99"), "{text}");
    }

    #[test]
    fn malformed_cells_are_errors_not_panics() {
        let bad_cells = [
            bulk("not a cell"),
            Value::Array(vec![Value::Int(3)]),
            Value::Array(vec![bulk("3"), Value::Int(1)]),
            cell(3, bulk("1")),
            cell(4, bulk("yes")),
            cell(5, bulk("abc")),
            cell(2, Value::BulkString(vec![0xff, 0xfe].into())),
            cell(2, Value::Int(1)),
            cell(6, Value::Int(1)),
            cell(10, Value::Array(vec![bulk("k")])),
            cell(10, Value::Array(vec![Value::Int(1), cell(1, Value::Nil)])),
        ];
        for bad in bad_cells {
            let err = decode_query_reply(reply(&["c"], vec![vec![bad.clone()]]))
                .expect_err(&format!("{bad:?} must fail"));
            assert_eq!(err.kind(), ErrorKind::TypeError, "{bad:?}");
            assert!(error_text(err).contains("column `c`"), "{bad:?}");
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
    fn nesting_past_the_limit_is_an_error_not_a_stack_overflow() {
        let mut value = cell(3, Value::Int(1));
        for _ in 0..=MAX_DEPTH {
            value = cell(6, Value::Array(vec![value]));
        }
        let err = decode_query_reply(reply(&["deep"], vec![vec![value]])).unwrap_err();
        assert!(err.to_string().contains("nests deeper"), "{err}");
    }

    #[test]
    fn a_nested_error_fails_the_call_with_that_error() {
        let server_error = redis::parse_redis_value(b"-ERR inner failure\r\n").unwrap();
        for bad in [
            server_error.clone(),
            cell(3, server_error.clone()),
            cell(
                6,
                Value::Array(vec![cell(3, Value::Int(1)), server_error.clone()]),
            ),
        ] {
            let err = decode_query_reply(reply(&["c"], vec![vec![bad]])).unwrap_err();
            assert!(err.is_server_reply(), "{err}");
            assert!(err.to_string().contains("inner failure"), "{err}");
        }
    }

    #[test]
    fn payload_errors_name_the_tag() {
        for (bad, tag) in [
            (cell(3, bulk("1")), "tag 3"),
            (cell(4, bulk("yes")), "tag 4"),
            (cell(6, Value::Int(1)), "tag 6"),
            (cell(6, Value::Array(vec![cell(5, Value::Int(1))])), "tag 5"),
        ] {
            let err = decode_query_reply(reply(&["c"], vec![vec![bad]])).unwrap_err();
            assert!(err.to_string().contains(tag), "{err}");
            assert!(err.to_string().contains("column `c`"), "{err}");
        }
    }

    #[test]
    fn an_error_element_fails_the_call_with_that_error() {
        let server_error = redis::parse_redis_value(b"-Division by zero\r\n").unwrap();
        let err = decode_query_reply(Value::Array(vec![server_error])).unwrap_err();
        // redis-rs reads the first word as the error code, as for any error reply.
        assert!(err.is_server_reply(), "{err}");
        let text = err.to_string();
        assert!(
            text.contains("Division") && text.contains("by zero"),
            "{text}"
        );
    }

    #[test]
    fn errors_never_quote_cell_content() {
        let secret = "s3cr3t-value";
        let err = decode_query_reply(reply(&["c"], vec![vec![cell(3, bulk(secret))]])).unwrap_err();
        assert!(!err.to_string().contains(secret), "{err}");
    }
}
