# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import ast
from collections import defaultdict
from pathlib import Path
from typing import Callable, Dict, Optional, Set

PYTHON_DIR = Path(__file__).resolve().parent.parent
GLIDE_SYNC_COMMANDS_DIR = PYTHON_DIR / "glide-sync" / "glide_sync"
GLIDE_ASYNC_COMMANDS_DIR = PYTHON_DIR / "glide-async" / "python" / "glide"
TESTS_ASYNC_DIR = PYTHON_DIR / "tests" / "async_tests"
TESTS_SYNC_DIR = PYTHON_DIR / "tests" / "sync_tests"


EXCLUDED_API_FUNCTIONS = {
    "async_only": ["aclose", "done", "result", "set_exception", "set_result"],
    "sync_only": [
        "get_min_compressed_size",
        "rdma_available",
        "rdma_usable",
        "rdma_checksum",
        "register_rdma_region",
        "rdma_get",
        "rdma_set",
        # RdmaRegion and RdmaWindow members, declared in the same module.
        "capacity",
        "closed",
        "memory_released",
        "memoryview",
        "window",
        # Members of the private tracker that keeps memory the fabric still holds.
        "holds",
        "keep",
        "keep_from_finalizer",
        "overlaps",
        "release_what_is_free",
        "released",
    ],
}

EXCLUDED_API_FILENAMES = {
    "async_only": ["cache.py"],
    "sync_only": ["_glide_ffi.py"],
}

EXCLUDED_TESTS = {
    "async_only": [
        "test_statistics",
        "test_UDS_socket_connection_failure",
        "test_cancelled_request_handled_gracefully",
        "test_client_usable_after_cancelled_commands",
        # Async-only: the sync client blocks in the FFI call and cannot abandon it
        "test_abandoned_acquire_returns_its_slot",
        # Async-only: the sync client has no event loop whose waiters could queue
        "test_many_waiters_time_out_together",
        "test_connection_timeout_on_unavailable_host",
        "test_invalid_tls_config_fails_fast",
        "test_aclose_alias",
        "test_async_context_manager",
        "test_client_recreation_after_close",
        "test_mixed_async_sync_client_lib_names",
        # Free-threading tests — async-only (tests async thread pool dispatch)
        "test_concurrent_commands_single_client",
        "test_high_concurrency_pipeline",
        "test_multiple_clients_concurrent",
        "client_worker",
        "get_and_store",
        "get_standalone_config",
        # Pool metrics (async has individual properties as tests)
        "test_pool_metrics",
        # Pool helper functions (async-only patterns)
        "blocking",
        # Scope DB test with different naming
        "test_scope_inherits_runtime_select",
        # Dynamic PubSub tests helper functions
        "unsubscribe_by_method",
        "psubscribe_by_method",
        "punsubscribe_by_method",
        "ssubscribe_by_method",
        "sunsubscribe_by_method",
        "wait_for_subscription_if_needed",
        "get_pubsub_channel_modes_from_client",
        "create_pubsub_subscription",
        "decode_pubsub_msg",
        "assert_pubsub_messages",
        "poll_for_timestamp_change",
        # OpenTelemetry async helper function
        "wait_for_spans_to_be_flushed",
        "assert_no_spans_exported",
        # Async-only lifecycle tests (pipe/event-loop specific)
        "test_concurrent_commands_from_multiple_clients",
        "test_response_after_client_close_is_managed",
        "test_large_response_does_not_block_other_clients",
        "test_rapid_create_close_cycles",
        "test_inflight_commands_get_closing_error_on_close",
        "test_pubsub_callback_with_closed_client_no_crash",
        "test_client_death_mid_command",
        # Async-only: the sync client has no pending-future map to leak into
        "test_bad_argument_leaves_no_pending_future",
        # Async-only: _CompatFuture is the trio/anyio future shim, which has no
        # sync counterpart (the sync client blocks on FFI calls instead).
        "test_set_result_from_worker_thread_wakes_waiter",
        "test_set_exception_from_worker_thread_wakes_waiter",
        # Backend-pinning fixture override for the _CompatFuture tests above
        "anyio_backend",
        # Nested helper functions in lifecycle tests
        "client_workload",
        "blocking_cmd",
        "close_after_delay",
        "get_large",
        "get_small",
        "close_after_dispatch",
        "kill_after_delay",
        "cb",
        "waiter",
        # Async-only pubsub pointer-mode test
        "test_pubsub_large_message_does_not_block_other_clients",
        # Module-scoped fixture overrides declared in test_auth.py; the sync
        # twins are named *_sync_client in test_sync_auth.py and cannot share
        # a name because async fixtures need an async generator body.
        "acl_glide_client",
        "glide_client",
        "management_client",
        # Abandon detection tests — async-only (monitor runs on tokio runtime)
        "test_pool_abandon_detection",
        "test_pool_abandon_detection_disabled",
        "test_pool_abandon_skips_client_whose_scope_is_blocking",
        # Async provider scheduling has no sync equivalent.
        "test_iam_custom_async_provider_forms",
        "test_iam_close_during_provider_refresh_does_not_block_owner_runtime",
        # Coordinates both client kinds; a pure sync twin would not test coexistence.
        "test_live_async_sync_provider_ids_coexist_without_registry_leaks",
        # Async-only: the pipe/registry id collision it guards can't occur in sync.
        "test_ordinary_client_survives_pool_borrow_release",
        "reader_roundtrip",
        # Async-only: the client registry and its finalizer are part of the
        # event-loop pipe transport, which the sync client does not have.
        "test_unreferenced_client_releases_connection",
        "dropped_client_gone",
        # Async clients refuse a scope in a forked child; sync clients rebuild theirs
        "test_scope_on_inherited_client_raises_in_child",
        # Only an async pool can need a running event loop for its provider.
        "test_async_provider_without_a_running_loop_is_rejected",
    ],
    "sync_only": [
        "test_sync_fork",
        # Only the sync client registers an os.register_at_fork hook.
        "test_sync_fork_after_failed_create_does_not_reconnect",
        "spy",
        # Only the sync client re-creates itself in a forked child; async fork
        # behaviour is covered by test_fork_safety.py.
        "test_address_resolver_runs_on_the_calling_thread_in_a_forked_child",
        # Sync clients rebuild their native client in a forked child; async clients refuse
        "test_scope_on_inherited_client_in_child",
        # RDMA is sync-only, and async clients refuse it at creation
        "test_pool_rejects_rdma_config",
        # The sync client cannot run an async provider; the async pool accepts one.
        "test_pool_rejects_async_credential_provider_before_native_call",
        # Both pools share the check that names the provider; the sync pool
        # tests cover it.
        "test_a_timeout_on_a_pool_with_all_its_clients_does_not_name_the_provider",
        "test_a_timeout_while_the_provider_runs_names_its_last_error",
        "test_a_timeout_on_a_fully_borrowed_pool_does_not_name_a_running_refresh",
        # `closed` exists so RDMA callers can tell whether a region can be
        # registered again; RDMA is sync-only, so the async client has no twin.
        "test_sync_closed_reports_whether_the_client_was_closed",
        "sync_poll_for_timestamp_change",
        "get_min_compressed_size",
        # get() with buffer — sync-only FFI path, no async equivalent
        "test_sync_get_into_buffer",
        "test_sync_get_into_buffer_nonexistent_key",
        "test_sync_get_into_buffer_larger_buffer",
        "test_sync_get_into_buffer_readonly_raises",
        "test_sync_get_into_buffer_too_small_raises",
        "test_sync_get_into_buffer_non_byte_format",
        # mget() with buffers - sync-only FFI path, no async equivalent
        "test_sync_mget_into_buffers",
        "test_sync_mget_into_buffers_missing_key",
        "test_sync_mget_into_buffers_larger_buffer",
        "test_sync_mget_into_buffers_readonly_raises",
        "test_sync_mget_into_buffers_too_small_raises",
        "test_sync_mget_buffers_length_mismatch_raises",
        "test_sync_mget_into_buffers_non_byte_format",
        "test_sync_mget_into_buffers_cross_slot",
        # Sync FFI result path only; the async paths never wrote failed commands to stderr
        "test_sync_failed_command_writes_nothing_to_stderr",
        # Pool blocking test nested helper functions (sync-only threading pattern)
        "blocking_worker",
        "fast_worker",
        # Module-scoped fixture overrides declared in test_sync_auth.py; the
        # async twins live in the shared async conftest.py, which the scanner
        # skips via filename_prefix="test".
        "acl_glide_sync_client",
        "glide_sync_client",
        "management_sync_client",
    ],
}

EXCLUDED_TESTS_FILENAMES = {
    "async_only": [
        "test_deprecation_warnings.py",
        "test_client_side_cache.py",
        "test_async_freethreading.py",
        "test_fork_safety.py",
        "test_async_scope_backends.py",
        "test_async_pool_backends.py",
        "test_pipe_reader.py",
        "test_create_does_not_block_loop.py",
    ],
    "sync_only": [
        "test_sync_rdma.py",
        "test_sync_client_side_cache.py",
        "test_sync_freethreading.py",
    ],
}


def get_functions_from_file(file_path: Path) -> Set[str]:
    """Parse a Python file & return all top-level (non-private) function names."""
    with open(file_path, "r") as f:
        tree = ast.parse(f.read(), filename=str(file_path))
    return {
        node.name
        for node in ast.walk(tree)
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
        and not node.name.startswith("_")
    }


def get_all_functions_in_directory(
    directory: Path, exclude_filenames: Set[str], filename_prefix: Optional[str] = None
) -> Dict[str, Set[str]]:
    """
    Collect function names mapped to the files they appear in,
    excluding `__init__.py` files and excluded files.
    """
    functions_by_file = defaultdict(set)
    for file in directory.rglob("*"):
        if file.suffix in {".py", ".pyi"}:
            if file.name.startswith("__") or file.name in exclude_filenames:
                continue
            if filename_prefix and not file.name.startswith(filename_prefix):
                continue
            for func in get_functions_from_file(file):
                functions_by_file[func].add(str(file))
    return functions_by_file


def remove_sync_prefix_from_test_name(name: str) -> str:
    """Strip sync test prefix for comparison."""
    return (
        name.replace("test_sync_", "test_", 1)
        if name.startswith("test_sync_")
        else name
    )


def filter_and_remove_prefix(
    functions: Dict[str, Set[str]],
    exclude: Set[str],
    normalize: Optional[Callable[[str], str]] = None,
) -> Dict[str, Set[str]]:
    """Filter out excluded/private functions and optionally normalize names."""
    result = {}
    for func, files in functions.items():
        if func in exclude or func.startswith("_"):
            continue
        normalized = normalize(func) if normalize else func
        result[normalized] = files
    return result


def compare_function_sets(
    async_dir,
    sync_dir,
    excluded_functions,
    excluded_filenames,
    error_message_prefix="Functions missing",
    normalize_sync: Optional[Callable[[str], str]] = None,
    filename_prefix: Optional[str] = None,
):
    async_functions = get_all_functions_in_directory(
        async_dir, set(excluded_filenames["async_only"]), filename_prefix
    )
    sync_functions = get_all_functions_in_directory(
        sync_dir, set(excluded_filenames["sync_only"]), filename_prefix
    )

    filtered_async = filter_and_remove_prefix(
        async_functions, set(excluded_functions["async_only"])
    )
    filtered_sync = filter_and_remove_prefix(
        sync_functions, set(excluded_functions["sync_only"]), normalize_sync
    )

    missing_in_async = set(filtered_sync) - set(filtered_async)
    missing_in_sync = set(filtered_async) - set(filtered_sync)

    def fmt_missing(missing, source):
        return "\n".join(
            f"  {func} from {', '.join(source.get(func, {'<unknown>'}))}"
            for func in sorted(missing)
        )

    assert not missing_in_async, (
        f"⚠️  {error_message_prefix} in async:\n"
        f"{fmt_missing(missing_in_async, sync_functions)}\n"
        "Please implement the async version or add it to `sync_only` in the appropriate exclusion list."
    )
    assert not missing_in_sync, (
        f"⚠️  {error_message_prefix} in sync:\n"
        f"{fmt_missing(missing_in_sync, async_functions)}\n"
        "Please implement the sync version or add it to `async_only` in the appropriate exclusion list."
    )


class TestConsistency:
    def test_api_consistency(self):
        compare_function_sets(
            GLIDE_ASYNC_COMMANDS_DIR,
            GLIDE_SYNC_COMMANDS_DIR,
            EXCLUDED_API_FUNCTIONS,
            EXCLUDED_API_FILENAMES,
            error_message_prefix="API Functions missing",
        )

    def test_tests_consistency(self):
        compare_function_sets(
            TESTS_ASYNC_DIR,
            TESTS_SYNC_DIR,
            EXCLUDED_TESTS,
            EXCLUDED_TESTS_FILENAMES,
            error_message_prefix="Tests missing",
            normalize_sync=remove_sync_prefix_from_test_name,
            filename_prefix="test",
        )
