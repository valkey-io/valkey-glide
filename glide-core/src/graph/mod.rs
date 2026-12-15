// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! FalkorDB graph commands that glide-core builds and decodes.
//!
//! A typed graph call is a [`Cmd`] marked with
//! [`Cmd::set_typed_graph_call`]. `RequestType::get_command` marks the graph
//! request types; a caller that builds its own `Cmd` marks it the same way
//! (see [`typed_command`]). `Client::send_command` sends a marked command
//! through `prepare` and decodes the reply. Raw `GRAPH.*` custom commands
//! are never marked, so they go out unchanged and keep their raw replies.
//!
//! `Client::send_command` returns [`GraphReply::into_value`], the versioned
//! tagged form the bindings decode (specified in the `value` module);
//! `Client::send_graph_command` returns the [`GraphReply`] itself.
//!
//! # Limits
//!
//! - Typed calls can't be batched, sent on a scoped connection or sent while
//!   a raw `MULTI` is open yet; raw `GRAPH.*` commands can.
//! - The reply parser caps a reply at 100 nested RESP levels. A compact list
//!   or map takes two, so a value nested about 49 levels deep exceeds it.
//! - The bindings path decodes the reply into [`GraphValue`]s and then builds
//!   the tagged form from them: one extra allocation per cell. An in-place
//!   conversion could replace it later without changing the tagged form.

mod decode;
mod value;

use redis::cluster_routing::RoutingInfo;
use redis::{Cmd, ErrorKind, RedisError, RedisResult, Value, cmd};

/// Decodes a compact `GRAPH.QUERY` or `GRAPH.RO_QUERY` reply, as the graph
/// hook does. Public only for the shared fixture tests; not a stable API.
#[doc(hidden)]
pub use decode::decode_query_reply;
pub use value::{GRAPH_REPLY_FORMAT_VERSION, GraphReply, GraphStatistics, GraphValue};

/// A command named `name`, marked as a typed graph call. `name` must be
/// `GRAPH.QUERY` or `GRAPH.RO_QUERY`, uppercase, and the caller adds exactly two
/// arguments, the graph name and the query; anything else fails in
/// `prepare` with a `ClientError`, before anything is sent.
pub fn typed_command(name: &str) -> Cmd {
    let mut cmd = cmd(name);
    cmd.set_typed_graph_call(true);
    cmd
}

fn argument_error(detail: impl Into<String>) -> RedisError {
    RedisError::from((
        ErrorKind::ClientError,
        "Invalid typed graph command",
        detail.into(),
    ))
}

/// Checks a typed graph call's arguments and routing, and completes the
/// server command.
///
/// A query takes exactly the graph name and the query text; core adds
/// `--compact`, the reply form [`decode_query_reply`] decodes. It goes to one
/// node: a multi-node route would merge the nodes' replies into a form that
/// isn't a query reply.
pub(crate) fn prepare(cmd: &mut Cmd, routing: Option<&RoutingInfo>) -> RedisResult<()> {
    if !cmd.is_typed_graph_call()
        || !matches!(cmd.arg_idx(0), Some(b"GRAPH.QUERY" | b"GRAPH.RO_QUERY"))
    {
        return Err(argument_error("not a typed graph command"));
    }
    if matches!(routing, Some(RoutingInfo::MultiNode(_))) {
        return Err(argument_error(
            "a graph query goes to one node; route it to a single node",
        ));
    }
    // FalkorDB cuts the graph name (FalkorDB/FalkorDB#4138) and the query at
    // their first NUL byte: the query would run on another graph, in a slot
    // this name doesn't hash to, or only its part before the NUL would run.
    // Raw `GRAPH.*` commands are sent as given.
    for (idx, what) in [(1, "graph name"), (2, "query")] {
        if cmd.arg_idx(idx).is_some_and(|arg| arg.contains(&0)) {
            return Err(argument_error(format!("a {what} can't contain a NUL byte")));
        }
    }
    let args = cmd.args_iter().len() - 1;
    // Already prepared: a caller sending the same `Cmd` again.
    if args == 3 && cmd.arg_idx(3) == Some(b"--compact".as_slice()) {
        return Ok(());
    }
    if args != 2 {
        return Err(argument_error(format!(
            "a graph query takes a graph name and a query, got {args} arguments"
        )));
    }
    cmd.arg("--compact");
    Ok(())
}

/// Fails a typed graph call bound for `place`, before anything is sent:
/// batches, scoped connections and an open raw `MULTI` skip the graph hook or
/// queue the command, so it would go out without `--compact`, or its reply
/// would come back later, from `EXEC`, undecoded. Raw `GRAPH.*` commands go
/// there as before.
pub(crate) fn refuse_typed(cmd: &Cmd, place: &str) -> RedisResult<()> {
    if cmd.is_typed_graph_call() {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Unsupported typed graph command",
            format!(
                "a typed graph command can't be sent {place} yet; send a raw GRAPH.* command there instead"
            ),
        )));
    }
    Ok(())
}

/// Fails a typed graph call whose reply is `QUEUED`: a transaction was open on
/// the connection although the client's tracking said otherwise (a raw
/// `DISCARD` the server rejected, a `MULTI` that only some nodes accepted). The
/// server queued the query, so `EXEC` will run it and return its raw reply;
/// nothing has run yet.
pub(crate) fn refuse_queued(reply: &Value) -> RedisResult<()> {
    if matches!(reply, Value::SimpleString(status) if status == "QUEUED") {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Typed graph command queued in a transaction",
            "a raw MULTI is open on this connection, so the server queued the query: EXEC will \
             run it and return its raw reply. Close the transaction with EXEC or DISCARD before \
             sending typed calls"
                .to_string(),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(typed_command("GRAPH.QUERY").is_typed_graph_call());
        assert!(!cmd("GRAPH.QUERY").is_typed_graph_call());
        let mut cloned = typed_command("GRAPH.QUERY");
        cloned.arg("g");
        assert!(cloned.clone().is_typed_graph_call());
    }

    #[test]
    fn prepare_appends_compact_to_a_query() {
        for name in ["GRAPH.QUERY", "GRAPH.RO_QUERY"] {
            let mut cmd = typed_command(name);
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
    fn prepare_twice_leaves_one_compact() {
        let mut cmd = typed_command("GRAPH.QUERY");
        cmd.arg("g").arg("RETURN 1");
        prepare(&mut cmd, None).unwrap();
        prepare(&mut cmd, None).unwrap();
        assert_eq!(args(&cmd).len(), 4);
    }

    #[test]
    fn prepare_rejects_other_argument_counts() {
        for extra in [&[][..], &["g"], &["g", "RETURN 1", "TIMEOUT", "5"]] {
            let mut cmd = typed_command("GRAPH.QUERY");
            for a in extra {
                cmd.arg(*a);
            }
            let err = prepare(&mut cmd, None).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError, "{extra:?}");
        }
    }

    #[test]
    fn prepare_rejects_a_command_that_is_not_a_typed_graph_query() {
        // Another graph command, an unmarked query, a lowercase name.
        for mut cmd in [
            typed_command("GRAPH.DELETE"),
            cmd("GRAPH.QUERY"),
            typed_command("graph.query"),
        ] {
            cmd.arg("g").arg("RETURN 1");
            assert_eq!(
                prepare(&mut cmd, None).unwrap_err().kind(),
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
        for name in ["GRAPH.QUERY", "GRAPH.RO_QUERY"] {
            for (graph, query, what) in cases {
                let mut cmd = typed_command(name);
                cmd.arg(graph).arg(query);
                let err = prepare(&mut cmd, None).unwrap_err();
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
            let mut cmd = typed_command("GRAPH.RO_QUERY");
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
            let err = prepare(&mut query(), Some(&multi)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError, "{multi:?}");
        }
    }

    #[test]
    fn a_typed_call_is_refused_where_the_hook_does_not_run() {
        let mut raw = cmd("GRAPH.QUERY");
        raw.arg("g").arg("RETURN 1");
        assert!(refuse_typed(&raw, "in a batch").is_ok());
        let err = refuse_typed(&typed_command("GRAPH.QUERY"), "in a batch").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ClientError);
        assert!(
            err.to_string().contains("can't be sent in a batch"),
            "{err}"
        );
    }

    #[test]
    fn a_queued_reply_is_refused_and_any_other_reply_is_not() {
        let err = refuse_queued(&Value::SimpleString("QUEUED".into())).unwrap_err();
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
