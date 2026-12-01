// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! FalkorDB graph commands that glide-core builds and decodes.
//!
//! A typed graph call is a [`Cmd`] marked with
//! [`Cmd::set_typed_graph_call`]: `RequestType::get_command` marks the graph
//! request types, and the Rust client marks the commands its graph methods
//! build. `Client::send_command` sends a marked command through [`prepare`]
//! and [`finish`]. Raw `GRAPH.*` custom commands are never marked, so they go
//! out unchanged and keep their raw replies.
//!
//! The bindings other than Rust receive [`GraphReply::into_value`], the
//! versioned tagged form `[1, columns, rows, statistics]`.

mod decode;
mod value;

use redis::{Cmd, ErrorKind, RedisError, RedisResult, Value, cmd};

pub use value::{GRAPH_REPLY_FORMAT_VERSION, GraphReply, GraphStatistics, GraphValue};

/// Decodes a compact `GRAPH.QUERY` or `GRAPH.RO_QUERY` reply, as the graph
/// hook does. Public for the shared fixture tests.
pub fn decode_query_reply(reply: Value) -> RedisResult<GraphReply> {
    decode::decode_query_reply(reply)
}

/// The typed graph commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GraphCommand {
    Query,
    RoQuery,
}

/// A command named `name`, marked as a typed graph call.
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

/// Checks a typed graph call's arguments and completes the server command.
///
/// A query takes exactly the graph name and the query text; core adds
/// `--compact`, the reply form [`finish`] decodes.
pub(crate) fn prepare(cmd: &mut Cmd) -> RedisResult<GraphCommand> {
    let kind = match cmd.arg_idx(0) {
        Some(b"GRAPH.QUERY") => GraphCommand::Query,
        Some(b"GRAPH.RO_QUERY") => GraphCommand::RoQuery,
        _ => return Err(argument_error("not a typed graph command")),
    };
    let args = cmd.args_iter().len() - 1;
    // Already prepared: a caller sending the same `Cmd` again.
    if args == 3 && cmd.arg_idx(3) == Some(b"--compact".as_slice()) {
        return Ok(kind);
    }
    if args != 2 {
        return Err(argument_error(format!(
            "a graph query takes a graph name and a query, got {args} arguments"
        )));
    }
    cmd.arg("--compact");
    Ok(kind)
}

/// Decodes the server's reply to a command [`prepare`] completed.
pub(crate) fn finish(kind: GraphCommand, reply: Value) -> RedisResult<GraphReply> {
    match kind {
        GraphCommand::Query | GraphCommand::RoQuery => decode_query_reply(reply),
    }
}

/// Fails a batch that holds a typed graph call, before anything is sent: the
/// batch paths skip the graph hook, so the command would go out without
/// `--compact` and its reply would reach the binding undecoded. Raw `GRAPH.*`
/// commands in batches are unaffected. Called for each command of a batch.
///
/// Scoped connections need no such check: every binding's scope path builds
/// its `Cmd` from a command name, which never carries the flag.
pub(crate) fn refuse_typed_in_batch(cmd: &Cmd) -> RedisResult<()> {
    if cmd.is_typed_graph_call() {
        return Err(RedisError::from((
            ErrorKind::ClientError,
            "Typed graph commands can't be batched yet; send raw GRAPH.* commands in a batch instead",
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
        for (name, kind) in [
            ("GRAPH.QUERY", GraphCommand::Query),
            ("GRAPH.RO_QUERY", GraphCommand::RoQuery),
        ] {
            let mut cmd = typed_command(name);
            cmd.arg("social").arg("RETURN 1");
            assert_eq!(prepare(&mut cmd).unwrap(), kind);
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

    #[test]
    fn prepare_twice_leaves_one_compact() {
        let mut cmd = typed_command("GRAPH.QUERY");
        cmd.arg("g").arg("RETURN 1");
        prepare(&mut cmd).unwrap();
        prepare(&mut cmd).unwrap();
        assert_eq!(args(&cmd).len(), 4);
    }

    #[test]
    fn prepare_rejects_other_argument_counts() {
        for extra in [&[][..], &["g"], &["g", "RETURN 1", "TIMEOUT", "5"]] {
            let mut cmd = typed_command("GRAPH.QUERY");
            for a in extra {
                cmd.arg(*a);
            }
            let err = prepare(&mut cmd).unwrap_err();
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
            prepare(&mut cmd).unwrap_err().kind(),
            ErrorKind::ClientError
        );
    }
}
