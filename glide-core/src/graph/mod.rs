// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! FalkorDB graph commands that glide-core builds and decodes.
//!
//! A typed graph call reaches core in one of two ways:
//!
//! - The bindings ask for the graph request types, which
//!   `RequestType::get_command` builds as a [`Cmd`] marked with
//!   [`Cmd::set_typed_graph_call`]. `Client::send_command` sees the mark,
//!   checks the command in `prepare`, sends it and returns
//!   [`GraphReply::into_value`], the versioned tagged form the bindings decode
//!   (specified in the `value` module).
//! - Rust callers build a [`GraphQuery`], checked when built, and pass it to
//!   `Client::send_graph_command`, which returns the [`GraphReply`] itself.
//!
//! Both paths check the graph name and the query in one function. Raw
//! `GRAPH.*` custom commands are never marked, so they go out unchanged and
//! keep their raw replies.
//!
//! # Limits
//!
//! - Typed calls can't be batched or sent on a scoped connection yet; raw
//!   `GRAPH.*` commands can. While a raw `MULTI` is open a typed call is
//!   refused: close the transaction with `EXEC` or `DISCARD` first.
//! - The reply parser caps a reply at 256 nested RESP levels. A cell is the
//!   fourth level and each compact list or map adds two, so a value can nest
//!   126 lists or maps deep; one more exceeds the cap.
//! - The bindings path decodes the reply into [`GraphValue`]s and then builds
//!   the tagged form from them: one extra allocation per cell. An in-place
//!   conversion could replace it later without changing the tagged form.

mod decode;
mod error;
mod value;

use redis::cluster_routing::RoutingInfo;
use redis::{Cmd, RedisResult, Value, cmd};

pub(crate) use decode::decode_reply;
pub(crate) use error::{GraphError, GraphResult, UnsupportedPlace};

/// Decodes a compact `GRAPH.QUERY` or `GRAPH.RO_QUERY` reply, as the graph
/// hook does. Public only for the shared fixture tests; not a stable API.
#[doc(hidden)]
pub use decode::decode_query_reply;
pub use value::{GRAPH_REPLY_FORMAT_VERSION, GraphReply, GraphStatistics, GraphValue};

/// Which typed graph query a [`GraphQuery`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GraphQueryKind {
    /// `GRAPH.QUERY`: any Cypher query, reads and writes. Without a route it
    /// goes to the graph's primary.
    Query,
    /// `GRAPH.RO_QUERY`: a read-only query; the server rejects a write.
    /// Without a route it follows the client's read-from setting, so it can go
    /// to a replica.
    RoQuery,
}

impl GraphQueryKind {
    /// Every kind, for matching a command name back to its kind. A new kind
    /// goes here too, or `prepare` refuses it.
    const ALL: [GraphQueryKind; 2] = [GraphQueryKind::Query, GraphQueryKind::RoQuery];

    /// The server command, the one place each name is spelled.
    fn command_name(self) -> &'static str {
        match self {
            GraphQueryKind::Query => "GRAPH.QUERY",
            GraphQueryKind::RoQuery => "GRAPH.RO_QUERY",
        }
    }

    /// The kind whose server command is `name`, matched exactly.
    fn from_command_name(name: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.command_name().as_bytes() == name)
    }
}

/// A typed graph query for `Client::send_graph_command`: the command, the
/// graph name and the query text. The name and the query are checked when it
/// is built, so a `GraphQuery` is always one core can send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphQuery {
    kind: GraphQueryKind,
    graph: Vec<u8>,
    query: Vec<u8>,
}

impl GraphQuery {
    /// A query of `kind` on `graph`.
    ///
    /// # Errors
    ///
    /// `ClientError` when the graph name or the query holds a NUL byte, which
    /// FalkorDB would cut them at.
    pub fn new(
        kind: GraphQueryKind,
        graph: impl Into<Vec<u8>>,
        query: impl Into<Vec<u8>>,
    ) -> RedisResult<Self> {
        let (graph, query) = (graph.into(), query.into());
        check_text(&graph, &query)?;
        Ok(GraphQuery { kind, graph, query })
    }

    /// Which command the query runs.
    pub fn kind(&self) -> GraphQueryKind {
        self.kind
    }

    /// The graph name.
    pub fn graph(&self) -> &[u8] {
        &self.graph
    }

    /// The query text.
    pub fn query(&self) -> &[u8] {
        &self.query
    }

    /// The server command: the query's command, graph name and text, plus the
    /// `--compact` reply form [`decode_query_reply`] decodes.
    pub(crate) fn to_cmd(&self) -> Cmd {
        const COMPACT: &str = "--compact";
        let name = self.kind.command_name();
        let size = name.len() + self.graph.len() + self.query.len() + COMPACT.len();
        let mut cmd = Cmd::with_capacity(4, size);
        cmd.arg(name).arg(&self.graph).arg(&self.query).arg(COMPACT);
        cmd
    }
}

/// The server command for `kind`, marked as a typed graph call, as
/// `RequestType::get_command` builds the graph request types. The caller adds
/// the graph name and the query; `prepare` checks them.
pub(crate) fn typed_command(kind: GraphQueryKind) -> Cmd {
    let mut cmd = cmd(kind.command_name());
    cmd.set_typed_graph_call(true);
    cmd
}

fn argument_error(detail: impl Into<String>) -> GraphError {
    GraphError::Invalid(detail.into())
}

/// The check both paths share: FalkorDB cuts the graph name
/// (FalkorDB/FalkorDB#4138) and the query at their first NUL byte, so the
/// query would run on another graph, in a slot this name doesn't hash to, or
/// only its part before the NUL would run. Raw `GRAPH.*` commands are sent as
/// given.
fn check_text(graph: &[u8], query: &[u8]) -> GraphResult<()> {
    for (text, what) in [(graph, "graph name"), (query, "query")] {
        if text.contains(&0) {
            return Err(argument_error(format!("a {what} can't contain a NUL byte")));
        }
    }
    Ok(())
}

/// Checks a marked command from the bindings and completes it in place, so
/// that path builds no second command (appending `--compact` may grow its
/// buffer once).
///
/// The command takes exactly the graph name and the query text, checked as
/// [`GraphQuery::new`] checks them; core adds `--compact`, the reply form
/// [`decode_query_reply`] decodes. It goes to one node: a multi-node route
/// would merge the nodes' replies into a form that isn't a query reply.
pub(crate) fn prepare(cmd: &mut Cmd, routing: Option<&RoutingInfo>) -> GraphResult<()> {
    if !cmd.is_typed_graph_call()
        || cmd
            .arg_idx(0)
            .and_then(GraphQueryKind::from_command_name)
            .is_none()
    {
        return Err(argument_error("not a typed graph command"));
    }
    if matches!(routing, Some(RoutingInfo::MultiNode(_))) {
        return Err(argument_error(
            "a graph query goes to one node; route it to a single node",
        ));
    }
    let args = cmd.args_iter().len() - 1;
    let (Some(graph), Some(query), 2) = (cmd.arg_idx(1), cmd.arg_idx(2), args) else {
        return Err(argument_error(format!(
            "a graph query takes a graph name and a query, got {args} arguments"
        )));
    };
    check_text(graph, query)?;
    cmd.arg("--compact");
    Ok(())
}

/// Fails a typed graph call bound for `place`, before anything is sent:
/// batches and scoped connections skip the graph hook, so it would go out
/// without `--compact` and its reply would come back undecoded. Raw `GRAPH.*`
/// commands go there as before. For the places that skip the hook (`Batch`,
/// `ScopedConnection`); the hook refuses `OpenMulti` itself.
pub(crate) fn refuse_typed(cmd: &Cmd, place: UnsupportedPlace) -> GraphResult<()> {
    if cmd.is_typed_graph_call() {
        return Err(GraphError::Unsupported(place));
    }
    Ok(())
}

/// Fails a typed graph call whose reply is `QUEUED`: a transaction was open on
/// the connection although the client's tracking said otherwise (a raw
/// `DISCARD` the server rejected, a `MULTI` that only some nodes accepted). The
/// server queued the query, so `EXEC` will run it and return its raw reply;
/// nothing has run yet.
pub(crate) fn refuse_queued(reply: &Value) -> GraphResult<()> {
    if matches!(reply, Value::SimpleString(status) if status == "QUEUED") {
        return Err(GraphError::Queued);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis::{ErrorKind, RedisError};

    fn args(cmd: &Cmd) -> Vec<Vec<u8>> {
        cmd.args_iter()
            .map(|a| match a {
                redis::Arg::Simple(b) => b.to_vec(),
                redis::Arg::Cursor => b"<cursor>".to_vec(),
            })
            .collect()
    }

    #[test]
    fn typed_command_is_marked_and_a_raw_one_is_not() {
        assert!(typed_command(GraphQueryKind::Query).is_typed_graph_call());
        assert!(!cmd("GRAPH.QUERY").is_typed_graph_call());
        let mut cloned = typed_command(GraphQueryKind::Query);
        cloned.arg("g");
        assert!(cloned.clone().is_typed_graph_call());
    }

    #[test]
    fn a_graph_query_checks_its_text_when_built() {
        let query = GraphQuery::new(GraphQueryKind::RoQuery, "social", "RETURN 1").unwrap();
        assert_eq!(query.kind(), GraphQueryKind::RoQuery);
        assert_eq!(query.graph(), b"social");
        assert_eq!(query.query(), b"RETURN 1");
        let cases: [(&[u8], &[u8], &str); 2] = [
            (b"victim\0x", b"RETURN 1", "graph name"),
            (b"g", b"MATCH (n) RETURN n\0 CREATE (:N)", "query"),
        ];
        for (graph, text, what) in cases {
            let err = GraphQuery::new(GraphQueryKind::Query, graph, text).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError);
            assert!(
                err.to_string()
                    .contains(&format!("a {what} can't contain a NUL")),
                "{err}"
            );
        }
    }

    #[test]
    fn a_graph_query_builds_its_server_command() {
        for (kind, name) in [
            (GraphQueryKind::Query, "GRAPH.QUERY"),
            (GraphQueryKind::RoQuery, "GRAPH.RO_QUERY"),
        ] {
            let cmd = GraphQuery::new(kind, "social", "RETURN 1")
                .unwrap()
                .to_cmd();
            assert_eq!(
                args(&cmd),
                [
                    name.as_bytes(),
                    b"social".as_slice(),
                    b"RETURN 1",
                    b"--compact"
                ]
            );
        }
    }

    #[test]
    fn prepare_appends_compact_to_a_query() {
        for (kind, name) in [
            (GraphQueryKind::Query, "GRAPH.QUERY"),
            (GraphQueryKind::RoQuery, "GRAPH.RO_QUERY"),
        ] {
            let mut cmd = typed_command(kind);
            cmd.arg("social").arg("RETURN 1");
            prepare(&mut cmd, None).unwrap();
            assert_eq!(
                args(&cmd),
                [
                    name.as_bytes(),
                    b"social".as_slice(),
                    b"RETURN 1",
                    b"--compact"
                ]
            );
        }
    }

    #[test]
    fn compression_never_rebuilds_a_typed_command() {
        // The bindings rebuild a command with `Cmd::new()` to compress its
        // arguments, which would drop the flag. They only do it for names that
        // `from_command_name` knows, so graph names must stay out of it.
        use crate::compression::CommandCompressionBehavior;
        use crate::request_type::RequestType;
        for name in ["GRAPH.QUERY", "GRAPH.RO_QUERY", "graph.query"] {
            assert!(RequestType::from_command_name(name).is_none(), "{name}");
        }
        for request in [RequestType::GraphQuery, RequestType::GraphRoQuery] {
            assert!(matches!(
                request.compression_behavior(),
                CommandCompressionBehavior::NoCompression
            ));
            assert!(request.get_command().unwrap().is_typed_graph_call());
        }
    }

    /// The numbers are shared with every binding's protobuf and FFI enums.
    #[cfg(feature = "proto")]
    #[test]
    fn graph_request_types_keep_their_numbers_through_protobuf() {
        use crate::command_request::RequestType as ProtobufRequestType;
        use crate::request_type::RequestType;
        for (number, request) in [
            (2201, RequestType::GraphQuery),
            (2202, RequestType::GraphRoQuery),
        ] {
            assert_eq!(request as u32, number);
            let from_protobuf = RequestType::from(
                ::protobuf::EnumOrUnknown::<ProtobufRequestType>::from_i32(number as i32),
            );
            assert_eq!(from_protobuf as u32, number, "{number}");
        }
    }

    #[test]
    fn prepare_rejects_other_argument_counts() {
        // A third argument is refused even when it is `--compact`: core adds
        // that itself.
        for extra in [
            &[][..],
            &["g"],
            &["g", "RETURN 1", "--compact"],
            &["g", "RETURN 1", "TIMEOUT", "5"],
        ] {
            let mut cmd = typed_command(GraphQueryKind::Query);
            for a in extra {
                cmd.arg(*a);
            }
            let err = RedisError::from(prepare(&mut cmd, None).unwrap_err());
            assert_eq!(err.kind(), ErrorKind::ClientError, "{extra:?}");
        }
    }

    #[test]
    fn prepare_rejects_a_command_that_is_not_a_typed_graph_query() {
        // Another graph command, an unmarked query, a lowercase name, a name
        // with the query's name as a prefix or with a trailing space, an empty
        // name.
        let marked = |name| {
            let mut cmd = cmd(name);
            cmd.set_typed_graph_call(true);
            cmd
        };
        for mut cmd in [
            marked("GRAPH.DELETE"),
            cmd("GRAPH.QUERY"),
            marked("graph.query"),
            marked("GRAPH.QUERYX"),
            marked("GRAPH.QUERY "),
            marked(""),
        ] {
            cmd.arg("g").arg("RETURN 1");
            assert_eq!(
                RedisError::from(prepare(&mut cmd, None).unwrap_err()).kind(),
                ErrorKind::ClientError
            );
        }
    }

    #[test]
    fn prepare_rejects_a_nul_byte_in_the_graph_name_or_the_query() {
        let cases: [(&[u8], &[u8], &str); 2] = [
            (b"victim\0x", b"RETURN 1", "graph name"),
            (b"g", b"MATCH (n) RETURN n\0 CREATE (:N)", "query"),
        ];
        for kind in GraphQueryKind::ALL {
            for (graph, query, what) in cases {
                let mut cmd = typed_command(kind);
                cmd.arg(graph).arg(query);
                let err = RedisError::from(prepare(&mut cmd, None).unwrap_err());
                assert_eq!(err.kind(), ErrorKind::ClientError);
                assert!(
                    err.to_string()
                        .contains(&format!("a {what} can't contain a NUL")),
                    "{err}"
                );
                assert_eq!(args(&cmd).len(), 3, "nothing is appended");
            }
        }
    }

    #[test]
    fn prepare_takes_a_single_node_route_and_rejects_a_multi_node_one() {
        use redis::cluster_routing::{
            MultipleNodeRoutingInfo, ResponsePolicy, Route, SingleNodeRoutingInfo, SlotAddr,
        };
        let query = || {
            let mut cmd = typed_command(GraphQueryKind::RoQuery);
            cmd.arg("g").arg("RETURN 1");
            cmd
        };
        let single = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
            0,
            SlotAddr::ReplicaOptional,
        )));
        prepare(&mut query(), Some(&single)).unwrap();
        for multi in [
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
            RoutingInfo::MultiNode((
                MultipleNodeRoutingInfo::AllNodes,
                Some(ResponsePolicy::AllSucceeded),
            )),
        ] {
            let err = RedisError::from(prepare(&mut query(), Some(&multi)).unwrap_err());
            assert_eq!(err.kind(), ErrorKind::ClientError, "{multi:?}");
        }
    }

    #[test]
    fn a_typed_call_is_refused_where_the_hook_does_not_run() {
        let mut raw = cmd("GRAPH.QUERY");
        raw.arg("g").arg("RETURN 1");
        assert!(refuse_typed(&raw, UnsupportedPlace::Batch).is_ok());
        let err = RedisError::from(
            refuse_typed(
                &typed_command(GraphQueryKind::Query),
                UnsupportedPlace::Batch,
            )
            .unwrap_err(),
        );
        assert_eq!(err.kind(), ErrorKind::ClientError);
        assert!(
            err.to_string().contains("can't be sent in a batch"),
            "{err}"
        );
    }

    #[test]
    fn a_queued_reply_is_refused_and_any_other_reply_is_not() {
        let err =
            RedisError::from(refuse_queued(&Value::SimpleString("QUEUED".into())).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::ClientError);
        assert!(err.to_string().contains("EXEC will run it"), "{err}");
        for reply in [
            Value::Okay,
            Value::SimpleString("OK".into()),
            Value::Array(vec![]),
        ] {
            assert!(refuse_queued(&reply).is_ok(), "{reply:?}");
        }
    }
}
