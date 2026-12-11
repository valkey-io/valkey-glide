// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Decoded graph values, and the versioned tagged form core sends the bindings.
//!
//! # The tagged form
//!
//! For a typed graph call, `Client::send_command` returns this `Value`, which
//! every binding decodes the same way (the shared fixtures in
//! `glide-core/tests/graph_fixtures/` pin it):
//!
//! ```text
//! [version, columns, rows, statistics]
//! ```
//!
//! - `version`: an integer, [`GRAPH_REPLY_FORMAT_VERSION`]. A binding fails a
//!   reply whose version it doesn't know.
//! - `columns`: an array of bulk strings, the column names in `RETURN` order.
//! - `rows`: an array of rows; a row is an array of cells, one per column.
//! - `statistics`: a map, keyed by bulk strings:
//!   - `labels_added`, `labels_removed`, `nodes_created`, `nodes_deleted`,
//!     `properties_set`, `properties_removed`, `relationships_created`,
//!     `relationships_deleted`, `indices_created`, `indices_deleted`: integers,
//!     0 when the server didn't report the counter;
//!   - `cached_execution`: a boolean;
//!   - `internal_execution_time`: a double, in milliseconds;
//!   - `lines`: an array of bulk strings, every statistics line as the server
//!     sent it (invalid UTF-8 replaced with U+FFFD).
//!
//!   A binding ignores statistics keys it doesn't know.
//!
//! A cell is an array `[tag, payload]`:
//!
//! | Tag | Type | Payload |
//! |---|---|---|
//! | 1 | null | nil |
//! | 2 | string | bulk string, valid UTF-8 |
//! | 3 | integer | integer (64-bit) |
//! | 4 | boolean | boolean |
//! | 5 | double | double; may be infinite or NaN |
//! | 6 | list | array of cells |
//! | 10 | map | map of bulk-string keys (unique) to cells, in the server's key order |
//!
//! Tags 7–9 and 11–16 are reserved for the types later versions add (edge,
//! node, path, point, vector, temporal values); a binding fails a reply with a
//! tag it doesn't know.
//!
//! The tags are GLIDE's contract with the bindings; their numbers happen to
//! equal FalkorDB's compact-reply tags. [`GRAPH_REPLY_FORMAT_VERSION`] changes
//! only when an existing tag's payload, a statistics key's type or the outer
//! layout changes meaning. Adding a tag or a statistics key needs no change.

use bytes::Bytes;
use redis::Value;

/// The version of the tagged reply format that [`GraphReply::into_value`]
/// produces; see the module docs for what changes it.
pub const GRAPH_REPLY_FORMAT_VERSION: i64 = 1;

/// The tags of the tagged form, which equal FalkorDB's compact-reply tags.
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
    /// A map, in the order the server sent its keys, which are unique.
    ///
    /// Keys are `String`, not checked `Bytes` like [`GraphValue::String`]:
    /// they are short field names, and the Rust client wants `String` keys,
    /// so it moves them instead of copying. String values can be large, so
    /// they keep the reply's buffer.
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

/// The counters FalkorDB reports as `Name: value` statistics lines. A
/// counter's discriminant is its index in [`GraphStatistics`]'s array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counter {
    LabelsAdded,
    LabelsRemoved,
    NodesCreated,
    NodesDeleted,
    PropertiesSet,
    PropertiesRemoved,
    RelationshipsCreated,
    RelationshipsDeleted,
    IndicesCreated,
    IndicesDeleted,
}

impl Counter {
    /// Every counter, in discriminant order.
    const ALL: [Counter; 10] = [
        Counter::LabelsAdded,
        Counter::LabelsRemoved,
        Counter::NodesCreated,
        Counter::NodesDeleted,
        Counter::PropertiesSet,
        Counter::PropertiesRemoved,
        Counter::RelationshipsCreated,
        Counter::RelationshipsDeleted,
        Counter::IndicesCreated,
        Counter::IndicesDeleted,
    ];

    /// The name in the server's statistics line.
    fn line_name(self) -> &'static str {
        match self {
            Counter::LabelsAdded => "Labels added",
            Counter::LabelsRemoved => "Labels removed",
            Counter::NodesCreated => "Nodes created",
            Counter::NodesDeleted => "Nodes deleted",
            Counter::PropertiesSet => "Properties set",
            Counter::PropertiesRemoved => "Properties removed",
            Counter::RelationshipsCreated => "Relationships created",
            Counter::RelationshipsDeleted => "Relationships deleted",
            Counter::IndicesCreated => "Indices created",
            Counter::IndicesDeleted => "Indices deleted",
        }
    }

    /// The key in the tagged form's statistics map.
    fn key(self) -> &'static str {
        match self {
            Counter::LabelsAdded => "labels_added",
            Counter::LabelsRemoved => "labels_removed",
            Counter::NodesCreated => "nodes_created",
            Counter::NodesDeleted => "nodes_deleted",
            Counter::PropertiesSet => "properties_set",
            Counter::PropertiesRemoved => "properties_removed",
            Counter::RelationshipsCreated => "relationships_created",
            Counter::RelationshipsDeleted => "relationships_deleted",
            Counter::IndicesCreated => "indices_created",
            Counter::IndicesDeleted => "indices_deleted",
        }
    }
}

/// Query statistics: every line the server sent, plus the known counters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphStatistics {
    counters: [u64; Counter::ALL.len()],
    cached_execution: bool,
    internal_execution_time: f64,
    lines: Vec<String>,
}

impl GraphStatistics {
    /// Parses the statistics lines. A line it doesn't know, or whose value
    /// doesn't parse, is kept in [`Self::lines`] only, so a server that adds
    /// or changes a line doesn't fail the query.
    pub(crate) fn from_lines(lines: Vec<String>) -> Self {
        let mut stats = GraphStatistics::default();
        for line in &lines {
            let Some((name, value)) = line.split_once(": ") else {
                continue;
            };
            if let Some(&counter) = Counter::ALL.iter().find(|c| c.line_name() == name) {
                if let Ok(v) = value.parse() {
                    stats.counters[counter as usize] = v;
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

    fn count(&self, counter: Counter) -> u64 {
        self.counters[counter as usize]
    }
    /// `Labels added`, or 0 when the server didn't send the line.
    pub fn labels_added(&self) -> u64 {
        self.count(Counter::LabelsAdded)
    }
    /// `Labels removed`, or 0.
    pub fn labels_removed(&self) -> u64 {
        self.count(Counter::LabelsRemoved)
    }
    /// `Nodes created`, or 0.
    pub fn nodes_created(&self) -> u64 {
        self.count(Counter::NodesCreated)
    }
    /// `Nodes deleted`, or 0.
    pub fn nodes_deleted(&self) -> u64 {
        self.count(Counter::NodesDeleted)
    }
    /// `Properties set`, or 0.
    pub fn properties_set(&self) -> u64 {
        self.count(Counter::PropertiesSet)
    }
    /// `Properties removed`, or 0.
    pub fn properties_removed(&self) -> u64 {
        self.count(Counter::PropertiesRemoved)
    }
    /// `Relationships created`, or 0.
    pub fn relationships_created(&self) -> u64 {
        self.count(Counter::RelationshipsCreated)
    }
    /// `Relationships deleted`, or 0.
    pub fn relationships_deleted(&self) -> u64 {
        self.count(Counter::RelationshipsDeleted)
    }
    /// `Indices created`, or 0.
    pub fn indices_created(&self) -> u64 {
        self.count(Counter::IndicesCreated)
    }
    /// `Indices deleted`, or 0.
    pub fn indices_deleted(&self) -> u64 {
        self.count(Counter::IndicesDeleted)
    }
    /// Whether the server reused a cached execution plan.
    pub fn cached_execution(&self) -> bool {
        self.cached_execution
    }
    /// `Query internal execution time`, in milliseconds, or 0.
    pub fn internal_execution_time(&self) -> f64 {
        self.internal_execution_time
    }
    /// Every statistics line, as the server sent it, with invalid UTF-8
    /// replaced with U+FFFD.
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    fn into_value(self) -> Value {
        let mut map = Vec::with_capacity(Counter::ALL.len() + 3);
        for (counter, count) in Counter::ALL.iter().zip(self.counters) {
            let key = counter.key();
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
    /// `[GRAPH_REPLY_FORMAT_VERSION, columns, rows, statistics]`, as the module
    /// docs specify. Strings are moved, not copied.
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

    #[test]
    fn counters_are_listed_in_discriminant_order() {
        for (i, counter) in Counter::ALL.iter().enumerate() {
            assert_eq!(*counter as usize, i, "{counter:?}");
        }
    }

    #[test]
    fn every_counter_reads_its_own_line_and_key() {
        let lines: Vec<String> = Counter::ALL
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}: {}", c.line_name(), 100 + i))
            .chain(["No separator here".to_string()])
            .collect();
        let stats = GraphStatistics::from_lines(lines);
        let getters: [(Counter, u64); 10] = [
            (Counter::LabelsAdded, stats.labels_added()),
            (Counter::LabelsRemoved, stats.labels_removed()),
            (Counter::NodesCreated, stats.nodes_created()),
            (Counter::NodesDeleted, stats.nodes_deleted()),
            (Counter::PropertiesSet, stats.properties_set()),
            (Counter::PropertiesRemoved, stats.properties_removed()),
            (Counter::RelationshipsCreated, stats.relationships_created()),
            (Counter::RelationshipsDeleted, stats.relationships_deleted()),
            (Counter::IndicesCreated, stats.indices_created()),
            (Counter::IndicesDeleted, stats.indices_deleted()),
        ];
        for (counter, got) in getters {
            assert_eq!(got, 100 + counter as u64, "{counter:?}");
        }
        assert_eq!(stats.lines().len(), Counter::ALL.len() + 1);
        let Value::Map(map) = stats.into_value() else {
            panic!("statistics are a map");
        };
        for counter in Counter::ALL {
            assert!(
                map.contains(&(bulk(counter.key()), Value::Int(100 + counter as i64))),
                "{counter:?}"
            );
        }
    }

    #[test]
    fn a_counter_too_large_for_the_tagged_form_saturates() {
        let stats = GraphStatistics::from_lines(vec![format!("Nodes created: {}", u64::MAX)]);
        assert_eq!(stats.nodes_created(), u64::MAX);
        let Value::Map(map) = stats.into_value() else {
            panic!("statistics are a map");
        };
        assert!(map.contains(&(bulk("nodes_created"), Value::Int(i64::MAX))));
    }
}
