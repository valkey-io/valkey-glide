// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! FalkorDB graph commands that glide-core builds and decodes.
//!
//! A typed graph call is a [`Cmd`] marked with
//! [`Cmd::set_typed_graph_call`]. `RequestType::get_command` marks the graph
//! request types; a caller that builds its own `Cmd` marks it the same way
//! (see [`typed_command`]). `Client::send_command` sends a marked command
//! through [`prepare`] and decodes the reply. Raw `GRAPH.*` custom commands
//! are never marked, so they go out unchanged and keep their raw replies.
//!
//! `Client::send_command` returns [`GraphReply::into_value`], the versioned
//! tagged form the bindings decode (specified in the `value` module);
//! `Client::send_graph_command` returns the [`GraphReply`] itself.
//!
//! # Limits
//!
//! - Typed calls can't be batched or sent on a scoped connection yet; raw
//!   `GRAPH.*` commands can.
//! - The reply parser caps a reply at 100 nested RESP levels. A compact list
//!   or map takes two, so a value nested about 49 levels deep exceeds it.
//! - The bindings path decodes the reply into [`GraphValue`]s and then builds
//!   the tagged form from them: one extra allocation per cell. An in-place
//!   conversion could replace it later without changing the tagged form.

mod decode;
mod value;

use redis::cluster_routing::RoutingInfo;
use redis::{Cmd, ErrorKind, RedisError, RedisResult, cmd};

/// Decodes a compact `GRAPH.QUERY` or `GRAPH.RO_QUERY` reply, as the graph
/// hook does. Public only for the shared fixture tests; not a stable API.
#[doc(hidden)]
pub use decode::decode_query_reply;
pub use value::{GRAPH_REPLY_FORMAT_VERSION, GraphReply, GraphStatistics, GraphValue};

/// A command named `name`, marked as a typed graph call. `name` must be
/// `GRAPH.QUERY` or `GRAPH.RO_QUERY`, and the caller adds exactly two
/// arguments, the graph name and the query; anything else fails in
/// [`prepare`] with a `ClientError`, before anything is sent.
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
    if !matches!(cmd.arg_idx(0), Some(b"GRAPH.QUERY" | b"GRAPH.RO_QUERY")) {
        return Err(argument_error("not a typed graph command"));
    }
    if matches!(routing, Some(RoutingInfo::MultiNode(_))) {
        return Err(argument_error(
            "a graph query goes to one node; route it to a single node",
        ));
    }
    // FalkorDB cuts a graph name at its first NUL byte (FalkorDB/FalkorDB#4138),
    // so the query would run on another graph, in a slot this name doesn't
    // hash to. Raw `GRAPH.*` commands are sent as given.
    if cmd.arg_idx(1).is_some_and(|name| name.contains(&0)) {
        return Err(argument_error("a graph name can't contain a NUL byte"));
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

/// Fails a batch that holds a typed graph call, before anything is sent: the
/// batch paths skip the graph hook, so the command would go out without
/// `--compact` and its reply would reach the binding undecoded. Raw `GRAPH.*`
/// commands in batches are unaffected. Called for each command of a batch.
pub(crate) fn refuse_typed_in_batch(cmd: &Cmd) -> RedisResult<()> {
    if cmd.is_typed_graph_call() {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Typed graph commands can't be batched yet; send raw GRAPH.* commands in a batch instead",
        )));
    }
    Ok(())
}

/// Fails a typed graph call sent on a scoped connection, which skips the
/// graph hook as a batch does. The bindings' scope paths build their `Cmd`
/// from a command name, which never carries the flag; this covers a Rust
/// caller passing a marked `Cmd`.
pub(crate) fn refuse_typed_on_connection(cmd: &Cmd) -> RedisResult<()> {
    if cmd.is_typed_graph_call() {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Typed graph commands can't be sent on a scoped connection yet; send raw GRAPH.* commands there instead",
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
    fn a_batch_holding_a_typed_call_is_refused_and_raw_graph_commands_pass() {
        let mut raw = cmd("GRAPH.QUERY");
        raw.arg("g").arg("RETURN 1");
        assert!(refuse_typed_in_batch(&raw).is_ok());

        let mut query = typed_command("GRAPH.QUERY");
        query.arg("g").arg("RETURN 1");
        assert_eq!(
            refuse_typed_in_batch(&query).unwrap_err().kind(),
            ErrorKind::ClientError
        );
    }

    #[test]
    fn prepare_rejects_a_command_that_is_not_a_graph_query() {
        let mut cmd = typed_command("GRAPH.DELETE");
        cmd.arg("g").arg("x");
        assert_eq!(
            prepare(&mut cmd, None).unwrap_err().kind(),
            ErrorKind::ClientError
        );
    }

    #[test]
    fn prepare_rejects_a_graph_name_with_a_nul_byte() {
        for name in ["GRAPH.QUERY", "GRAPH.RO_QUERY"] {
            let mut cmd = typed_command(name);
            cmd.arg(b"victim\0x".as_slice()).arg("RETURN 1");
            let err = prepare(&mut cmd, None).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ClientError);
            assert!(err.to_string().contains("NUL"), "{err}");
            assert_eq!(args(&cmd).len(), 3, "nothing is appended");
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
    fn a_typed_call_is_refused_on_a_scoped_connection() {
        let mut raw = cmd("GRAPH.QUERY");
        raw.arg("g").arg("RETURN 1");
        assert!(refuse_typed_on_connection(&raw).is_ok());
        let err = refuse_typed_on_connection(&typed_command("GRAPH.QUERY")).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ClientError);
    }
}
