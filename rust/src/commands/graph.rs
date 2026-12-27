// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
//! FalkorDB graph commands (`GRAPH.*`). Mirrors Python's `glide_graph` module.
//!
//! The graph name is an argument of every call, as a key is for
//! [`crate::commands::json::JsonCommands`]. glide-core builds each server
//! command and decodes FalkorDB's compact reply before the future resolves,
//! so a [`GraphResult`] holds typed values, not raw replies.
//!
//! ```rust,no_run
//! use glide::commands::graph::{GraphCommands, GraphQueryOptions};
//! # async fn demo(client: glide::GlideClient) -> glide::ValkeyResult<()> {
//! let res = client
//!     .graph_query(
//!         "social",
//!         "UNWIND range(1, 3) AS n RETURN n, n * 0.5 AS half",
//!         GraphQueryOptions::default(),
//!     )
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
//! a temporal value fails with a [`GlideError::Request`] that gives the
//! cell's row and column by position, counting from 1 (`row 1, column 2`
//! is `get(1)` of the first row). The query still runs on the server, so
//! a write is applied even when its result can't be decoded: return
//! properties (`n.name`) rather than the node itself.
//!
//! GLIDE's reply parser caps a reply at 100 nested RESP levels, and a list or
//! map in the compact reply takes two, so a value can nest at most 48 lists
//! or maps. A deeper value fails only that call, with a
//! [`GlideError::Request`], after the query has run on the server, so sending
//! it again runs it again.
//!
//! Every call waits for the client's request timeout. A
//! longer query fails with a [`GlideError::Timeout`] while it keeps running on
//! the server, so a write's outcome is then unknown; use a client with a
//! larger request timeout for long queries.
//!
//! While a raw `MULTI` is open on the client, a graph call fails, normally
//! before it is sent. If the client missed the `MULTI` and the server queued
//! the query, the call fails all the same, and `EXEC` runs the query.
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

/// Sends a typed graph request to glide-core's `Client::send_graph_command`
/// and converts the decoded reply into this crate's types; no `Cmd` is built.
/// Implemented by [`crate::GlideClient`] and [`crate::GlideClusterClient`].
#[doc(hidden)]
#[sealed::sealed(pub(crate))]
pub trait GraphDispatch {
    fn glide_graph_command<'a>(&'a self, request: GraphRequest) -> ValkeyFuture<'a, GraphResult>;
}

/// A typed graph request: glide-core's `GraphQuery`, already checked (no NUL
/// byte in the graph name or the query). Only [`GraphCommands`] builds one,
/// so nothing else reaches `send_graph_command` through [`GraphDispatch`].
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
        // A `ToSingleValkeyArg` writes exactly one argument; refuse rather
        // than send an empty name if an implementation breaks that.
        let mut args = graph.to_valkey_args().into_iter();
        let (Some(graph), None) = (args.next(), args.next()) else {
            return Err(GlideError::Request(
                "a graph name must be exactly one argument".into(),
            ));
        };
        GraphQuery::new(kind, graph, query)
            .map(|query| GraphRequest { query })
            .map_err(GlideError::from_redis_error)
    }

    pub(crate) fn into_query(self) -> GraphQuery {
        self.query
    }
}

/// Options for [`GraphCommands::graph_query`] and
/// [`GraphCommands::graph_ro_query`]. It has no options yet. Build it with
/// `GraphQueryOptions::default()`; options will be set through methods, so
/// adding one doesn't break callers. A struct literal doesn't compile:
///
/// ```compile_fail
/// let options = glide::GraphQueryOptions {};
/// ```
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct GraphQueryOptions {}

/// FalkorDB graph commands.
///
/// `Sync` is a supertrait so that code generic over `C: GraphCommands` can
/// call the methods: their futures borrow `&self` across an `.await`.
#[async_trait]
pub trait GraphCommands: GraphDispatch + Sync {
    /// Runs a Cypher query on `graph` (`GRAPH.QUERY`), on the primary that
    /// owns the graph's key.
    ///
    /// A [`GlideError::Timeout`] or [`GlideError::Connection`] after a write
    /// was sent means its outcome is unknown: check before retrying.
    async fn graph_query<K: ToSingleValkeyArg + Send>(
        &self,
        graph: K,
        query: &str,
        options: GraphQueryOptions,
    ) -> ValkeyResult<GraphResult> {
        // Destructured so that a new option fails to compile until it is sent.
        let GraphQueryOptions {} = options;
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
        options: GraphQueryOptions,
    ) -> ValkeyResult<GraphResult> {
        let GraphQueryOptions {} = options;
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
    /// A map, as key and value pairs in the server's key order. Keys are
    /// unique. Read it as a `HashMap` with [`GraphRow::get`] when the order
    /// doesn't matter.
    Map(Vec<(String, GraphValue)>),
}

impl GraphValue {
    /// Converts one value core decoded. The error is the detail of
    /// [`undecodable`]; the caller adds the cell's position.
    fn from_core(value: glide_core::graph::GraphValue) -> Result<Self, &'static str> {
        use glide_core::graph::GraphValue as Core;
        Ok(match value {
            Core::Null => GraphValue::Null,
            // The one copy into a `String`.
            Core::String(s) => GraphValue::String(s.as_str().to_owned()),
            Core::Integer(i) => GraphValue::Integer(i),
            Core::Boolean(b) => GraphValue::Boolean(b),
            Core::Double(d) => GraphValue::Double(d),
            Core::List(items) => GraphValue::List(
                items
                    .into_iter()
                    .map(GraphValue::from_core)
                    .collect::<Result<_, _>>()?,
            ),
            Core::Map(map) => GraphValue::Map(
                map.into_entries()
                    .into_iter()
                    .map(|(k, v)| Ok((k, GraphValue::from_core(v)?)))
                    .collect::<Result<_, &str>>()?,
            ),
            // Core's enum is non-exhaustive, so a type core adds later lands
            // here with no build error.
            _ => return Err(NO_CLIENT_TYPE),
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

/// The detail of the error for a value type core decoded but this client has
/// no type for.
const NO_CLIENT_TYPE: &str = "a graph value type this client version has no type for";

/// Converts core's rows. A value that doesn't convert fails the call with
/// [`undecodable`], naming its cell by position.
fn convert_rows(
    rows: Vec<Vec<glide_core::graph::GraphValue>>,
) -> ValkeyResult<Vec<Vec<GraphValue>>> {
    convert_rows_with(rows, GraphValue::from_core)
}

/// `convert_rows` with the per-cell conversion passed in, so a test can make
/// a cell fail: since core carries checked strings, no value core sends today
/// fails `from_core`.
fn convert_rows_with<T>(
    rows: Vec<Vec<T>>,
    convert: impl Fn(T) -> Result<GraphValue, &'static str>,
) -> ValkeyResult<Vec<Vec<GraphValue>>> {
    rows.into_iter()
        .zip(1..)
        .map(|(row, r)| {
            row.into_iter()
                .zip(1..)
                .map(|(value, c)| convert(value).map_err(|d| undecodable(r, c, d)))
                .collect()
        })
        .collect()
}

/// The error for a cell that doesn't convert, worded as core's error for a
/// reply it can't decode: the query ran on the server, so a write was
/// applied. It names the row and the column by position, from 1, never the
/// value or the column name, which can hold user data.
fn undecodable(row: usize, column: usize, detail: &str) -> GlideError {
    GlideError::from_redis_error(redis::RedisError::from((
        redis::ErrorKind::TypeError,
        "The graph query ran on the server, but its reply could not be decoded",
        format!("row {row}, column {column}: {detail}"),
    )))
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
/// Iterate it with `for row in &result`, and read a cell with [`GraphRow::get`].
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
            rows: convert_rows(rows)?,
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
    pub fn rows(&self) -> GraphRows<'_> {
        GraphRows {
            columns: &self.columns,
            rows: self.rows.iter(),
        }
    }
}

impl<'a> IntoIterator for &'a GraphResult {
    type Item = GraphRow<'a>;
    type IntoIter = GraphRows<'a>;

    fn into_iter(self) -> GraphRows<'a> {
        self.rows()
    }
}

/// An iterator over the rows of a [`GraphResult`].
#[derive(Clone, Debug)]
pub struct GraphRows<'a> {
    columns: &'a [String],
    rows: std::slice::Iter<'a, Vec<GraphValue>>,
}

impl<'a> Iterator for GraphRows<'a> {
    type Item = GraphRow<'a>;

    fn next(&mut self) -> Option<GraphRow<'a>> {
        let values = self.rows.next()?;
        Some(GraphRow {
            columns: self.columns,
            values,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.size_hint()
    }
}

impl ExactSizeIterator for GraphRows<'_> {}

/// One row of a [`GraphResult`].
#[derive(Clone, Copy, Debug)]
pub struct GraphRow<'a> {
    columns: &'a [String],
    values: &'a [GraphValue],
}

impl<'a> GraphRow<'a> {
    /// Reads the cell at `column`, a column name or a position, as `T`.
    ///
    /// The conversion is strict: an integer doesn't read as a `f64`, and a
    /// null reads only as `None` through an `Option`, or as
    /// [`GraphValue::Null`]. A missing column or a type mismatch is
    /// a [`GlideError::Request`]. It gives the column's index (from 0, as
    /// `get` takes it), never its name: a column name can hold user data, as
    /// in `RETURN 'secret'`.
    pub fn get<T: FromGraphValue>(&self, column: impl GraphColumnIndex) -> ValkeyResult<T> {
        let index = column.index_in(self.columns)?;
        T::from_graph_value(&self.values[index]).map_err(|e| {
            GlideError::Request(format!("graph column index {index}: {}", e.message()))
        })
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

/// A column of a [`GraphRow`]: its name (`&str`, `String`, `&String`) or its
/// position (`usize`).
#[sealed::sealed]
pub trait GraphColumnIndex {
    #[doc(hidden)]
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize>;
}

#[sealed::sealed]
impl GraphColumnIndex for usize {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        if *self < columns.len() {
            Ok(*self)
        } else {
            Err(GlideError::Request(format!(
                "graph column index {self} is out of range: the result has {} columns",
                columns.len()
            )))
        }
    }
}

#[sealed::sealed]
impl GraphColumnIndex for &str {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        columns
            .iter()
            .position(|c| c == self)
            // The name isn't repeated: a column name can hold user data.
            .ok_or_else(|| {
                GlideError::Request("the result has no graph column with that name".to_string())
            })
    }
}

#[sealed::sealed]
impl GraphColumnIndex for String {
    fn index_in(&self, columns: &[String]) -> ValkeyResult<usize> {
        self.as_str().index_in(columns)
    }
}

#[sealed::sealed]
impl GraphColumnIndex for &String {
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

    /// Code generic over the trait alone can call it (fails to compile
    /// without the `Sync` supertrait).
    #[allow(dead_code)]
    async fn generic_caller<C: GraphCommands>(client: &C) -> ValkeyResult<GraphResult> {
        client
            .graph_ro_query("g", "RETURN 1", GraphQueryOptions::default())
            .await
    }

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

    /// A broken `ToSingleValkeyArg` (zero or two arguments) is refused, not
    /// sent as an empty or truncated graph name.
    #[test]
    fn a_graph_name_that_is_not_one_argument_is_refused() {
        struct Args(usize);
        impl crate::ToValkeyArgs for Args {
            fn write_valkey_args<W: ?Sized + crate::ValkeyWrite>(&self, out: &mut W) {
                for _ in 0..self.0 {
                    out.write_arg(b"g");
                }
            }
        }
        impl ToSingleValkeyArg for Args {}
        for n in [0, 2] {
            assert!(
                matches!(
                    GraphRequest::new(GraphQueryKind::Query, Args(n), "RETURN 1"),
                    Err(GlideError::Request(m)) if m == "a graph name must be exactly one argument"
                ),
                "{n} arguments"
            );
        }
        assert!(GraphRequest::new(GraphQueryKind::Query, Args(1), "RETURN 1").is_ok());
    }

    /// Each getter reads its own counter: every line has a distinct value.
    #[test]
    fn every_statistic_reads_its_own_line() {
        let lines = [
            "Labels added: 1",
            "Labels removed: 2",
            "Nodes created: 3",
            "Nodes deleted: 4",
            "Properties set: 5",
            "Properties removed: 6",
            "Relationships created: 7",
            "Relationships deleted: 8",
            "Indices created: 9",
            "Indices deleted: 10",
            "Cached execution: 1",
            "Query internal execution time: 0.25 milliseconds",
        ];
        let reply =
            glide_core::graph::decode_query_reply(redis::Value::Array(vec![redis::Value::Array(
                lines
                    .iter()
                    .map(|l| redis::Value::BulkString(l.as_bytes().to_vec().into()))
                    .collect(),
            )]))
            .unwrap();
        let s = GraphResult::from_core(reply).unwrap().statistics().clone();
        assert_eq!(
            [
                s.labels_added(),
                s.labels_removed(),
                s.nodes_created(),
                s.nodes_deleted(),
                s.properties_set(),
                s.properties_removed(),
                s.relationships_created(),
                s.relationships_deleted(),
                s.indices_created(),
                s.indices_deleted(),
            ],
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        );
        assert!(s.cached_execution());
        assert_eq!(s.internal_execution_time(), 0.25);
        assert_eq!(s.lines(), lines);
    }

    fn result() -> GraphResult {
        GraphResult {
            columns: vec!["i".into(), "s".into(), "z".into(), "l".into(), "m".into()],
            rows: vec![vec![
                GraphValue::Integer(7),
                GraphValue::String("x".into()),
                GraphValue::Null,
                GraphValue::List(vec![GraphValue::Double(0.5), GraphValue::Double(1.5)]),
                GraphValue::Map(vec![("k".to_string(), GraphValue::Boolean(true))]),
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
    fn conversions_are_strict_and_name_the_column_by_position() {
        let res = result();
        let row = res.rows().next().unwrap();
        // A column name can hold user data (`RETURN 'secret'`), so errors
        // give the position `get` takes, never the name.
        for (err, expected) in [
            (
                row.get::<f64>("i").unwrap_err(),
                "graph column index 0: expected a double, got integer",
            ),
            (
                row.get::<i64>("z").unwrap_err(),
                "graph column index 2: expected an integer, got null",
            ),
            (
                row.get::<String>(3).unwrap_err(),
                "graph column index 3: expected a string, got list",
            ),
            (
                row.get::<Vec<i64>>("l").unwrap_err(),
                "graph column index 3: expected an integer, got double",
            ),
            (
                row.get::<bool>("s").unwrap_err(),
                "graph column index 1: expected a boolean, got string",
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
        match row.get::<i64>("secret") {
            Err(GlideError::Request(m)) => {
                assert!(m.contains("no graph column with that name"), "{m}");
                assert!(!m.contains("secret"), "the name is echoed: {m}");
            }
            other => panic!("expected a request error, got {other:?}"),
        }
        assert!(
            matches!(row.get::<i64>(5), Err(GlideError::Request(m)) if m.contains("graph column index 5 is out of range"))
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
            GraphValue::Map(vec![(
                "a".to_string(),
                GraphValue::List(vec![GraphValue::Null, GraphValue::Boolean(false)])
            )])
        );
    }

    /// A value that doesn't convert fails with core's wording for a reply it
    /// can't decode (the query ran) and the cell's row and column, from 1.
    /// Never the value.
    #[test]
    fn an_unconvertible_value_names_its_cell_and_says_the_query_ran() {
        use glide_core::graph::GraphValue as Core;
        let rows = vec![
            vec![Core::Integer(1), Core::Null],
            vec![Core::Null, Core::List(vec![Core::Integer(2)])],
        ];
        // No value core sends today fails `from_core`, so the list fails here.
        let err = convert_rows_with(rows, |value| match value {
            Core::List(_) => Err(NO_CLIENT_TYPE),
            value => GraphValue::from_core(value),
        })
        .unwrap_err();
        let GlideError::Request(text) = &err else {
            panic!("a request error, got {err:?}");
        };
        assert_eq!(
            text,
            &format!(
                "The graph query ran on the server, but its reply could not be decoded - \
                 TypeError: row 2, column 2: {NO_CLIENT_TYPE}"
            )
        );
    }

    /// A value type core decodes but this client has no type for reads as
    /// core's own error for a type it doesn't support: same wording, same
    /// position format, only the detail differs.
    #[test]
    fn a_value_type_without_a_client_type_reads_as_cores_error() {
        use redis::Value;
        // A node in row 1, column 1: core's error for a value it can't decode.
        let cell = Value::Array(vec![
            Value::Int(8),
            Value::Array(vec![
                Value::Int(0),
                Value::Array(vec![]),
                Value::Array(vec![]),
            ]),
        ]);
        let core = glide_core::graph::decode_query_reply(Value::Array(vec![
            Value::Array(vec![Value::Array(vec![
                Value::Int(1),
                Value::BulkString(b"n".to_vec().into()),
            ])]),
            Value::Array(vec![Value::Array(vec![cell])]),
            Value::Array(vec![]),
        ]))
        .unwrap_err();
        let GlideError::Request(core) = GlideError::from_redis_error(core) else {
            panic!("core's decode error is a request error");
        };
        let GlideError::Request(ours) = undecodable(1, 1, NO_CLIENT_TYPE) else {
            panic!("a request error");
        };
        let prefix = "The graph query ran on the server, but its reply could not be decoded - \
                      TypeError: row 1, column 1: ";
        assert!(core.starts_with(prefix), "{core}");
        assert_eq!(ours, format!("{prefix}{NO_CLIENT_TYPE}"));
    }

    /// Every case of the shared fixtures (glide-core/tests/graph_fixtures),
    /// decoded by core and converted by this client: columns, rows, the key
    /// order of maps, and the statistics each case lists.
    #[test]
    fn fixtures_convert_to_their_expected_values() {
        use redis::Value;
        use serde_json::Value as Json;

        // Read at run time: the fixtures live in glide-core, outside this
        // crate, so `include_str!` would break building the published crate's
        // tests. They are always there in the repository, which `tests/` (not
        // packaged) marks; only an unpacked crate skips.
        // Every `*.json` file in the folder, so a fixture file added later
        // reaches this conversion too.
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = manifest.join("../glide-core/tests/graph_fixtures");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if !manifest.join("tests").is_dir() => {
                eprintln!("skipped: no graph fixtures outside the repository");
                return;
            }
            Err(e) => panic!("can't read {}: {e}", dir.display()),
        };
        let mut paths: Vec<_> = entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        assert!(!paths.is_empty(), "no fixture files in {}", dir.display());

        // `server_reply`'s typed JSON (see the fixtures' README).
        fn resp(json: &Json) -> Value {
            let (kind, v) = json.as_object().unwrap().iter().next().unwrap();
            match kind.as_str() {
                "nil" => Value::Nil,
                "int" => Value::Int(v.as_i64().unwrap()),
                "bulk" => Value::BulkString(v.as_str().unwrap().as_bytes().to_vec().into()),
                "simple" => Value::SimpleString(v.as_str().unwrap().to_string()),
                "double" => Value::Double(match v.as_str() {
                    Some(text) => text.parse().unwrap(),
                    None => v.as_f64().unwrap(),
                }),
                "bool" => Value::Boolean(v.as_bool().unwrap()),
                "array" => Value::Array(v.as_array().unwrap().iter().map(resp).collect()),
                "map" => Value::Map(
                    v.as_array()
                        .unwrap()
                        .iter()
                        .map(|pair| (resp(&pair[0]), resp(&pair[1])))
                        .collect(),
                ),
                other => panic!("unknown typed JSON kind {other}"),
            }
        }

        // An `expected` row value. Maps compare as sets here; the key order
        // check below compares this client's order with core's, and core's
        // own fixture test pins core's order to `tagged`.
        fn same(got: &GraphValue, want: &Json) -> bool {
            match (got, want) {
                (GraphValue::Null, Json::Null) => true,
                (GraphValue::Boolean(g), Json::Bool(w)) => g == w,
                (GraphValue::String(g), Json::String(w)) => g == w,
                (GraphValue::Integer(g), Json::Number(w)) if !w.is_f64() => w.as_i64() == Some(*g),
                (GraphValue::Double(g), Json::Number(w)) if w.is_f64() => {
                    w.as_f64().unwrap().to_bits() == g.to_bits()
                }
                (GraphValue::Double(g), Json::Object(w)) => match w["double"].as_str().unwrap() {
                    "inf" => *g == f64::INFINITY,
                    "-inf" => *g == f64::NEG_INFINITY,
                    "nan" => g.is_nan(),
                    other => panic!("unknown non-finite double {other}"),
                },
                (GraphValue::List(g), Json::Array(w)) => {
                    g.len() == w.len() && g.iter().zip(w).all(|(g, w)| same(g, w))
                }
                (GraphValue::Map(g), Json::Object(w)) => {
                    g.len() == w.len()
                        && g.iter().all(|(k, v)| w.get(k).is_some_and(|w| same(v, w)))
                }
                _ => false,
            }
        }

        // The keys of a map in `server_reply`, in the server's order, at every
        // depth, to check that the conversion keeps them.
        fn map_keys(got: &GraphValue, out: &mut Vec<Vec<String>>) {
            match got {
                GraphValue::List(items) => items.iter().for_each(|v| map_keys(v, out)),
                GraphValue::Map(entries) => {
                    out.push(entries.iter().map(|(k, _)| k.clone()).collect());
                    entries.iter().for_each(|(_, v)| map_keys(v, out));
                }
                _ => {}
            }
        }
        fn core_map_keys(got: &glide_core::graph::GraphValue, out: &mut Vec<Vec<String>>) {
            use glide_core::graph::GraphValue as Core;
            match got {
                Core::List(items) => items.iter().for_each(|v| core_map_keys(v, out)),
                Core::Map(map) => {
                    let entries = map.entries();
                    out.push(entries.iter().map(|(k, _)| k.clone()).collect());
                    entries.iter().for_each(|(_, v)| core_map_keys(v, out));
                }
                _ => {}
            }
        }

        for path in &paths {
            let text = std::fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("can't read {}: {e}", path.display()));
            let fixtures: Json = serde_json::from_str(&text).unwrap();
            check_cases(&fixtures, &path.display().to_string());
        }

        fn check_cases(fixtures: &Json, file: &str) {
            let cases = fixtures["cases"].as_array().unwrap();
            assert!(!cases.is_empty(), "{file}: no cases");
            for case in cases {
                let name = format!("{file}: {}", case["name"].as_str().unwrap());
                let reply = glide_core::graph::decode_query_reply(resp(&case["server_reply"]))
                    .unwrap_or_else(|e| panic!("{name}: core decode: {e}"));
                let mut core_keys = Vec::new();
                reply
                    .rows()
                    .iter()
                    .flatten()
                    .for_each(|v| core_map_keys(v, &mut core_keys));
                let result = GraphResult::from_core(reply).unwrap();
                let expected = &case["expected"];

                let columns: Vec<&str> = expected["columns"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c.as_str().unwrap())
                    .collect();
                assert_eq!(result.columns(), columns, "{name}: columns");

                let rows = expected["rows"].as_array().unwrap();
                assert_eq!(result.len(), rows.len(), "{name}: row count");
                let mut keys = Vec::new();
                for (got, want) in result.rows().zip(rows) {
                    let want = want.as_array().unwrap();
                    assert_eq!(got.len(), want.len(), "{name}: cells");
                    for (g, w) in got.values().iter().zip(want) {
                        assert!(same(g, w), "{name}: got {g:?}, want {w}");
                        map_keys(g, &mut keys);
                    }
                }
                assert_eq!(keys, core_keys, "{name}: map key order");

                let stats = result.statistics();
                if let Some(want) = expected.get("statistics").and_then(Json::as_object) {
                    for (key, value) in want {
                        let counter =
                            |got: u64| assert_eq!(Some(got), value.as_u64(), "{name}: {key}");
                        match key.as_str() {
                            "cached_execution" => {
                                assert_eq!(
                                    Some(stats.cached_execution()),
                                    value.as_bool(),
                                    "{name}"
                                )
                            }
                            "internal_execution_time" => assert_eq!(
                                Some(stats.internal_execution_time()),
                                value.as_f64(),
                                "{name}"
                            ),
                            "labels_added" => counter(stats.labels_added()),
                            "labels_removed" => counter(stats.labels_removed()),
                            "nodes_created" => counter(stats.nodes_created()),
                            "nodes_deleted" => counter(stats.nodes_deleted()),
                            "properties_set" => counter(stats.properties_set()),
                            "properties_removed" => counter(stats.properties_removed()),
                            "relationships_created" => counter(stats.relationships_created()),
                            "relationships_deleted" => counter(stats.relationships_deleted()),
                            "indices_created" => counter(stats.indices_created()),
                            "indices_deleted" => counter(stats.indices_deleted()),
                            other => panic!("{name}: no client getter for statistic {other}"),
                        }
                    }
                }
            }
        }
    }
}
