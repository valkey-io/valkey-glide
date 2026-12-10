// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Sizing of the Tokio worker pools that serve client work.
//!
//! Shared by every wrapper that sizes a Tokio runtime or pool for client work: the
//! legacy socket listener in glide-core, the Node client's pool in `node/rust-client`,
//! and the multi-thread runtimes of the Java native layer and the FFI. Kept ungated
//! (not behind the `socket-layer` feature) so every consumer compiles it.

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

/// Environment variable that sets the worker thread count of the multi-thread Tokio runtime
/// used by the Java client and by the FFI's async clients (Go, Python async, and other wrappers
/// built on the FFI).
const TOKIO_WORKER_THREADS_ENV: &str = "GLIDE_TOKIO_WORKER_THREADS";

/// Upper bound on the default Tokio worker count.
///
/// With one worker, every connection task, request task and reply callback of a client runs on
/// a single thread. Under load that thread saturates (at about 80k requests/s on an 8-vCPU
/// host), and the client stops scaling at about two cores no matter how much load is added. A
/// second worker removes that ceiling. More workers cost CPU per request at low and moderate
/// load and gained throughput only for heavy fan-out loads, so the default stops at two;
/// `GLIDE_TOKIO_WORKER_THREADS` raises it.
const MAX_DEFAULT_TOKIO_WORKER_THREADS: usize = 2;

/// How a wrapper shares its Tokio runtime, which decides its default worker count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeSharing {
    /// One runtime for the whole process (Java): one worker per CPU, up to
    /// [`MAX_DEFAULT_TOKIO_WORKER_THREADS`].
    PerProcess,
    /// One runtime per client (the Go client): one worker per two CPUs, up to
    /// [`MAX_DEFAULT_TOKIO_WORKER_THREADS`]. On a 2-CPU host, two workers per client cost 11-21%
    /// throughput at low concurrency, because the workers, the Go scheduler's threads and the
    /// watchdog then compete for two CPUs; and every client brings its own runtime. So a
    /// per-client runtime gets its second worker only from 4 CPUs.
    PerClient,
    /// One runtime per client whose results are consumed by a single thread (Python async,
    /// whose asyncio event loop is the client's ceiling): one worker. A second worker added
    /// 14-31% CPU per request there, and throughput only at moderate concurrency.
    PerClientSingleConsumer,
}

/// The size of the worker pool for the socket listener's client connections, and for
/// every wrapper worker pool that shares this sizing (the Node client pool).
pub fn socket_listener_pool_size() -> usize {
    socket_listener_pool_size_from(
        std::env::var(SOCKET_LISTENER_WORKERS_ENV).ok().as_deref(),
        num_cpus::get(),
    )
}

/// `override_value` is the value of [`SOCKET_LISTENER_WORKERS_ENV`], if set. As for
/// `GLIDE_TOKIO_WORKER_THREADS`, an unparsable value falls back to the default and `0` is
/// raised to `1`, since `LocalPoolHandle::new` panics on an empty pool.
///
/// An explicit value may exceed the default cap but is clamped to
/// [`MAX_SOCKET_LISTENER_WORKERS`].
fn socket_listener_pool_size_from(override_value: Option<&str>, num_cpus: usize) -> usize {
    override_value
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| num_cpus.clamp(1, DEFAULT_MAX_SOCKET_LISTENER_WORKERS))
        .clamp(1, MAX_SOCKET_LISTENER_WORKERS)
}

/// The worker thread count for a wrapper's multi-thread Tokio runtime:
/// `GLIDE_TOKIO_WORKER_THREADS` if it is set to a number, otherwise the default for `sharing`
/// on this host's CPU count (which honours CPU affinity and cgroup quotas).
pub fn tokio_worker_threads(sharing: RuntimeSharing) -> usize {
    tokio_worker_threads_from(
        std::env::var(TOKIO_WORKER_THREADS_ENV).ok().as_deref(),
        num_cpus::get(),
        sharing,
    )
}

/// `value` is the value of [`TOKIO_WORKER_THREADS_ENV`], if set. An unset or unparsable value
/// gives the default for `sharing`, and `0` is raised to `1`, since Tokio's multi-thread builder
/// panics on `worker_threads(0)`. Every other value is returned as is, with no upper bound.
fn tokio_worker_threads_from(
    value: Option<&str>,
    num_cpus: usize,
    sharing: RuntimeSharing,
) -> usize {
    let default = || {
        let cpus_per_worker = match sharing {
            RuntimeSharing::PerProcess => 1,
            RuntimeSharing::PerClient => 2,
            RuntimeSharing::PerClientSingleConsumer => return 1,
        };
        (num_cpus / cpus_per_worker).clamp(1, MAX_DEFAULT_TOKIO_WORKER_THREADS)
    };
    value
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(default)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    use RuntimeSharing::{PerClient, PerClientSingleConsumer, PerProcess};

    #[test]
    fn tokio_workers_default_per_process_is_the_cpu_count_capped_at_two() {
        assert_eq!(tokio_worker_threads_from(None, 0, PerProcess), 1);
        assert_eq!(tokio_worker_threads_from(None, 1, PerProcess), 1);
        assert_eq!(tokio_worker_threads_from(None, 2, PerProcess), 2);
        assert_eq!(tokio_worker_threads_from(None, 3, PerProcess), 2);
        assert_eq!(tokio_worker_threads_from(None, 288, PerProcess), 2);
    }

    #[test]
    fn tokio_workers_default_per_client_needs_four_cpus_for_a_second_worker() {
        assert_eq!(tokio_worker_threads_from(None, 0, PerClient), 1);
        assert_eq!(tokio_worker_threads_from(None, 1, PerClient), 1);
        assert_eq!(tokio_worker_threads_from(None, 2, PerClient), 1);
        assert_eq!(tokio_worker_threads_from(None, 3, PerClient), 1);
        assert_eq!(tokio_worker_threads_from(None, 4, PerClient), 2);
        assert_eq!(tokio_worker_threads_from(None, 288, PerClient), 2);
    }

    #[test]
    fn tokio_workers_default_single_consumer_stays_at_one() {
        for cpus in [0, 1, 2, 4, 288] {
            assert_eq!(
                tokio_worker_threads_from(None, cpus, PerClientSingleConsumer),
                1
            );
        }
        assert_eq!(
            tokio_worker_threads_from(Some("4"), 8, PerClientSingleConsumer),
            4
        );
    }

    #[test]
    fn tokio_workers_unparsable_value_gives_the_default() {
        for value in ["", "many", "-1"] {
            assert_eq!(tokio_worker_threads_from(Some(value), 8, PerProcess), 2);
            assert_eq!(tokio_worker_threads_from(Some(value), 2, PerClient), 1);
        }
    }

    #[test]
    fn tokio_workers_zero_is_raised_to_one() {
        assert_eq!(tokio_worker_threads_from(Some("0"), 8, PerProcess), 1);
        assert_eq!(tokio_worker_threads_from(Some("0"), 8, PerClient), 1);
    }

    #[test]
    fn tokio_workers_override_is_honored_without_a_cap() {
        assert_eq!(tokio_worker_threads_from(Some("1"), 8, PerProcess), 1);
        assert_eq!(tokio_worker_threads_from(Some("4"), 1, PerClient), 4);
        assert_eq!(tokio_worker_threads_from(Some("65"), 8, PerProcess), 65);
    }

    #[test]
    fn pool_size_defaults_to_the_cpu_count_capped() {
        assert_eq!(socket_listener_pool_size_from(None, 1), 1);
        assert_eq!(socket_listener_pool_size_from(None, 4), 4);
        assert_eq!(
            socket_listener_pool_size_from(None, DEFAULT_MAX_SOCKET_LISTENER_WORKERS),
            DEFAULT_MAX_SOCKET_LISTENER_WORKERS
        );
        assert_eq!(
            socket_listener_pool_size_from(None, 288),
            DEFAULT_MAX_SOCKET_LISTENER_WORKERS
        );
    }

    #[test]
    fn pool_size_override_under_the_cap_is_honored() {
        assert_eq!(socket_listener_pool_size_from(Some("2"), 288), 2);
        assert_eq!(socket_listener_pool_size_from(Some("32"), 4), 32);
    }

    #[test]
    fn pool_size_override_is_capped_at_64() {
        assert_eq!(socket_listener_pool_size_from(Some("64"), 4), 64);
        assert_eq!(socket_listener_pool_size_from(Some("65"), 4), 64);
    }

    #[test]
    fn pool_size_ignores_an_invalid_override_and_is_never_zero() {
        assert_eq!(
            socket_listener_pool_size_from(Some("many"), 288),
            DEFAULT_MAX_SOCKET_LISTENER_WORKERS
        );
        assert_eq!(socket_listener_pool_size_from(Some(""), 4), 4);
        assert_eq!(socket_listener_pool_size_from(Some("-1"), 4), 4);
        assert_eq!(socket_listener_pool_size_from(Some("0"), 4), 1);
        assert_eq!(socket_listener_pool_size_from(None, 0), 1);
    }
}
