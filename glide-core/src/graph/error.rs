// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! How a typed graph call fails.

use redis::{ErrorKind, RedisError, ServerError};

/// What a typed graph call's checks, send and decode return.
pub(crate) type GraphResult<T> = Result<T, GraphError>;

/// How a typed graph call failed, as the graph module reports it. The
/// variants say whether the query reached the server, which decides whether
/// sending it again is safe. Each becomes a [`RedisError`] in one place, the
/// `From` impl below; until the bindings get their own error codes (#8280),
/// they tell these apart by error kind and message.
#[derive(Debug)]
pub(crate) enum GraphError {
    /// Not sent: the call itself is wrong (its name, arguments or route).
    Invalid(String),
    /// Not sent: a valid call where typed calls aren't supported yet: in a
    /// batch, on a scoped connection, or while a raw `MULTI` is open.
    Unsupported(&'static str),
    /// Sent, and queued by the server in a transaction the client's tracking
    /// missed: `EXEC` will run it. Sending it again queues a second copy.
    Queued,
    /// Ran on the server, but the reply didn't decode. A write is not undone,
    /// and sending it again repeats it.
    Undecodable(String),
    /// The server's own error, unchanged: a Cypher error, or `GRAPH.RO_QUERY`
    /// given a write.
    Server(RedisError),
}

impl From<ServerError> for GraphError {
    fn from(err: ServerError) -> Self {
        GraphError::Server(err.into())
    }
}

impl From<GraphError> for RedisError {
    fn from(err: GraphError) -> Self {
        match err {
            GraphError::Invalid(detail) => RedisError::from((
                ErrorKind::ClientError,
                "Invalid typed graph command",
                detail,
            )),
            GraphError::Unsupported(place) => RedisError::from((
                ErrorKind::ClientError,
                "Unsupported typed graph command",
                format!(
                    "a typed graph command can't be sent {place} yet; send a raw GRAPH.* command there instead"
                ),
            )),
            GraphError::Queued => RedisError::from((
                ErrorKind::ClientError,
                "Typed graph command queued in a transaction",
                "a raw MULTI is open on this connection, so the server queued the query: EXEC \
                 will run it and return its raw reply. Close the transaction with EXEC or \
                 DISCARD before sending typed calls"
                    .to_string(),
            )),
            GraphError::Undecodable(detail) => RedisError::from((
                ErrorKind::TypeError,
                "The graph query ran on the server, but its reply could not be decoded",
                detail,
            )),
            GraphError::Server(err) => err,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_outcome_becomes_one_redis_error() {
        let server = RedisError::from((ErrorKind::ResponseError, "Cypher error", "boom".into()));
        let cases = [
            (
                GraphError::Invalid("got 3 arguments".into()),
                ErrorKind::ClientError,
                "Invalid typed graph command",
            ),
            (
                GraphError::Unsupported("in a batch"),
                ErrorKind::ClientError,
                "can't be sent in a batch",
            ),
            (
                GraphError::Queued,
                ErrorKind::ClientError,
                "EXEC will run it",
            ),
            (
                GraphError::Undecodable("row 1, col 1: bad tag".into()),
                ErrorKind::TypeError,
                "ran on the server",
            ),
            (GraphError::Server(server), ErrorKind::ResponseError, "boom"),
        ];
        for (outcome, kind, text) in cases {
            let label = format!("{outcome:?}");
            let err = RedisError::from(outcome);
            assert_eq!(err.kind(), kind, "{label}");
            assert!(err.to_string().contains(text), "{label}: {err}");
        }
    }
}
