// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Decoded graph values, and the versioned tagged form core sends the bindings.
//!
//! # The tagged form
//!
//! For a typed graph call, `Client::send_command` returns this `Value`, which
//! every binding decodes the same way (the shared fixtures in
//! `glide-core/tests/graph_fixtures/` pin it). It is the same for RESP2 and
//! RESP3 clients: booleans, doubles and maps are always those `Value` types.
//!
//! ```text
//! [version, columns, rows, statistics]
//! ```
//!
//! - `version`: an integer, [`GRAPH_REPLY_FORMAT_VERSION`]. A binding fails a
//!   reply whose version it doesn't know.
//! - `columns`: an array of bulk strings (valid UTF-8), the column names in
//!   `RETURN` order. Empty, as are `rows`, for a query without `RETURN`.
//! - `rows`: an array of rows; a row is an array of cells, one per column.
//! - `statistics`: a map, keyed by bulk strings:
//!   - `labels_added`, `labels_removed`, `nodes_created`, `nodes_deleted`,
//!     `properties_set`, `properties_removed`, `relationships_created`,
//!     `relationships_deleted`, `indices_created`, `indices_deleted`:
//!     non-negative integers (saturating at `i64::MAX`), 0 when the server
//!     didn't report the counter;
//!   - `cached_execution`: a boolean, false when not reported;
//!   - `internal_execution_time`: a double, in milliseconds, 0.0 when not
//!     reported;
//!   - `lines`: an array of bulk strings, every statistics line as the server
//!     sent it (invalid UTF-8 replaced with U+FFFD).
//!
//!   Every key is always present. A binding ignores keys it doesn't know.
//!
//! A cell is an array `[tag, payload]`:
//!
//! | Tag | Type | Payload |
//! |---|---|---|
//! | 1 | null | nil |
//! | 2 | string | bulk string, valid UTF-8 |
//! | 3 | integer | integer (signed 64-bit) |
//! | 4 | boolean | boolean |
//! | 5 | double | double; may be infinite or NaN (of either sign) |
//! | 6 | list | array of cells |
//! | 10 | map | map of bulk-string keys (valid UTF-8, unique) to cells, in the server's key order |
//!
//! Tags 7–9 and 11–16 are reserved for the types later versions add (edge,
//! node, path, point, vector, temporal values); a binding fails a reply with a
//! tag it doesn't know.
//!
//! A binding checks the format version and fails an unknown tag; it relies
//! on everything else this section guarantees (the layout, each payload's
//! type, one cell per column, every statistics key with its type) and checks
//! none of it again. It decodes each known tag as core sends it. A reply
//! that breaks a guarantee is a bug in core. When decoding it raises, the
//! binding reports one malformed-reply error, raised where the reply is
//! decoded, that holds no value; a reply that breaks a guarantee without
//! raising can give wrong values. An unknown tag's error names its cell's
//! row and column, from 1.
//!
//! A failed call never returns this form: a server error, a `ClientError`, or
//! a `TypeError` for a reply that doesn't decode (the query has run by then)
//! is the command's error.
//!
//! The tags are GLIDE's contract with the bindings; their numbers happen to
//! equal FalkorDB's compact-reply tags. [`GRAPH_REPLY_FORMAT_VERSION`] changes
//! only when an existing tag's payload, a statistics key's type or the outer
//! layout changes meaning. Adding a tag or a statistics key needs no change:
//! a binding already fails a tag it doesn't know and ignores an unknown key,
//! and a binding ships with the core that sends the new tag. The fixtures'
//! `tagged_errors` give the errors a binding raises.

use std::fmt;

use bytes::Bytes;
use bytes_utils::Str;
use redis::{ErrorKind, RedisError, Value};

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
    /// A string. It keeps the reply's buffer rather than copying it.
    String(GraphString),
    /// A 64-bit integer.
    Integer(i64),
    /// A boolean.
    Boolean(bool),
    /// A double. The server rounds it to 15 significant digits.
    Double(f64),
    /// A list; each item keeps its own type.
    List(Vec<GraphValue>),
    /// A map; a decoded one keeps the order the server sent its keys in.
    Map(GraphMap),
}

/// A graph string: UTF-8, checked once when it is built, over the [`Bytes`]
/// buffer it is built from. Its field is private, so a `GraphString` is valid
/// UTF-8 however it was built; this doesn't compile:
///
/// ```compile_fail
/// let s = glide_core::graph::GraphString(Default::default());
/// ```
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct GraphString(Str);

impl GraphString {
    /// Checks that `bytes` is UTF-8, keeping the buffer. The error says where
    /// the UTF-8 breaks; the bytes are dropped with it.
    pub fn from_utf8(bytes: Bytes) -> Result<Self, std::str::Utf8Error> {
        Str::from_inner(bytes)
            .map(GraphString)
            .map_err(|err| err.utf8_error())
    }

    /// The string, with no further check.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The UTF-8 bytes, moved out.
    pub fn into_bytes(self) -> Bytes {
        self.0.into_inner()
    }
}

impl From<String> for GraphString {
    fn from(s: String) -> Self {
        GraphString(Str::from(s))
    }
}

impl From<&str> for GraphString {
    fn from(s: &str) -> Self {
        GraphString(Str::from(s))
    }
}

impl AsRef<str> for GraphString {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for GraphString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for GraphString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The detail of a duplicate-key error, from [`GraphMap::new`] and from the
/// decoder.
pub(crate) const DUPLICATE_KEY: &str = "a map has a duplicate key";

/// A graph map: entries with unique keys, checked when it is built, in the
/// order given (for a decoded map, the server's key order). Its field is
/// private; this doesn't compile:
///
/// ```compile_fail
/// let m = glide_core::graph::GraphMap(Vec::new());
/// ```
///
/// Keys are `String`, not [`GraphString`]: they are short field names, and
/// the Rust client wants `String` keys, so it moves them instead of copying.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphMap(Vec<(String, GraphValue)>);

impl GraphMap {
    /// A map of `entries`, in their order. A key that appears twice is a
    /// `ClientError`: Cypher maps have unique keys, and the bindings' map
    /// types would keep only one value. The error doesn't name the key, as
    /// graph errors never quote a reply's data: keys can be user data, and
    /// errors get logged.
    pub fn new(entries: Vec<(String, GraphValue)>) -> Result<Self, RedisError> {
        if has_duplicate_key(&entries) {
            return Err(RedisError::from((
                ErrorKind::ClientError,
                "Invalid graph map",
                DUPLICATE_KEY.to_string(),
            )));
        }
        Ok(GraphMap(entries))
    }

    /// The entries, in the order the map was built with.
    pub fn entries(&self) -> &[(String, GraphValue)] {
        &self.0
    }

    /// The entries, moved out.
    pub fn into_entries(self) -> Vec<(String, GraphValue)> {
        self.0
    }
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

/// A decoded query reply: the column names, the rows and the statistics.
///
/// Only the decoder builds one (or [`Default`], which is empty), so every row
/// holds one value per column. Its fields are private, read through the
/// methods below; this doesn't compile:
///
/// ```compile_fail
/// let reply = glide_core::graph::GraphReply {
///     columns: vec!["a".to_string()],
///     rows: vec![vec![]],
///     statistics: Default::default(),
/// };
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphReply {
    columns: Vec<String>,
    rows: Vec<Vec<GraphValue>>,
    statistics: GraphStatistics,
}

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
        let mut stats = GraphStatistics::default();
        for line in &lines {
            let Some((name, value)) = line.split_once(": ") else {
                continue;
            };
            if let Some(i) = COUNTERS.iter().position(|&(line, _)| line == name) {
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
        let mut map = Vec::with_capacity(COUNTERS.len() + 3);
        for (&(_, key), count) in COUNTERS.iter().zip(self.counters) {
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
            Value::Array(self.lines.into_iter().map(owned_bulk).collect()),
        ));
        Value::Map(map)
    }
}

/// Declares the counters FalkorDB reports as `Name: value` statistics lines:
/// each one's getter on [`GraphStatistics`], whose name is also its key in the
/// tagged form, and its name in the server's line.
macro_rules! counters {
    ($($variant:ident $getter:ident $line:literal,)*) => {
        /// A counter's index in [`GraphStatistics`]'s array and in [`COUNTERS`].
        #[derive(Clone, Copy)]
        enum Counter { $($variant),* }

        /// Each counter's statistics-line name and tagged-form key.
        const COUNTERS: &[(&str, &str)] = &[$(($line, stringify!($getter))),*];

        impl GraphStatistics {
            $(
                #[doc = concat!("`", $line, "`, or 0 when the server didn't send the line.")]
                pub fn $getter(&self) -> u64 {
                    self.counters[Counter::$variant as usize]
                }
            )*
        }
    };
}

counters! {
    LabelsAdded labels_added "Labels added",
    LabelsRemoved labels_removed "Labels removed",
    NodesCreated nodes_created "Nodes created",
    NodesDeleted nodes_deleted "Nodes deleted",
    PropertiesSet properties_set "Properties set",
    PropertiesRemoved properties_removed "Properties removed",
    RelationshipsCreated relationships_created "Relationships created",
    RelationshipsDeleted relationships_deleted "Relationships deleted",
    IndicesCreated indices_created "Indices created",
    IndicesDeleted indices_deleted "Indices deleted",
}

fn bulk(s: &'static str) -> Value {
    Value::BulkString(Bytes::from_static(s.as_bytes()))
}

fn owned_bulk(s: String) -> Value {
    Value::BulkString(s.into_bytes().into())
}

impl GraphValue {
    /// The tagged form: `[tag, payload]`, with the server's tag.
    pub fn into_value(self) -> Value {
        let (tag, payload) = match self {
            GraphValue::Null => (tag::NULL, Value::Nil),
            GraphValue::String(s) => (tag::STRING, Value::BulkString(s.into_bytes())),
            GraphValue::Integer(i) => (tag::INTEGER, Value::Int(i)),
            GraphValue::Boolean(b) => (tag::BOOLEAN, Value::Boolean(b)),
            GraphValue::Double(d) => (tag::DOUBLE, Value::Double(d)),
            GraphValue::List(items) => (
                tag::LIST,
                Value::Array(items.into_iter().map(GraphValue::into_value).collect()),
            ),
            GraphValue::Map(map) => (
                tag::MAP,
                Value::Map(
                    map.into_entries()
                        .into_iter()
                        .map(|(k, v)| (owned_bulk(k), v.into_value()))
                        .collect(),
                ),
            ),
        };
        Value::Array(vec![Value::Int(tag), payload])
    }
}

impl GraphReply {
    /// A reply of `rows` under `columns`, each row one value per column, as the
    /// decoder checks.
    pub(crate) fn new(
        columns: Vec<String>,
        rows: Vec<Vec<GraphValue>>,
        statistics: GraphStatistics,
    ) -> Self {
        debug_assert!(rows.iter().all(|row| row.len() == columns.len()));
        GraphReply {
            columns,
            rows,
            statistics,
        }
    }

    /// The column names, in the order of the `RETURN` clause.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The rows; each holds one value per column.
    pub fn rows(&self) -> &[Vec<GraphValue>] {
        &self.rows
    }

    /// The query statistics.
    pub fn statistics(&self) -> &GraphStatistics {
        &self.statistics
    }

    /// The columns, rows and statistics, moved out.
    pub fn into_parts(self) -> (Vec<String>, Vec<Vec<GraphValue>>, GraphStatistics) {
        (self.columns, self.rows, self.statistics)
    }

    /// The versioned tagged form the bindings decode:
    /// `[GRAPH_REPLY_FORMAT_VERSION, columns, rows, statistics]`, as the module
    /// docs specify. Strings are moved, not copied.
    pub fn into_value(self) -> Value {
        Value::Array(vec![
            Value::Int(GRAPH_REPLY_FORMAT_VERSION),
            Value::Array(self.columns.into_iter().map(owned_bulk).collect()),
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
            GraphValue::String("a".into()),
            GraphValue::Integer(-1),
            GraphValue::Boolean(true),
            GraphValue::Double(0.5),
            GraphValue::Map(GraphMap::new(vec![("k".into(), GraphValue::Integer(1))]).unwrap()),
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
    fn a_string_from_utf8_keeps_the_buffer() {
        let bytes = Bytes::from(b"caf\xc3\xa9".to_vec());
        let ptr = bytes.as_ptr();
        let s = GraphString::from_utf8(bytes).unwrap();
        assert_eq!(s.as_str(), "café");
        assert_eq!(format!("{s:?}"), "\"café\"");
        assert_eq!(s.into_bytes().as_ptr(), ptr, "not copied");
    }

    #[test]
    fn a_string_from_rust_text_keeps_it() {
        let s = GraphString::from("é".to_string());
        assert_eq!(s.as_str(), "é");
        assert_eq!(s.to_string(), "é");
        assert_eq!(GraphString::from("é").as_ref(), "é");
    }

    #[test]
    fn a_string_from_utf8_rejects_invalid_utf8() {
        let err = GraphString::from_utf8(Bytes::from_static(b"\xff\xfe")).unwrap_err();
        assert_eq!(err.valid_up_to(), 0);
        // A string cut inside a character is invalid too.
        assert!(GraphString::from_utf8(Bytes::from_static(b"caf\xc3")).is_err());
    }

    #[test]
    fn a_map_keeps_its_key_order() {
        let entries = vec![
            ("b".to_string(), GraphValue::Integer(1)),
            ("a".to_string(), GraphValue::Null),
        ];
        let map = GraphMap::new(entries.clone()).unwrap();
        assert_eq!(map.entries(), entries.as_slice());
        assert_eq!(map.into_entries(), entries);
    }

    #[test]
    fn a_map_rejects_a_duplicate_key_without_naming_it() {
        // Both sides of the pairwise / set threshold (16 entries).
        for len in [2, 16, 17, 64] {
            let mut entries: Vec<(String, GraphValue)> = (0..len - 1)
                .map(|i| (format!("key{i}"), GraphValue::Integer(i)))
                .collect();
            assert!(GraphMap::new(entries.clone()).is_ok(), "{len}");
            entries.push(("key0".to_string(), GraphValue::Null));
            let err = GraphMap::new(entries).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError, "{len}");
            assert!(!err.to_string().contains("key0"), "{err}");
        }
    }

    #[test]
    fn a_reply_reads_and_gives_back_its_parts() {
        let row = vec![GraphValue::Integer(1)];
        let reply = GraphReply::new(
            vec!["x".into()],
            vec![row.clone()],
            GraphStatistics::from_lines(vec!["Nodes created: 1".into()]),
        );
        assert_eq!(reply.columns(), ["x"]);
        assert_eq!(reply.rows(), std::slice::from_ref(&row));
        assert_eq!(reply.statistics().nodes_created(), 1);
        let (columns, rows, statistics) = reply.into_parts();
        assert_eq!(columns, ["x"]);
        assert_eq!(rows, [row]);
        assert_eq!(statistics.nodes_created(), 1);
    }

    #[test]
    fn reply_tagged_form_starts_with_the_format_version() {
        let reply = GraphReply::new(
            vec!["x".into()],
            vec![vec![GraphValue::Integer(1)]],
            GraphStatistics::from_lines(vec!["Nodes created: 1".into()]),
        );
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
    fn every_counter_reads_its_own_line_and_key() {
        let lines: Vec<String> = COUNTERS
            .iter()
            .enumerate()
            .map(|(i, (line, _))| format!("{line}: {}", 100 + i))
            .chain(["No separator here".to_string()])
            .collect();
        let stats = GraphStatistics::from_lines(lines);
        assert_eq!(stats.labels_added(), 100);
        assert_eq!(stats.indices_deleted(), 109);
        assert_eq!(stats.lines().len(), COUNTERS.len() + 1);
        let Value::Map(map) = stats.into_value() else {
            panic!("statistics are a map");
        };
        for (i, &(_, key)) in COUNTERS.iter().enumerate() {
            assert!(
                map.contains(&(bulk(key), Value::Int(100 + i as i64))),
                "{key}"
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
