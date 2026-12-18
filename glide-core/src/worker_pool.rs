// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Sizing of the Tokio worker pools that serve client work.
//!
//! `GLIDE_TOKIO_WORKER_THREADS` sets the worker count of the Tokio runtimes and worker pools that
//! GLIDE builds for client work. Each one reads it once, when it is built:
//!
//! - the Java client runtime, one per process (default 1);
//! - the FFI async client runtime (Go, Python async), one per client (default 1);
//! - the FFI sync client's background runtime (Python sync, PHP, Ruby), one per client (default 1);
//! - the FFI pool runtime, one per process (default 2, see [`pool_worker_threads`]);
//! - the FFI monitor runtime, one per monitor client (default: Tokio's own default);
//! - the Node pool runtime, one per process (default 2, see [`pool_worker_threads`]);
//! - the Node client pool, one per process, and the socket listener's pool, one per listener
//!   (used only by Python's PyO3 `start_socket_listener_external`), as the fallback after
//!   `GLIDE_SOCKET_LISTENER_WORKERS` (default: the CPU count capped at 8; see
//!   [`socket_listener_pool_size`]);
//! - the Rust crate's sync runtime, one per process (default: Tokio's own default).
//!
//! An explicit value is clamped to `1..=64`. When the variable is unset or unparsable, every
//! runtime keeps its default.
//!
//! Kept ungated (not behind the `socket-layer` feature) so every consumer compiles it.

/// Environment variable that sets the worker thread count of the GLIDE runtimes listed in the
/// module docs.
const TOKIO_WORKER_THREADS_ENV: &str = "GLIDE_TOKIO_WORKER_THREADS";

/// Worker thread count when [`TOKIO_WORKER_THREADS_ENV`] is unset or unparsable.
const DEFAULT_TOKIO_WORKER_THREADS: usize = 1;

/// Worker thread count of the FFI and Node pool runtimes when [`TOKIO_WORKER_THREADS_ENV`] is
/// unset or unparsable.
const DEFAULT_POOL_WORKER_THREADS: usize = 2;

/// Upper bound on an explicit [`TOKIO_WORKER_THREADS_ENV`], so a wrong value cannot overflow
/// Tokio's thread sizing or the Java runtime's `worker_threads * 2` blocking-thread limit.
const MAX_TOKIO_WORKER_THREADS: usize = 64;

/// Environment variable that overrides the size of the worker pool that runs the client
/// connections accepted by the socket listener, in the style of `GLIDE_TOKIO_WORKER_THREADS`.
const SOCKET_LISTENER_WORKERS_ENV: &str = "GLIDE_SOCKET_LISTENER_WORKERS";

/// Upper bound on the default worker pool size, which is the CPU count clamped to this value.
///
/// `LocalPoolHandle::new` eagerly builds one `current_thread` Tokio runtime per worker, and with
/// `enable_all` each runtime costs a thread and four file descriptors (the epoll fd, its registry
/// clone, the waker eventfd and a dup of the signal socketpair receiver). Sizing the pool to the
/// CPU count made the first client in a process cost about `7 + 4 * cpus` descriptors before it
/// connected to any server, which overflows the default 1024 `nofile` soft limit of containers
/// on hosts with a few hundred cores. The listener multiplexes the connections of a single client
/// process across the pool, so a handful of workers is plenty: eight keeps the previous sizing on
/// machines with up to eight CPUs and bounds the cost everywhere else.
const DEFAULT_MAX_SOCKET_LISTENER_WORKERS: usize = 8;

/// Upper bound on an explicit override, so a wrong value degrades to a bounded failure.
const MAX_SOCKET_LISTENER_WORKERS: usize = 64;

/// The size of the worker pool for the socket listener's client connections, and for
/// every wrapper worker pool that shares this sizing (the Node client pool).
pub fn socket_listener_pool_size() -> usize {
    socket_listener_pool_size_from(
        std::env::var(SOCKET_LISTENER_WORKERS_ENV).ok().as_deref(),
        tokio_worker_threads_override(),
        num_cpus::get(),
    )
}

/// `override_value` is the value of [`SOCKET_LISTENER_WORKERS_ENV`], if set. It is read by
/// [`parse_count`] with the cap [`MAX_SOCKET_LISTENER_WORKERS`], so it may exceed the default cap.
///
/// `tokio_workers` is [`tokio_worker_threads_override`], used when `override_value` is unset or
/// unparsable. Without either, the size is the CPU count capped at
/// [`DEFAULT_MAX_SOCKET_LISTENER_WORKERS`].
fn socket_listener_pool_size_from(
    override_value: Option<&str>,
    tokio_workers: Option<usize>,
    num_cpus: usize,
) -> usize {
    parse_count(override_value, MAX_SOCKET_LISTENER_WORKERS)
        .or(tokio_workers)
        .unwrap_or_else(|| num_cpus.clamp(1, DEFAULT_MAX_SOCKET_LISTENER_WORKERS))
}

/// The worker thread count for a runtime whose default is one worker (the Java runtime, and the
/// FFI async and sync background runtimes), read from `GLIDE_TOKIO_WORKER_THREADS`.
pub fn tokio_worker_threads() -> usize {
    tokio_worker_threads_from(std::env::var(TOKIO_WORKER_THREADS_ENV).ok().as_deref())
}

/// The worker thread count for the FFI and Node pool runtimes, whose default is two workers, read
/// from `GLIDE_TOKIO_WORKER_THREADS`.
pub fn pool_worker_threads() -> usize {
    tokio_worker_threads_override().unwrap_or(DEFAULT_POOL_WORKER_THREADS)
}

/// The explicit `GLIDE_TOKIO_WORKER_THREADS`, clamped to `1..=64`, or `None` when it is unset or
/// unparsable, so that a runtime whose default comes from Tokio keeps it.
pub fn tokio_worker_threads_override() -> Option<usize> {
    parse_count(
        std::env::var(TOKIO_WORKER_THREADS_ENV).ok().as_deref(),
        MAX_TOKIO_WORKER_THREADS,
    )
}

/// `value` is the value of [`TOKIO_WORKER_THREADS_ENV`], if set. An unset or unparsable
/// value gives [`DEFAULT_TOKIO_WORKER_THREADS`].
fn tokio_worker_threads_from(value: Option<&str>) -> usize {
    parse_count(value, MAX_TOKIO_WORKER_THREADS).unwrap_or(DEFAULT_TOKIO_WORKER_THREADS)
}

/// The worker count in `value`, the value of a worker count variable if it is set: `None` when it
/// is unset or unparsable, else the count clamped to `1..=max`, since Tokio's multi-thread builder
/// and `LocalPoolHandle::new` both panic on zero workers.
fn parse_count(value: Option<&str>, max: usize) -> Option<usize> {
    value?
        .parse::<usize>()
        .ok()
        .map(|count| count.clamp(1, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokio_worker_threads_defaults_to_one_when_unset_or_invalid() {
        assert_eq!(tokio_worker_threads_from(None), 1);
        assert_eq!(tokio_worker_threads_from(Some("")), 1);
        assert_eq!(tokio_worker_threads_from(Some("many")), 1);
        assert_eq!(tokio_worker_threads_from(Some("-1")), 1);
    }

    #[test]
    fn tokio_worker_threads_zero_is_raised_to_one() {
        assert_eq!(tokio_worker_threads_from(Some("0")), 1);
    }

    #[test]
    fn tokio_worker_threads_override_under_the_cap_is_honored() {
        assert_eq!(tokio_worker_threads_from(Some("4")), 4);
    }

    #[test]
    fn tokio_worker_threads_override_is_capped_at_64() {
        assert_eq!(tokio_worker_threads_from(Some("64")), 64);
        assert_eq!(tokio_worker_threads_from(Some("65")), 64);
        assert_eq!(tokio_worker_threads_from(Some(&usize::MAX.to_string())), 64);
    }

    #[test]
    fn pool_size_falls_back_to_the_tokio_worker_threads_override() {
        assert_eq!(socket_listener_pool_size_from(None, Some(3), 288), 3);
        assert_eq!(socket_listener_pool_size_from(Some("2"), Some(3), 288), 2);
        assert_eq!(
            socket_listener_pool_size_from(Some("many"), Some(3), 288),
            3
        );
    }

    #[test]
    fn pool_size_defaults_to_the_cpu_count_capped() {
        assert_eq!(socket_listener_pool_size_from(None, None, 1), 1);
        assert_eq!(socket_listener_pool_size_from(None, None, 4), 4);
        assert_eq!(
            socket_listener_pool_size_from(None, None, DEFAULT_MAX_SOCKET_LISTENER_WORKERS),
            DEFAULT_MAX_SOCKET_LISTENER_WORKERS
        );
        assert_eq!(
            socket_listener_pool_size_from(None, None, 288),
            DEFAULT_MAX_SOCKET_LISTENER_WORKERS
        );
    }

    #[test]
    fn pool_size_override_under_the_cap_is_honored() {
        assert_eq!(socket_listener_pool_size_from(Some("2"), None, 288), 2);
        assert_eq!(socket_listener_pool_size_from(Some("32"), None, 4), 32);
    }

    #[test]
    fn pool_size_override_is_capped_at_64() {
        assert_eq!(socket_listener_pool_size_from(Some("64"), None, 4), 64);
        assert_eq!(socket_listener_pool_size_from(Some("65"), None, 4), 64);
    }

    #[test]
    fn pool_size_ignores_an_invalid_override_and_is_never_zero() {
        assert_eq!(
            socket_listener_pool_size_from(Some("many"), None, 288),
            DEFAULT_MAX_SOCKET_LISTENER_WORKERS
        );
        assert_eq!(socket_listener_pool_size_from(Some(""), None, 4), 4);
        assert_eq!(socket_listener_pool_size_from(Some("-1"), None, 4), 4);
        assert_eq!(socket_listener_pool_size_from(Some("0"), None, 4), 1);
        assert_eq!(socket_listener_pool_size_from(None, None, 0), 1);
    }
}
