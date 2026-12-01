// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Decoded graph values, and the versioned tagged form core sends the bindings.

use bytes::Bytes;
use redis::Value;

/// The version of the tagged reply format that [`GraphReply::into_value`]
/// produces. Bump it only when an existing tag's payload or the outer layout
/// changes meaning; a new tag needs no bump, since an unknown tag is already a
/// decode error in every binding.
pub const GRAPH_REPLY_FORMAT_VERSION: i64 = 1;

/// The tags FalkorDB uses in compact replies, kept in the tagged form.
pub(crate) mod tag {
    pub(crate) const NULL: i64 = 1;
    pub(crate) const STRING: i64 = 2;
    pub(crate) const INTEGER: i64 = 3;
    pub(crate) const BOOLEAN: i64 = 4;
    pub(crate) const DOUBLE: i64 = 5;
    pub(crate) const LIST: i64 = 6;
    pub(crate) const EDGE: i64 = 7;
    pub(crate) const NODE: i64 = 8;
    pub(crate) const PATH: i64 = 9;
    pub(crate) const MAP: i64 = 10;
    pub(crate) const POINT: i64 = 11;
    pub(crate) const VECTOR_F32: i64 = 12;
    pub(crate) const DATETIME: i64 = 13;
    pub(crate) const DATE: i64 = 14;
    pub(crate) const TIME: i64 = 15;
    pub(crate) const DURATION: i64 = 16;
}

/// One decoded cell of a graph reply.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GraphValue {
    /// Cypher `null`.
    Null,
    /// A string, as UTF-8 bytes. The decoder checks the UTF-8 and keeps the
    /// reply's buffer rather than copying it; a non-UTF-8 string is a decode
    /// error.
    String(Bytes),
    /// A 64-bit integer.
    Integer(i64),
    /// A boolean.
    Boolean(bool),
    /// A double. The server rounds it to 15 significant digits.
    Double(f64),
    /// A list; each item keeps its own type.
    List(Vec<GraphValue>),
    /// A map, in the order the server sent its keys.
    Map(Vec<(String, GraphValue)>),
}

/// A decoded query reply: the column names, the rows and the statistics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphReply {
    /// The column names, in the order of the `RETURN` clause.
    pub columns: Vec<String>,
    /// The rows; each holds one value per column.
    pub rows: Vec<Vec<GraphValue>>,
    /// The query statistics.
    pub statistics: GraphStatistics,
}

/// The counters FalkorDB reports as `Name: value` statistics lines, with the
/// key each one has in the tagged form.
const COUNTERS: [(&str, &str); 10] = [
    ("Labels added", "labels_added"),
    ("Labels removed", "labels_removed"),
    ("Nodes created", "nodes_created"),
    ("Nodes deleted", "nodes_deleted"),
    ("Properties set", "properties_set"),
    ("Properties removed", "properties_removed"),
    ("Relationships created", "relationships_created"),
    ("Relationships deleted", "relationships_deleted"),
    ("Indices created", "indices_created"),
    ("Indices deleted", "indices_deleted"),
];

/// Query statistics: every line the server sent, plus the known counters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphStatistics {
    counters: [u64; COUNTERS.len()],
    cached_execution: bool,
    internal_execution_time: f64,
    lines: Vec<String>,
}

impl GraphStatistics {
    /// Parses the statistics lines. A line it doesn't know, or whose value
    /// doesn't parse, is kept in [`Self::lines`] only, so a server that adds
    /// or changes a line doesn't fail the query.
    pub(crate) fn from_lines(lines: Vec<String>) -> Self {
        let mut stats = GraphStatistics {
            lines: Vec::new(),
            ..Default::default()
        };
        for line in &lines {
            let Some((name, value)) = line.split_once(": ") else {
                continue;
            };
            if let Some(i) = COUNTERS.iter().position(|(n, _)| *n == name) {
                if let Ok(v) = value.parse() {
                    stats.counters[i] = v;
                }
            } else if name == "Cached execution" {
                stats.cached_execution = value == "1";
            } else if name == "Query internal execution time"
                && let Some(ms) = value.strip_suffix(" milliseconds")
                && let Ok(ms) = ms.parse()
            {
                stats.internal_execution_time = ms;
            }
        }
        stats.lines = lines;
        stats
    }

    /// `Labels added`, or 0 when the server didn't send the line.
    pub fn labels_added(&self) -> u64 {
        self.counters[0]
    }
    /// `Labels removed`, or 0.
    pub fn labels_removed(&self) -> u64 {
        self.counters[1]
    }
    /// `Nodes created`, or 0.
    pub fn nodes_created(&self) -> u64 {
        self.counters[2]
    }
    /// `Nodes deleted`, or 0.
    pub fn nodes_deleted(&self) -> u64 {
        self.counters[3]
    }
    /// `Properties set`, or 0.
    pub fn properties_set(&self) -> u64 {
        self.counters[4]
    }
    /// `Properties removed`, or 0.
    pub fn properties_removed(&self) -> u64 {
        self.counters[5]
    }
    /// `Relationships created`, or 0.
    pub fn relationships_created(&self) -> u64 {
        self.counters[6]
    }
    /// `Relationships deleted`, or 0.
    pub fn relationships_deleted(&self) -> u64 {
        self.counters[7]
    }
    /// `Indices created`, or 0.
    pub fn indices_created(&self) -> u64 {
        self.counters[8]
    }
    /// `Indices deleted`, or 0.
    pub fn indices_deleted(&self) -> u64 {
        self.counters[9]
    }
    /// Whether the server reused a cached execution plan.
    pub fn cached_execution(&self) -> bool {
        self.cached_execution
    }
    /// `Query internal execution time`, in milliseconds, or 0.
    pub fn internal_execution_time(&self) -> f64 {
        self.internal_execution_time
    }
    /// Every statistics line, as the server sent it.
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    fn into_value(self) -> Value {
        let mut map = Vec::with_capacity(COUNTERS.len() + 3);
        for ((_, key), count) in COUNTERS.iter().zip(self.counters) {
            // Saturates: the server sends far smaller counts.
            map.push((
                bulk(key),
                Value::Int(i64::try_from(count).unwrap_or(i64::MAX)),
            ));
        }
        map.push((
            bulk("cached_execution"),
            Value::Boolean(self.cached_execution),
        ));
        map.push((
            bulk("internal_execution_time"),
            Value::Double(self.internal_execution_time),
        ));
        map.push((
            bulk("lines"),
            Value::Array(
                self.lines
                    .into_iter()
                    .map(|l| Value::BulkString(l.into_bytes().into()))
                    .collect(),
            ),
        ));
        Value::Map(map)
    }
}

fn bulk(s: &'static str) -> Value {
    Value::BulkString(Bytes::from_static(s.as_bytes()))
}

impl GraphValue {
    /// The tagged form: `[tag, payload]`, with the server's tag.
    pub fn into_value(self) -> Value {
        let (tag, payload) = match self {
            GraphValue::Null => (tag::NULL, Value::Nil),
            GraphValue::String(s) => (tag::STRING, Value::BulkString(s)),
            GraphValue::Integer(i) => (tag::INTEGER, Value::Int(i)),
            GraphValue::Boolean(b) => (tag::BOOLEAN, Value::Boolean(b)),
            GraphValue::Double(d) => (tag::DOUBLE, Value::Double(d)),
            GraphValue::List(items) => (
                tag::LIST,
                Value::Array(items.into_iter().map(GraphValue::into_value).collect()),
            ),
            GraphValue::Map(entries) => (
                tag::MAP,
                Value::Map(
                    entries
                        .into_iter()
                        .map(|(k, v)| (Value::BulkString(k.into_bytes().into()), v.into_value()))
                        .collect(),
                ),
            ),
        };
        Value::Array(vec![Value::Int(tag), payload])
    }
}

impl GraphReply {
    /// The versioned tagged form the bindings decode:
    /// `[1, columns, rows, statistics]`, each cell a `[tag, payload]` pair and
    /// the statistics a map. Strings are moved, not copied.
    pub fn into_value(self) -> Value {
        Value::Array(vec![
            Value::Int(GRAPH_REPLY_FORMAT_VERSION),
            Value::Array(
                self.columns
                    .into_iter()
                    .map(|c| Value::BulkString(c.into_bytes().into()))
                    .collect(),
            ),
            Value::Array(
                self.rows
                    .into_iter()
                    .map(|row| Value::Array(row.into_iter().map(GraphValue::into_value).collect()))
                    .collect(),
            ),
            self.statistics.into_value(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_parse_known_lines_and_keep_every_line() {
        let lines: Vec<String> = [
            "Labels added: 2",
            "Nodes created: 3",
            "Relationships created: 1",
            "Cached execution: 1",
            "Query internal execution time: 0.419292 milliseconds",
            "Graph version: 7",
            "Nodes deleted: not-a-number",
        ]
        .map(String::from)
        .to_vec();
        let stats = GraphStatistics::from_lines(lines.clone());
        assert_eq!(stats.labels_added(), 2);
        assert_eq!(stats.nodes_created(), 3);
        assert_eq!(stats.relationships_created(), 1);
        assert_eq!(stats.nodes_deleted(), 0);
        assert_eq!(stats.properties_set(), 0);
        assert!(stats.cached_execution());
        assert_eq!(stats.internal_execution_time(), 0.419292);
        assert_eq!(stats.lines(), lines.as_slice());
    }

    #[test]
    fn statistics_without_lines_are_zero() {
        let stats = GraphStatistics::from_lines(Vec::new());
        assert_eq!(stats.nodes_created(), 0);
        assert!(!stats.cached_execution());
        assert_eq!(stats.internal_execution_time(), 0.0);
        assert!(stats.lines().is_empty());
    }

    #[test]
    fn tagged_form_keeps_the_server_tags() {
        let value = GraphValue::List(vec![
            GraphValue::Null,
            GraphValue::String(Bytes::from_static(b"a")),
            GraphValue::Integer(-1),
            GraphValue::Boolean(true),
            GraphValue::Double(0.5),
            GraphValue::Map(vec![("k".into(), GraphValue::Integer(1))]),
        ]);
        let pair = |t: i64, p: Value| Value::Array(vec![Value::Int(t), p]);
        assert_eq!(
            value.into_value(),
            pair(
                6,
                Value::Array(vec![
                    pair(1, Value::Nil),
                    pair(2, Value::BulkString(b"a".to_vec().into())),
                    pair(3, Value::Int(-1)),
                    pair(4, Value::Boolean(true)),
                    pair(5, Value::Double(0.5)),
                    pair(
                        10,
                        Value::Map(vec![(
                            Value::BulkString(b"k".to_vec().into()),
                            pair(3, Value::Int(1))
                        )])
                    ),
                ])
            )
        );
    }

    #[test]
    fn reply_tagged_form_starts_with_the_format_version() {
        let reply = GraphReply {
            columns: vec!["x".into()],
            rows: vec![vec![GraphValue::Integer(1)]],
            statistics: GraphStatistics::from_lines(vec!["Nodes created: 1".into()]),
        };
        let Value::Array(parts) = reply.into_value() else {
            panic!("an array");
        };
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], Value::Int(1));
        assert_eq!(
            parts[1],
            Value::Array(vec![Value::BulkString(b"x".to_vec().into())])
        );
        let Value::Map(stats) = &parts[3] else {
            panic!("statistics are a map");
        };
        assert!(stats.contains(&(bulk("nodes_created"), Value::Int(1))));
        assert!(stats.contains(&(bulk("cached_execution"), Value::Boolean(false))));
    }
}
