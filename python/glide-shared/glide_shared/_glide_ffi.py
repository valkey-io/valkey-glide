# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import atexit
import platform
from pathlib import Path

from cffi import FFI


def find_libglide_ffi(lib_dir: Path) -> Path:
    """
    Searches for the correct shared library file depending on the OS.
    """
    possible_names = {
        "Linux": "libglide_ffi.so",
        "Darwin": "libglide_ffi.dylib",
        "Windows": "glide_ffi.dll",
    }

    system = platform.system()
    lib_name = possible_names.get(system)
    if not lib_name:
        raise RuntimeError(f"Unsupported platform: {system}")

    lib_path = lib_dir / lib_name
    if not lib_path.exists():
        # Library may be installed alongside glide_sync package
        try:
            import importlib.util

            spec = importlib.util.find_spec("glide_sync")
            if spec and spec.origin:
                glide_sync_dir = Path(spec.origin).resolve().parent
                lib_path = glide_sync_dir / lib_name
        except (ImportError, AttributeError, ValueError):
            pass
        if not lib_path.exists():
            raise FileNotFoundError(f"Could not find {lib_name} in {lib_dir}")

    return lib_path


CURR_DIR = Path(__file__).resolve().parent
LIB_FILE = find_libglide_ffi(CURR_DIR)

# How long exit waits for a credential provider, address resolver, Pub/Sub or
# MONITOR callback that is running to return.
_STOP_CALLBACKS_AT_EXIT_TIMEOUT_MS = 1000


def _stop_foreign_callbacks(lib) -> None:
    lib.stop_foreign_callbacks(_STOP_CALLBACKS_AT_EXIT_TIMEOUT_MS)


class _GlideFFI:
    """
    FFI manager. Each instance parses the whole cdef, so glide_shared and the
    async package share the module-level ``GlideFFI`` below; glide-sync's
    client builds its own (``glide_sync._ffi_instance._SYNC_FFI``). The
    underlying Rust library is the same shared object with process-global
    state regardless.
    """

    def __init__(self):
        self._init_ffi()

    def _init_ffi(self):
        self._ffi = FFI()

        self._ffi.cdef("""
            // ============== SCRIPT MANAGEMENT ==============
            typedef struct {
                uint8_t* ptr;
                size_t len;
                size_t capacity;
            } ScriptHashBuffer;

            ScriptHashBuffer* store_script(const uint8_t* script_bytes, size_t script_len);
            void free_script_hash_buffer(ScriptHashBuffer* buffer);
            char* drop_script(uint8_t* hash, size_t len);
            void free_drop_script_error(char* error);

            // ============== COMMAND EXECUTION ==============
            typedef enum {
                Null = 0,
                Int = 1,
                Float = 2,
                Bool = 3,
                String = 4,
                Array = 5,
                Map = 6,
                Sets = 7,
                Ok = 8,
                Error = 9
            } ResponseType;

            typedef struct CommandResponse {
                int response_type;
                int64_t int_value;
                double float_value;
                bool bool_value;
                char* string_value;
                int64_t string_value_len;
                struct CommandResponse* array_value;
                int64_t array_value_len;
                struct CommandResponse* map_key;
                struct CommandResponse* map_value;
                struct CommandResponse* sets_value;
                int64_t sets_value_len;
                void* arena_ptr;
            } CommandResponse;

            typedef struct {
                const char* command_error_message;
                int command_error_type;
            } CommandError;

            typedef struct {
                CommandResponse* response;
                CommandError* command_error;
                void* arena;
            } CommandResult;

            void free_command_response(CommandResponse* command_response_ptr);
            void free_response_arena(void* arena_ptr);
            void free_command_result(CommandResult* command_result_ptr);

            CommandResult* command(
                const void* client_adapter_ptr,
                uintptr_t channel,
                int command_type,
                unsigned long arg_count,
                const size_t *args,
                const unsigned long* args_len,
                const unsigned char* route_bytes,
                size_t route_bytes_len,
                uint64_t span_ptr
            );

            CommandResult* command_with_partial_results(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                int command_type,
                unsigned long arg_count,
                const size_t *args,
                const unsigned long* args_len,
                const unsigned char* route_bytes,
                size_t route_bytes_len,
                uint64_t span_ptr
            );

            CommandResult* command_with_buffer(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                int command_type,
                unsigned long arg_count,
                const size_t *args,
                const unsigned long* args_len,
                const unsigned char* route_bytes,
                size_t route_bytes_len,
                uint8_t* target_buf,
                size_t target_len,
                uint64_t span_ptr
            );

            CommandResult* command_with_buffers(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                int command_type,
                unsigned long arg_count,
                const size_t *args,
                const unsigned long* args_len,
                const unsigned char* route_bytes,
                size_t route_bytes_len,
                uint8_t** response_bufs,
                size_t* response_buf_lens,
                size_t response_buf_count,
                uint64_t span_ptr
            );

            CommandResult* invoke_script(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                const char* hash,
                unsigned long keys_count,
                const size_t* keys,
                const unsigned long* keys_len,
                unsigned long args_count,
                const size_t* args,
                const unsigned long* args_len,
                const unsigned char* route_bytes,
                size_t route_bytes_len,
                uint64_t span_ptr
            );

            CommandResult* update_connection_password(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                const char* password,
                bool immediate_authentication
            );

            CommandResult* refresh_iam_token(
                const void* client_adapter_ptr,
                uintptr_t request_id
            );

            CommandResult* get_cache_metrics(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                int metrics_type
            );

            // ============== CLIENT MANAGEMENT ==============
            typedef enum {
                Async = 0,
                Sync = 1
            } ClientTypeEnum;

            typedef void (*SuccessCallback)(uintptr_t index_ptr, const CommandResponse* message);
            typedef void (*FailureCallback)(uintptr_t index_ptr, const char* error_message, int error_type);

            // No-op callbacks exported from Rust — safe to call from any thread.
            void noop_success_callback(uintptr_t index_ptr, const CommandResponse* message);
            void noop_failure_callback(uintptr_t index_ptr, const char* error_message, int error_type);

            typedef void (*PubSubCallback)(
                uintptr_t client_ptr,
                int kind,
                const uint8_t* message,
                int64_t message_len,
                const uint8_t* channel,
                int64_t channel_len,
                const uint8_t* pattern,
                int64_t pattern_len
            );

            typedef uint16_t (*AddressResolverCallback)(
                uintptr_t client_id,
                const uint8_t* host,
                size_t host_len,
                uint16_t port,
                uint8_t* resolved_host_buf,
                size_t resolved_host_buf_len,
                size_t* resolved_host_len
            );

            typedef uint8_t (*CredentialProviderCallback)(
                uintptr_t client_id,
                uint8_t* access_key_id_buf,
                size_t access_key_id_buf_len,
                size_t* access_key_id_len,
                uint8_t* secret_access_key_buf,
                size_t secret_access_key_buf_len,
                size_t* secret_access_key_len,
                uint8_t* session_token_buf,
                size_t session_token_buf_len,
                size_t* session_token_len,
                int64_t* expires_at_epoch_millis
            );

            typedef struct {
                int _type;
                union {
                    struct {
                        SuccessCallback success_callback;
                        FailureCallback failure_callback;
                        bool allow_stack_response;
                    } async_client;
                };
            } ClientType;

            typedef struct {
                const void* conn_ptr;
                const char* connection_error_message;
                int connection_error_type;
            } ConnectionResponse;

            const ConnectionResponse* create_client(
                const uint8_t* connection_request_bytes,
                size_t connection_request_len,
                const ClientType* client_type,
                PubSubCallback pubsub_callback,
                AddressResolverCallback address_resolver,
                uintptr_t client_id
            );
            const ConnectionResponse* create_client_with_credential_provider(
                const uint8_t* connection_request_bytes,
                size_t connection_request_len,
                const ClientType* client_type,
                PubSubCallback pubsub_callback,
                AddressResolverCallback address_resolver,
                uintptr_t client_id,
                CredentialProviderCallback credential_provider
            );
            void close_client(const void* client_adapter_ptr);
            void init_async_pipe(int pipe_write_fd);
            void reinit_async_pipe(int pipe_write_fd);
            uint64_t glide_allocate_client_id(void);

            void free_pipe_error_string(char* ptr);
            void free_pubsub_pointer_payload(uint8_t* ptr, size_t len);

            void free_connection_response(ConnectionResponse* connection_response_ptr);

            // ============== BATCH EXECUTION ==============
            typedef enum {
                AllNodes = 0,
                AllPrimaries,
                Random,
                SlotId,
                SlotKey,
                ByAddress
            } RouteType;

            typedef enum {
                Primary = 0,
                Replica
            } SlotType;

            typedef struct {
                int route_type;
                int slot_id;
                const char* slot_key;
                int slot_type;
                const char* hostname;
                int port;
            } RouteInfo;

            typedef struct {
                int request_type;
                const uint8_t** args;
                size_t arg_count;
                const size_t* args_len;
                const RouteInfo* route_info;
            } CmdInfo;

            typedef struct {
                size_t cmd_count;
                const CmdInfo** cmds;
                bool is_atomic;
            } BatchInfo;

            typedef struct {
                bool retry_server_error;
                bool retry_connection_error;
                bool has_timeout;
                uint32_t timeout;
                const RouteInfo* route_info;
            } BatchOptionsInfo;

            CommandResult* batch(
                const void* client_ptr,
                uintptr_t callback_index,
                const BatchInfo* batch_ptr,
                bool raise_on_error,
                const BatchOptionsInfo* options_ptr,
                uint64_t span_ptr
            );

            // ============== CLUSTER SCAN ==============
            CommandResult* request_cluster_scan(
                const void* client_adapter_ptr,
                uintptr_t request_id,
                const char* cursor,
                unsigned long arg_count,
                const size_t* args,
                const unsigned long* args_len
            );

            void remove_cluster_scan_cursor(const char* cursor_id);

            // ============== LOGGING ==============
            typedef enum {
                ERROR = 0,
                WARN = 1,
                INFO = 2,
                DEBUG = 3,
                TRACE = 4,
                OFF = 5
            } Level;

            typedef struct {
                char* log_error;
                int level;
            } LogResult;

            LogResult* glide_log(int level, const char* identifier, const char* message);
            LogResult* init(const Level* level, const char* file_name);
            void free_log_result(LogResult* result_ptr);

            // ============== OPENTELEMETRY ==============
            typedef struct {
                const char* endpoint;
                bool has_sample_percentage;
                uint32_t sample_percentage;
            } OpenTelemetryTracesConfig;

            typedef struct {
                const char* endpoint;
            } OpenTelemetryMetricsConfig;

            typedef struct {
                const OpenTelemetryTracesConfig* traces;
                const OpenTelemetryMetricsConfig* metrics;
                bool has_flush_interval_ms;
                int64_t flush_interval_ms;
            } OpenTelemetryConfig;

            uint64_t create_otel_span(int request_type);
            uint64_t create_batch_otel_span();
            uint64_t create_named_otel_span(const char* span_name);
            uint64_t create_otel_span_with_parent(int request_type, uint64_t parent_span_ptr);
            uint64_t create_named_otel_span_with_trace_context(
                const char* span_name,
                const char* trace_id,
                const char* span_id,
                uint8_t trace_flags,
                const char* trace_state
            );
            uint64_t create_batch_otel_span_with_trace_context(
                const char* trace_id,
                const char* span_id,
                uint8_t trace_flags,
                const char* trace_state
            );
            void drop_otel_span(uint64_t span_ptr);
            const char* init_open_telemetry(const OpenTelemetryConfig* open_telemetry_config);

            // ============== STATISTICS ==============
            typedef struct {
                uint64_t total_connections;
                uint64_t total_clients;
                uint64_t total_values_compressed;
                uint64_t total_values_decompressed;
                uint64_t total_original_bytes;
                uint64_t total_bytes_compressed;
                uint64_t total_bytes_decompressed;
                uint64_t compression_skipped_count;
                uint64_t subscription_out_of_sync_count;
                uint64_t subscription_last_sync_timestamp;
            } Statistics;

            Statistics get_statistics();

            // ============== MONITOR ==============
            typedef void (*MonitorCallback)(
                uintptr_t client_ptr,
                double timestamp,
                int64_t db,
                const uint8_t* client_addr,
                int64_t client_addr_len,
                const uint8_t* command,
                int64_t command_len,
                const uint8_t* args_json,
                int64_t args_json_len
            );

            const ConnectionResponse* create_monitor_client(
                const uint8_t* connection_request_bytes,
                size_t connection_request_len,
                MonitorCallback monitor_callback
            );

            void close_monitor_client(const void* client_ptr);

            // ============== RDMA ==============
            typedef struct RdmaRegion RdmaRegion;
            typedef struct RdmaMemoryHold RdmaMemoryHold;

            typedef struct {
                const char* error_message;
                RdmaRegion* region;
            } RdmaRegistration;

            typedef struct {
                const char* error_message;
                int error_type;
                bool found;
                size_t bytes_written;
                bool has_checksum;
                uint32_t checksum;
                bool region_closed;
            } RdmaResult;

            bool rdma_available(void);
            bool rdma_usable(void);

            bool rdma_checksum(const uint8_t* data, size_t length, uint32_t* out);

            RdmaRegistration* register_rdma_region(
                const void* client_adapter_ptr,
                uint8_t* memory,
                size_t length
            );

            RdmaRegistration* register_rdma_cuda_region(
                const void* client_adapter_ptr,
                uint8_t* memory,
                size_t length
            );

            RdmaResult* rdma_get(
                const void* client_adapter_ptr,
                const uint8_t* key,
                size_t key_len,
                RdmaRegion* region,
                size_t offset,
                size_t length
            );

            typedef enum {
                RDMA_SET_CHECKSUM_SKIP = 0,
                RDMA_SET_CHECKSUM_COMPUTE = 1,
                RDMA_SET_CHECKSUM_KNOWN = 2
            } RdmaSetChecksumMode;

            RdmaResult* rdma_set(
                const void* client_adapter_ptr,
                const uint8_t* key,
                size_t key_len,
                RdmaRegion* region,
                size_t offset,
                size_t length,
                RdmaSetChecksumMode checksum_mode,
                uint32_t checksum
            );

            char* rdma_close_regions(const void* client_adapter_ptr);

            RdmaMemoryHold* free_rdma_region(RdmaRegion* region);
            bool rdma_memory_released(const RdmaMemoryHold* hold);
            void free_rdma_memory_hold(RdmaMemoryHold* hold);
            void free_rdma_registration(RdmaRegistration* registration);
            void free_rdma_result(RdmaResult* result);

            // ============== UTILITY FUNCTIONS ==============
            void free_c_string(char* s);
            unsigned long get_min_compressed_size();

            // ============== CLIENT-INSTANCE POOL ==============
            int64_t glide_pool_create(
                uint32_t max_size,
                uint32_t min_idle,
                uint64_t idle_timeout_ms,
                uint64_t request_timeout_ms,
                uint64_t abandon_timeout_ms,
                const uint8_t* connection_request_ptr,
                size_t connection_request_len,
                const ClientType* client_type
            );
            int64_t glide_pool_try_acquire(uint64_t pool_id);
            int64_t glide_pool_acquire_blocking(uint64_t pool_id, uint64_t timeout_ms);
            int32_t glide_pool_release(uint64_t pool_id, uint64_t lease_id);
            int32_t glide_pool_destroy(uint64_t pool_id);
            size_t glide_pool_lease_client(uint64_t pool_id, uint64_t lease_id, uint64_t *client_id_out);
            void glide_pool_release_client_ref(size_t adapter_ptr);
            typedef enum {
                Read = 0,
                UnknownPool = 1
            } PoolMetricsStatus;
            typedef struct {
                PoolMetricsStatus status;
                uint32_t idle;
                uint32_t active;
                uint32_t total;
            } PoolMetrics;
            PoolMetrics glide_pool_metrics(uint64_t pool_id);

            // ============== ISOLATED EXECUTION SCOPES ==============
            CommandResult* glide_scope_acquire_blocking(
                uint64_t client_id,
                const uint8_t* connection_request_ptr,
                size_t connection_request_len,
                bool has_routing_slot,
                uint16_t routing_slot,
                uint64_t timeout_ms
            );
            int32_t glide_scope_acquire_pipe(
                uint64_t client_id,
                const uint8_t* connection_request_ptr,
                size_t connection_request_len,
                bool has_routing_slot,
                uint16_t routing_slot,
                uint64_t timeout_ms,
                uintptr_t request_id,
                uint64_t pipe_client_id
            );
            int32_t glide_scope_release(uint64_t scope_id, uint64_t client_id);
            CommandResult* glide_scope_execute(
                uint64_t scope_id,
                const uint8_t* command_ptr,
                size_t command_len
            );

            bool stop_foreign_callbacks(uint64_t timeout_ms);
            """)

        # Load the shared library
        self._lib = self._ffi.dlopen(str(LIB_FILE.resolve()))

        # Resolve declared symbols before any finalizer can look them up while
        # its thread already holds a CFFI lock.
        for name in dir(self._lib):
            getattr(self._lib, name)

        # Before 3.13.8, CPython ends a native thread that calls into it after
        # finalization starts with pthread_exit, which aborts the process inside
        # the library. Stop its callbacks while they can still run. Every
        # instance loads the same library, so one registration serves them all.
        atexit.unregister(_stop_foreign_callbacks)
        atexit.register(_stop_foreign_callbacks, self._lib)

    @property
    def ffi(self):
        """Access to the FFI instance for creating C types and buffers."""
        return self._ffi

    @property
    def lib(self):
        """Access to the loaded library for calling functions."""
        return self._lib


# Singleton instance accessor
GlideFFI = _GlideFFI()
