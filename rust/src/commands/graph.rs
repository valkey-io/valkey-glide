// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! FalkorDB graph commands (`GRAPH.*`). Mirrors Python's `glide_graph` module.
//!
//! The graph name is an argument of every call, as a key is for
//! [`crate::commands::json::JsonCommands`]. glide-core builds each server
//! command and decodes FalkorDB's compact reply before the future resolves,
//! so a [`GraphResult`] holds typed values, not raw replies.
//!
//! ```rust,no_run
//! use glide::commands::graph::{GraphCommands, QueryOptions};
//! # async fn demo(client: glide::GlideClient) -> glide::ValkeyResult<()> {
//! let res = client
//!     .graph_query("social", "UNWIND range(1, 3) AS n RETURN n, n * 0.5 AS half", QueryOptions::default())
//!     .await?;
//! for row in &res {
//!     let n: i64 = row.get("n")?;
//!     let half: f64 = row.get(1)?;
//!     println!("{n} {half}");
//! }
//! # Ok(()) }
//! ```
//!
//! Raw `GRAPH.*` commands sent with [`crate::CustomCommand::custom_command`]
//! keep FalkorDB's raw replies.
//!
//! This version decodes null, string, integer, boolean, double, list and map
//! values. A query that returns a node, an edge, a path, a point, a vector or
//! a temporal value fails with a [`GlideError::Request`] naming the column.
//! The query still runs on the server, so a write is applied even when its
//! result can't be decoded: return properties (`n.name`) rather than the
//! node itself.
//!
//! A graph name or a query that holds a NUL byte is refused before anything
//! is sent, since FalkorDB would cut it there.
//!
//! Graph queries can't be added to a pipeline yet; send raw `GRAPH.*`
//! commands there.

use crate::ValkeyFuture;
use crate::ValkeyResult;
use crate::error::GlideError;
use crate::write::ToSingleValkeyArg;
use async_trait::async_trait;
use glide_core::graph::{GraphQuery, GraphQueryKind};
use std::collections::HashMap;

/// Sends a typed graph command through glide-core's graph hook.
/// Implemented by [`crate::GlideClient`] and [`crate::GlideClusterClient`].
#[doc(hidden)]
#[sealed::sealed(pub(crate))]
pub trait GraphDispatch {
    fn glide_graph_command<'a>(&'a self, request: GraphRequest) -> ValkeyFuture<'a, GraphResult>;
}

/// A typed graph request. Only [`GraphCommands`] builds one, so a raw command
/// can't be sent through [`GraphDispatch`] as a typed call.
#[doc(hidden)]
pub struct GraphRequest {
    query: GraphQuery,
}

impl GraphRequest {
    /// A `kind` query on `graph`. glide-core refuses a NUL byte in the graph
    /// name or the query, which FalkorDB would cut them at.
    fn new<K: ToSingleValkeyArg>(
        kind: GraphQueryKind,
        graph: K,
        query: &str,
    ) -> ValkeyResult<Self> {
        // A `ToSingleValkeyArg` writes exactly one argument.
        let graph = graph
            .to_valkey_args()
            .into_iter()
            .next()
            .unwrap_or_default();
        GraphQuery::new(kind, graph, query)
            .map(|query| GraphRequest { query })
            .map_err(GlideError::from_redis_error)
    }

    pub(crate) fn into_query(self) -> GraphQuery {
        self.query
    }
}

/// Options for [`GraphCommands::graph_query`] and
/// [`GraphCommands::graph_ro_query`]. It has no options yet. Its fields are
/// public, so write it as `QueryOptions { ..Default::default() }` or
/// `QueryOptions::default()`; both keep compiling when options are added.
#[derive(Clone, Debug, Default)]
pub struct QueryOptions {}

/// FalkorDB graph commands.
#[async_trait]
pub trait GraphCommands: GraphDispatch {
    /// Runs a Cypher query on `graph` (`GRAPH.QUERY`), on the primary that
    /// owns the graph's key.
    ///
    /// A [`GlideError::Timeout`] or [`GlideError::Connection`] after a write
    /// was sent means its outcome is unknown: check before retrying.
    async fn graph_query<K: ToSingleValkeyArg + Send>(
        &self,
        graph: K,
        query: &str,
        options: QueryOptions,
    ) -> ValkeyResult<GraphResult> {
        let QueryOptions {} = options;
        self.glide_graph_command(GraphRequest::new(GraphQueryKind::Query, graph, query)?)
            .await
    }

    /// Runs a read-only Cypher query on `graph` (`GRAPH.RO_QUERY`). It follows
    /// the client's read-from setting, so it may run on a replica. The server
    /// rejects a query that writes, and a graph that doesn't exist.
    async fn graph_ro_query<K: ToSingleValkeyArg + Send>(
        &self,
        graph: K,
        query: &str,
        options: QueryOptions,
    ) -> ValkeyResult<GraphResult> {
        let QueryOptions {} = options;
        self.glide_graph_command(GraphRequest::new(GraphQueryKind::RoQuery, graph, query)?)
            .await
    }
}

impl<T: GraphDispatch + Sync + ?Sized> GraphCommands for T {}

/// One decoded value of a graph reply.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GraphValue {
    /// Cypher `null`.
    Null,
    /// A string. Graph strings are text; a non-UTF-8 string fails the query.
    String(String),
    /// A 64-bit integer.
    Integer(i64),
    /// A boolean.
    Boolean(bool),
    /// A double. The server rounds it to 15 significant digits.
    Double(f64),
    /// A list; each item keeps its own type.
    List(Vec<GraphValue>),
    /// A map. Key order isn't kept.
    Map(HashMap<String, GraphValue>),
}

impl GraphValue {
    fn from_core(value: glide_core::graph::GraphValue) -> ValkeyResult<Self> {
        use glide_core::graph::GraphValue as Core;
        Ok(match value {
            Core::Null => GraphValue::Null,
            // Core checked the UTF-8; this is the one copy into a `String`.
            Core::String(s) => GraphValue::String(
                String::from_utf8(Vec::from(s))
                    .map_err(|_| GlideError::Request("a graph string is not valid UTF-8".into()))?,
            ),
            Core::Integer(i) => GraphValue::Integer(i),
            Core::Boolean(b) => GraphValue::Boolean(b),
            Core::Double(d) => GraphValue::Double(d),
            Core::List(items) => GraphValue::List(
                items
                    .into_iter()
                    .map(GraphValue::from_core)
                    .collect::<ValkeyResult<_>>()?,
            ),
            Core::Map(entries) => GraphValue::Map(
                entries
                    .into_iter()
                    .map(|(k, v)| Ok((k, GraphValue::from_core(v)?)))
                    .collect::<ValkeyResult<_>>()?,
            ),
            // Core's enum is non-exhaustive. Every value it decodes has a
            // variant here; a new one is added in the same change.
            _ => {
                return Err(GlideError::Request(
                    "a graph value type core decoded has no client type".into(),
                ));
            }
        })
    }

    /// The value's type, for error messages.
    fn type_name(&self) -> &'static str {
        match self {
            GraphValue::Null => "null",
            GraphValue::String(_) => "string",
            GraphValue::Integer(_) => "integer",
            GraphValue::Boolean(_) => "boolean",
            GraphValue::Double(_) => "double",
            GraphValue::List(_) => "list",
            GraphValue::Map(_) => "map",
        }
    }
}

/// Query statistics: the counters FalkorDB reports, and every line it sent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphStatistics {
    inner: glide_core::graph::GraphStatistics,
}

impl GraphStatistics {
    /// `Labels added`, or 0 when the server didn't send the line.
    pub fn labels_added(&self) -> u64 {
        self.inner.labels_added()
    }
    /// `Labels removed`, or 0.
    pub fn labels_removed(&self) -> u64 {
        self.inner.labels_removed()
    }
    /// `Nodes created`, or 0.
    pub fn nodes_created(&self) -> u64 {
        self.inner.nodes_created()
    }
    /// `Nodes deleted`, or 0.
    pub fn nodes_deleted(&self) -> u64 {
        self.inner.nodes_deleted()
    }
    /// `Properties set`, or 0.
    pub fn properties_set(&self) -> u64 {
        self.inner.properties_set()
    }
    /// `Properties removed`, or 0.
    pub fn properties_removed(&self) -> u64 {
        self.inner.properties_removed()
    }
    /// `Relationships created`, or 0.
    pub fn relationships_created(&self) -> u64 {
        self.inner.relationships_created()
    }
    /// `Relationships deleted`, or 0.
    pub fn relationships_deleted(&self) -> u64 {
        self.inner.relationships_deleted()
    }
    /// `Indices created`, or 0.
    pub fn indices_created(&self) -> u64 {
        self.inner.indices_created()
    }
    /// `Indices deleted`, or 0.
    pub fn indices_deleted(&self) -> u64 {
        self.inner.indices_deleted()
    }
    /// Whether the server reused a cached execution plan.
    pub fn cached_execution(&self) -> bool {
        self.inner.cached_execution()
    }
    /// `Query internal execution time`, in milliseconds, or 0.
    pub fn internal_execution_time(&self) -> f64 {
        self.inner.internal_execution_time()
    }
    /// Every statistics line, as the server sent it.
    pub fn lines(&self) -> &[String] {
        self.inner.lines()
    }
}

/// A decoded query result: column names, rows and statistics.
///
/// Iterate it with `for row in &result`, and read a cell with [`Row::get`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphResult {
    columns: Vec<String>,
    rows: Vec<Vec<GraphValue>>,
    statistics: GraphStatistics,
}

impl GraphResult {
    pub(crate) fn from_core(reply: glide_core::graph::GraphReply) -> ValkeyResult<Self> {
        let (columns, rows, statistics) = reply.into_parts();
        Ok(GraphResult {
            columns,
            rows: rows
                .into_iter()
                .map(|row| row.into_iter().map(GraphValue::from_core).collect())
                .collect::<ValkeyResult<_>>()?,
            statistics: GraphStatistics { inner: statistics },
        })
    }

    /// The column names, in the order of the `RETURN` clause.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The query statistics.
    pub fn statistics(&self) -> &GraphStatistics {
        &self.statistics
    }

    /// The number of rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the query returned no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows, in the order the server sent them.
    pub fn rows(&self) -> Rows<'_> {
        Rows {
            columns: &self.columns,
            rows: self.rows.iter(),
        }
    }
}

impl<'a> IntoIterator for &'a GraphResult {
    type Item = Row<'a>;
    type IntoIter = Rows<'a>;

    fn into_iter(self) -> Rows<'a> {
        self.rows()
    }
}

/// An iterator over the rows of a [`GraphResult`].
#[derive(Clone, Debug)]
pub struct Rows<'a> {
    columns: &'a [String],
    rows: std::slice::Iter<'a, Vec<GraphValue>>,
}

impl<'a> Iterator for Rows<'a> {
    type Item = Row<'a>;

    fn next(&mut self) -> Option<Row<'a>> {
        let values = self.rows.next()?;
        Some(Row {
            columns: self.columns,
            values,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.size_hint()
    }
}

impl ExactSizeIterator for Rows<'_> {}

/// One row of a [`GraphResult`].
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [GraphValue],
}

impl<'a> Row<'a> {
    /// Reads the cell at `column`, a column name or a position, as `T`.
    ///
    /// The conversion is strict: an integer doesn't read as a `f64`, and a
    /// null reads only as an `Option`. A missing column or a type mismatch is
    /// a [`GlideError::Request`] naming the column.
    pub fn get<T: FromGraphValue>(&self, column: impl ColumnIndex) -> ValkeyResult<T> {
        let index = column.index_in(self.columns)?;
        let name = &self.columns[index];
        T::from_graph_value(&self.values[index])
            .map_err(|e| GlideError::Request(format!("graph column `{name}`: {}", e.message())))
    }

    /// The row's values, in column order.
    pub fn values(&self) -> &'a [GraphValue] {
        self.values
    }

    /// The number of cells.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the row has no cells.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// A column of a [`Row`]: its name (`&str`, `String`, `&String`) or its
/// position (`usize`).
#[sealed::sealed]
pub trait ColumnIndex {
    #[doc(hidden)]
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize>;
}

#[sealed::sealed]
impl ColumnIndex for usize {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        if *self < columns.len() {
            Ok(*self)
        } else {
            Err(GlideError::Request(format!(
                "graph column {self} is out of range: the result has {} columns",
                columns.len()
            )))
        }
    }
}

#[sealed::sealed]
impl ColumnIndex for &str {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        columns
            .iter()
            .position(|c| c == self)
            .ok_or_else(|| GlideError::Request(format!("the result has no graph column `{self}`")))
    }
}

#[sealed::sealed]
impl ColumnIndex for String {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        self.as_str().index_in(columns)
    }
}

#[sealed::sealed]
impl ColumnIndex for &String {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        self.as_str().index_in(columns)
    }
}

/// Converts one decoded [`GraphValue`] to a Rust type, strictly: no silent
/// conversions between types.
pub trait FromGraphValue: Sized {
    /// Converts `value`, or fails naming the expected and actual types.
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self>;
}

fn mismatch<T>(expected: &str, got: &GraphValue) -> ValkeyResult<T> {
    Err(GlideError::Request(format!(
        "expected {expected}, got {}",
        got.type_name()
    )))
}

impl FromGraphValue for GraphValue {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        Ok(value.clone())
    }
}

impl FromGraphValue for String {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::String(s) => Ok(s.clone()),
            other => mismatch("a string", other),
        }
    }
}

impl FromGraphValue for i64 {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::Integer(i) => Ok(*i),
            other => mismatch("an integer", other),
        }
    }
}

impl FromGraphValue for f64 {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::Double(d) => Ok(*d),
            other => mismatch("a double", other),
        }
    }
}

impl FromGraphValue for bool {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::Boolean(b) => Ok(*b),
            other => mismatch("a boolean", other),
        }
    }
}

impl<T: FromGraphValue> FromGraphValue for Option<T> {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::Null => Ok(None),
            other => T::from_graph_value(other).map(Some),
        }
    }
}

impl<T: FromGraphValue> FromGraphValue for Vec<T> {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::List(items) => items.iter().map(T::from_graph_value).collect(),
            other => mismatch("a list", other),
        }
    }
}

impl<T: FromGraphValue> FromGraphValue for HashMap<String, T> {
    fn from_graph_value(value: &GraphValue) -> ValkeyResult<Self> {
        match value {
            GraphValue::Map(entries) => entries
                .iter()
                .map(|(k, v)| Ok((k.clone(), T::from_graph_value(v)?)))
                .collect(),
            other => mismatch("a map", other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// glide-core refuses a NUL byte before anything is sent; the client
    /// reports it as a request error.
    #[test]
    fn a_nul_byte_is_refused_before_sending() {
        for (graph, query, what) in [
            ("a\0b", "RETURN 1", "graph name"),
            ("g", "RETURN '\0'", "query"),
        ] {
            match GraphRequest::new(GraphQueryKind::Query, graph, query) {
                Err(GlideError::Request(m)) => {
                    assert!(
                        m.contains(&format!("a {what} can't contain a NUL byte")),
                        "{m}"
                    )
                }
                Err(other) => panic!("expected a request error, got {other:?}"),
                Ok(_) => panic!("a NUL byte in the {what} was accepted"),
            }
        }
        assert!(GraphRequest::new(GraphQueryKind::RoQuery, "g", "RETURN 1").is_ok());
    }

    fn result() -> GraphResult {
        GraphResult {
            columns: vec!["i".into(), "s".into(), "z".into(), "l".into(), "m".into()],
            rows: vec![vec![
                GraphValue::Integer(7),
                GraphValue::String("x".into()),
                GraphValue::Null,
                GraphValue::List(vec![GraphValue::Double(0.5), GraphValue::Double(1.5)]),
                GraphValue::Map(HashMap::from([(
                    "k".to_string(),
                    GraphValue::Boolean(true),
                )])),
            ]],
            statistics: GraphStatistics::default(),
        }
    }

    #[test]
    fn rows_read_by_name_and_position() {
        let res = result();
        assert_eq!(res.len(), 1);
        assert!(!res.is_empty());
        let row = res.rows().next().unwrap();
        assert_eq!(row.len(), 5);
        assert_eq!(row.get::<i64>("i").unwrap(), 7);
        assert_eq!(row.get::<i64>(0).unwrap(), 7);
        let name = String::from("i");
        assert_eq!(row.get::<i64>(&name).unwrap(), 7);
        assert_eq!(row.get::<i64>(name).unwrap(), 7);
        assert_eq!(row.get::<String>("s").unwrap(), "x");
        assert_eq!(row.get::<Option<i64>>("z").unwrap(), None);
        assert_eq!(row.get::<Option<String>>("s").unwrap(), Some("x".into()));
        assert_eq!(row.get::<Vec<f64>>("l").unwrap(), [0.5, 1.5]);
        assert_eq!(
            row.get::<HashMap<String, bool>>("m").unwrap(),
            HashMap::from([("k".to_string(), true)])
        );
        assert_eq!(row.get::<GraphValue>(2).unwrap(), GraphValue::Null);
        let mut seen = 0;
        for row in &res {
            assert_eq!(row.values().len(), 5);
            seen += 1;
        }
        assert_eq!(seen, 1);
    }

    #[test]
    fn conversions_are_strict_and_name_the_column() {
        let res = result();
        let row = res.rows().next().unwrap();
        for (err, expected) in [
            (
                row.get::<f64>("i").unwrap_err(),
                "graph column `i`: expected a double, got integer",
            ),
            (
                row.get::<i64>("z").unwrap_err(),
                "graph column `z`: expected an integer, got null",
            ),
            (
                row.get::<String>(3).unwrap_err(),
                "graph column `l`: expected a string, got list",
            ),
            (
                row.get::<Vec<i64>>("l").unwrap_err(),
                "graph column `l`: expected an integer, got double",
            ),
            (
                row.get::<bool>("s").unwrap_err(),
                "graph column `s`: expected a boolean, got string",
            ),
        ] {
            assert!(
                matches!(&err, GlideError::Request(m) if m == expected),
                "{err:?}"
            );
        }
    }

    #[test]
    fn a_missing_column_is_an_error() {
        let res = result();
        let row = res.rows().next().unwrap();
        assert!(
            matches!(row.get::<i64>("nope"), Err(GlideError::Request(m)) if m.contains("no graph column `nope`"))
        );
        assert!(
            matches!(row.get::<i64>(5), Err(GlideError::Request(m)) if m.contains("out of range"))
        );
    }

    #[test]
    fn core_replies_convert_with_their_statistics() {
        use redis::Value;
        let reply =
            glide_core::graph::decode_query_reply(redis::Value::Array(vec![redis::Value::Array(
                vec![redis::Value::BulkString(
                    b"Nodes created: 2".to_vec().into(),
                )],
            )]))
            .unwrap();
        let converted = GraphResult::from_core(reply).unwrap();
        assert_eq!(converted.statistics().nodes_created(), 2);
        assert!(converted.columns().is_empty());

        // A compact reply with one map cell: {a: [null, false]}.
        let cell = |tag: i64, payload: Value| Value::Array(vec![Value::Int(tag), payload]);
        let map = cell(
            10,
            Value::Array(vec![
                Value::BulkString(b"a".to_vec().into()),
                cell(
                    6,
                    Value::Array(vec![cell(1, Value::Nil), cell(4, Value::Boolean(false))]),
                ),
            ]),
        );
        let reply = glide_core::graph::decode_query_reply(Value::Array(vec![
            Value::Array(vec![Value::Array(vec![
                Value::Int(1),
                Value::BulkString(b"m".to_vec().into()),
            ])]),
            Value::Array(vec![Value::Array(vec![map])]),
            Value::Array(vec![]),
        ]))
        .unwrap();
        let converted = GraphResult::from_core(reply).unwrap();
        assert_eq!(
            converted
                .rows()
                .next()
                .unwrap()
                .get::<GraphValue>("m")
                .unwrap(),
            GraphValue::Map(HashMap::from([(
                "a".to_string(),
                GraphValue::List(vec![GraphValue::Null, GraphValue::Boolean(false)])
            )]))
        );
    }
}
