//! JNI client management infrastructure extracted from JNI-java implementation
//! This module provides direct JNI calls to glide-core

use anyhow::Result;
use dashmap::DashMap;
use glide_core::client::Client as GlideClient;
use glide_core::client::ConnectionRequest;
use glide_core::errors::{error_message, error_type};
use jni::JNIEnv;
use jni::JavaVM;
use jni::objects::{GlobalRef, JClass, JObject, JStaticMethodID, JValue};
use jni::signature;
use jni::sys::{JNI_VERSION_1_8, jint, jlong, jstring};
use parking_lot::Mutex;
use redis::{RedisError as ServerError, Value as ServerValue};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use tokio::runtime::Runtime;

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: JavaVM, _reserved: *mut c_void) -> jint {
    // Cache JavaVM env for later use
    let _ = JVM.set(Arc::new(vm));

    // Pre-cache MethodCache and JavaValueConversionCache with correct classloader context
    // GlideCoreClientCache and RegistryMethodCache will be cached automatically later
    if let Some(jvm) = JVM.get()
        && let Ok(mut env) = jvm.get_env()
    {
        let _ = get_method_cache(&mut env);
        let _ = crate::get_java_value_conversion_cache(&mut env);
    }

    JNI_VERSION_1_8
}

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnUnload(_vm: *const JavaVM, _reserved: *const c_void) {
    // Clean up global references by setting cached Options to None
    // This triggers Drop on GlobalRef objects, which calls delete_global_ref
    // Note: All cache functions use unsafe transmute to return static references
    // from OnceLock data that lives for the entire program duration

    if let Some(cache_mutex) = METHOD_CACHE.get() {
        *cache_mutex.lock() = None;
    }

    if let Some(cache_mutex) = GLIDE_CORE_CLIENT_CACHE.get() {
        *cache_mutex.lock() = None;
    }

    // Clean up caches in lib.rs
    crate::cleanup_global_caches();
}

/// Invalidate cached JNI method IDs so the next call re-initializes them.
/// Called when callback completion fails — stale method IDs (e.g. from classloader
/// changes) would cause every subsequent callback to fail permanently. Clearing the
/// cache lets the fallback `find_class` path re-discover the correct method IDs.
///
/// Safe to call at any time: the Mutex<Option<...>> pattern means the next caller
/// will re-populate the cache from the current JNIEnv.
fn invalidate_jni_caches() {
    if let Some(cache_mutex) = METHOD_CACHE.get() {
        *cache_mutex.lock() = None;
    }
    if let Some(cache_mutex) = GLIDE_CORE_CLIENT_CACHE.get() {
        *cache_mutex.lock() = None;
    }
}

// Type aliases for complex types
type PushMessageTuple = (Vec<u8>, Vec<u8>, Option<Vec<u8>>);
type CallbackResult = Result<ServerValue, ServerError>;

// Runtime and JVM statics
pub static JVM: std::sync::OnceLock<Arc<JavaVM>> = std::sync::OnceLock::new();
static RUNTIME: std::sync::OnceLock<Runtime> = std::sync::OnceLock::new();

// Defaults for runtime and callback workers
// NOTE: minimum 2 worker threads required for MultiplexedConnection (scope feature).
// The connection's internal reader task must run concurrently with command sends.
const DEFAULT_RUNTIME_WORKER_THREADS: usize = 1;
/// Upper bound on an explicit override, so a wrong value cannot overflow
/// `worker_threads * 2` or tokio's thread sizing.
const MAX_RUNTIME_WORKER_THREADS: usize = 64;
const DEFAULT_CALLBACK_WORKER_THREADS: usize = 2;

// =========================
// Native buffer registry
// =========================
static NATIVE_BUFFER_REGISTRY: std::sync::OnceLock<dashmap::DashMap<u64, Vec<u8>>> =
    std::sync::OnceLock::new();
static NEXT_NATIVE_BUFFER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static TIMED_OUT_CALLBACKS: std::sync::OnceLock<dashmap::DashMap<jlong, ()>> =
    std::sync::OnceLock::new();

fn get_native_buffer_registry() -> &'static dashmap::DashMap<u64, Vec<u8>> {
    NATIVE_BUFFER_REGISTRY.get_or_init(dashmap::DashMap::new)
}

pub fn register_native_buffer(bytes: Vec<u8>) -> (u64, *mut u8, usize) {
    let id = NEXT_NATIVE_BUFFER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let registry = get_native_buffer_registry();
    registry.insert(id, bytes);
    // Obtain stable pointer/len from stored Vec
    let guard = registry.get(&id).expect("buffer just inserted");
    let ptr = guard.as_ptr() as *mut u8;
    let len = guard.len();
    (id, ptr, len)
}

pub fn free_native_buffer(id: u64) -> bool {
    let registry = get_native_buffer_registry();
    registry.remove(&id).is_some()
}

fn get_timed_out_callbacks() -> &'static dashmap::DashMap<jlong, ()> {
    TIMED_OUT_CALLBACKS.get_or_init(dashmap::DashMap::new)
}

pub fn mark_callback_timed_out(callback_id: jlong) {
    let registry = get_timed_out_callbacks();
    registry.insert(callback_id, ());
}

fn take_timed_out_callback(callback_id: jlong) -> bool {
    let registry = get_timed_out_callbacks();
    registry.remove(&callback_id).is_some()
}

/// Parses a `GLIDE_TOKIO_WORKER_THREADS` value. Unset or unparsable gives the default, and the
/// result is clamped to `1..=MAX_RUNTIME_WORKER_THREADS`, because tokio panics on
/// `worker_threads(0)`, which aborts the JVM.
fn resolve_worker_threads(env_value: Option<&str>) -> usize {
    env_value
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_RUNTIME_WORKER_THREADS)
        .clamp(1, MAX_RUNTIME_WORKER_THREADS)
}

/// Initialize or return the shared Tokio runtime.
pub(crate) fn get_runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        let worker_threads =
            resolve_worker_threads(std::env::var("GLIDE_TOKIO_WORKER_THREADS").ok().as_deref());

        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .max_blocking_threads(worker_threads * 2)
            .enable_all()
            .thread_name("glide-worker")
            .thread_stack_size(2 * 1024 * 1024)
            .thread_keep_alive(std::time::Duration::from_secs(60))
            .build()
            .expect("Failed to create Tokio runtime")
    })
}

/// Commands queued by [`spawn_command`] that no task has started yet.
static QUEUED_COMMANDS: Mutex<std::collections::VecDeque<QueuedCommand>> =
    Mutex::new(std::collections::VecDeque::new());

type QueuedCommand = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// Starts a command's task on the shared runtime.
///
/// Each command is spawned as its own task from the caller's thread, and tokio does not start
/// such tasks in spawn order: a worker regularly takes a newly spawned task ahead of the tasks it
/// has already queued. With `ordered` (the command's client starts its commands in submission
/// order, see [`starts_in_submission_order`]), a spawned task therefore does not run its own
/// command: it runs the oldest queued command that has not started yet, so the queued commands
/// start, and are sent, in the order they were submitted, whichever task runs first. Otherwise
/// the task runs its own command.
pub(crate) fn spawn_command(ordered: bool, command: impl Future<Output = ()> + Send + 'static) {
    if ordered {
        spawn_in_submission_order(get_runtime(), command);
    } else {
        get_runtime().spawn(command);
    }
}

/// Whether a new client starts its commands in submission order: its own `submission_order`
/// setting when it has one, otherwise `GLIDE_SUBMISSION_ORDER`, read when the client is created.
pub(crate) fn submission_order(setting: Option<bool>) -> bool {
    resolve_submission_order(
        setting,
        std::env::var("GLIDE_SUBMISSION_ORDER").ok().as_deref(),
    )
}

/// The client's setting wins over the environment variable, also when it turns ordering off.
fn resolve_submission_order(setting: Option<bool>, env_value: Option<&str>) -> bool {
    setting.unwrap_or_else(|| submission_order_requested(env_value))
}

/// Ordered starting is opt-in: only the value `1` turns it on.
fn submission_order_requested(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Handles of the clients that start their commands in submission order.
static ORDERED_CLIENTS: std::sync::OnceLock<dashmap::DashSet<u64>> = std::sync::OnceLock::new();

/// How many handles [`ORDERED_CLIENTS`] holds. While it is 0, the default, a command reads this
/// counter and never looks up its client.
static ORDERED_CLIENT_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn ordered_clients() -> &'static dashmap::DashSet<u64> {
    ORDERED_CLIENTS.get_or_init(dashmap::DashSet::new)
}

/// Records that the client behind `handle` starts its commands in submission order, if
/// `ordered`. Called before the handle is handed out, so every command issued with it sees the
/// record (a relaxed counter is enough: the caller received the handle after this call), and
/// the counter stays above 0 while the record exists.
pub(crate) fn register_submission_order(handle: u64, ordered: bool) {
    if ordered && ordered_clients().insert(handle) {
        ORDERED_CLIENT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Drops the record of a closed or discarded client.
pub(crate) fn forget_submission_order(handle: u64) {
    if ORDERED_CLIENT_COUNT.load(std::sync::atomic::Ordering::Relaxed) != 0
        && ordered_clients().remove(&handle).is_some()
    {
        ORDERED_CLIENT_COUNT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether the client behind `handle` starts its commands in submission order.
pub(crate) fn starts_in_submission_order(handle: u64) -> bool {
    ORDERED_CLIENT_COUNT.load(std::sync::atomic::Ordering::Relaxed) != 0
        && ordered_clients().contains(&handle)
}

fn spawn_in_submission_order(
    runtime: &Runtime,
    command: impl Future<Output = ()> + Send + 'static,
) {
    // Boxed before locking: a method call evaluates its receiver, here the lock, before its
    // argument, so boxing inline would allocate inside the section every caller shares.
    let command: QueuedCommand = Box::pin(command);
    QUEUED_COMMANDS.lock().push_back(command);
    runtime.spawn(async {
        // Every task is spawned after its own command was queued, so one is waiting.
        let oldest = QUEUED_COMMANDS.lock().pop_front();
        if let Some(command) = oldest {
            command.await;
        }
    });
}

/// Handle table for native clients.
type JniHandleTable = Arc<DashMap<u64, GlideClient>>;
type PendingMap = Arc<DashMap<u64, ConnectionRequest>>;

static JNI_HANDLE_TABLE: std::sync::OnceLock<JniHandleTable> = std::sync::OnceLock::new();
static PENDING_CONFIGS: std::sync::OnceLock<PendingMap> = std::sync::OnceLock::new();

pub(crate) fn get_handle_table() -> &'static JniHandleTable {
    JNI_HANDLE_TABLE.get_or_init(|| Arc::new(DashMap::new()))
}

pub(crate) fn get_pending_map() -> &'static PendingMap {
    PENDING_CONFIGS.get_or_init(|| Arc::new(DashMap::new()))
}

/// Allocate a JNI handle for an ordinary client. Draws from the shared
/// `glide_core::pool::allocate_client_id` sequence (see its doc for why).
pub fn generate_safe_handle() -> u64 {
    glide_core::pool::allocate_client_id()
}

/// Create actual glide-core Valkey client with specified configuration
pub async fn create_glide_client(
    connection_request: ConnectionRequest,
    push_tx: Option<tokio::sync::mpsc::UnboundedSender<redis::PushInfo>>,
) -> Result<GlideClient> {
    let client = GlideClient::new(connection_request, push_tx)
        .await
        .map_err(|e| {
            log::error!("Failed to create glide-core client: {e}");
            anyhow::anyhow!("Failed to create glide-core client: {e}")
        })?;
    Ok(client)
}

pub async fn ensure_client_for_handle(handle_id: u64) -> Result<GlideClient> {
    let table = get_handle_table();
    if let Some(entry) = table.get(&handle_id) {
        return Ok(entry.value().clone());
    }

    // Check for pending config and create lazily
    let pending = {
        let pm = get_pending_map();
        pm.remove(&handle_id).map(|(_, cfg)| cfg)
    };

    if let Some(mut cfg) = pending {
        cfg.lazy_connect = false;

        // Always setup push channel for push message support
        // This enables dynamic subscriptions to work,
        // even when no initial subscriptions are configured
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<redis::PushInfo>();

        let client = create_glide_client(cfg, Some(tx)).await?;
        table.insert(handle_id, client.clone());

        // Register in the glide-core scope registry for scope command execution
        glide_core::scope::register_client(handle_id, client.clone());

        // Always spawn push notification handler
        let jvm_arc = JVM.get().cloned();
        let handle_for_java = handle_id as jlong;
        get_runtime().spawn(async move {
            while let Some(push) = rx.recv().await {
                if let Some(jvm) = jvm_arc.as_ref()
                    && let Ok(mut env) = jvm.attach_current_thread_as_daemon()
                {
                    // Handle push notification callback to Java
                    handle_push_notification(&mut env, handle_for_java, push);
                }
            }
        });

        return Ok(table.get(&handle_id).unwrap().value().clone());
    }

    Err(anyhow::anyhow!("Client not found in handle_table"))
}

pub(crate) fn handle_push_notification(env: &mut JNIEnv, handle_id: jlong, push: redis::PushInfo) {
    use redis::{PushKind, Value};

    let as_bytes = |v: &Value| -> Option<Vec<u8>> {
        match v {
            Value::BulkString(b) => Some(b.to_vec()),
            _ => None,
        }
    };

    let mapped: Option<PushMessageTuple> = match push.kind {
        PushKind::Message | PushKind::SMessage => {
            if push.data.len() >= 2 {
                let channel = as_bytes(&push.data[0]).unwrap_or_default();
                let message = as_bytes(&push.data[1]).unwrap_or_default();
                Some((message, channel, None))
            } else {
                None
            }
        }
        PushKind::PMessage => {
            if push.data.len() >= 3 {
                let pattern = as_bytes(&push.data[0]).unwrap_or_default();
                let channel = as_bytes(&push.data[1]).unwrap_or_default();
                let message = as_bytes(&push.data[2]).unwrap_or_default();
                Some((message, channel, Some(pattern)))
            } else {
                None
            }
        }
        _ => None,
    };

    if let Some((m, c, p)) = mapped {
        let _ = env.push_local_frame(16);
        let jm = env.byte_array_from_slice(&m).ok();
        let jc = env.byte_array_from_slice(&c).ok();
        let jp = p.as_ref().and_then(|pp| env.byte_array_from_slice(pp).ok());

        if let (Some(jm), Some(jc)) = (jm, jc) {
            let jm_obj: JObject = jm.into();
            let jc_obj: JObject = jc.into();
            let jp_obj: JObject = jp.map(Into::into).unwrap_or(JObject::null());

            if let Ok(cache) = get_glide_core_client_cache_safe(env) {
                unsafe {
                    let _ = env.call_static_method_unchecked(
                        &cache.class,
                        cache.on_native_push,
                        signature::ReturnType::Primitive(signature::Primitive::Void),
                        &[
                            JValue::Long(handle_id).as_jni(),
                            JValue::Object(&jm_obj).as_jni(),
                            JValue::Object(&jc_obj).as_jni(),
                            JValue::Object(&jp_obj).as_jni(),
                        ],
                    );
                }
            }
        }

        let _ = unsafe { env.pop_local_frame(&JObject::null()) };
    }
}

/// Cache of required Java method IDs.
#[derive(Clone)]
pub(crate) struct MethodCache {
    async_handle_table_class: GlobalRef,
    complete_callback_method: JStaticMethodID,
    complete_error_with_code_method: JStaticMethodID,
    fail_all_method: JStaticMethodID,
}

static METHOD_CACHE: std::sync::OnceLock<Mutex<Option<MethodCache>>> = std::sync::OnceLock::new();

/// Get or initialize the method cache.
pub(crate) fn get_method_cache(env: &mut JNIEnv) -> Result<MethodCache> {
    let cache_mutex = METHOD_CACHE.get_or_init(|| Mutex::new(None));

    {
        let cache_guard = cache_mutex.lock();
        if let Some(cache) = cache_guard.as_ref() {
            return Ok(cache.clone());
        }
    }

    let class = env
        .find_class("glide/internal/AsyncRegistry")
        .map_err(|e| anyhow::anyhow!("Failed to find AsyncRegistry class: {e}"))?;

    let global_class = env
        .new_global_ref(&class)
        .map_err(|e| anyhow::anyhow!("Failed to create global class reference: {e}"))?;

    let complete_callback_method = env
        .get_static_method_id(&class, "completeCallback", "(JLjava/lang/Object;)Z")
        .map_err(|e| anyhow::anyhow!("Failed to get completeCallback method ID: {e}"))?;

    let complete_error_with_code_method = env
        .get_static_method_id(
            &class,
            "completeCallbackWithErrorCode",
            "(JILjava/lang/String;)Z",
        )
        .map_err(|e| {
            anyhow::anyhow!("Failed to get completeCallbackWithErrorCode method ID: {e}")
        })?;

    let fail_all_method = env
        .get_static_method_id(&class, "failAllWithError", "(Ljava/lang/String;)V")
        .map_err(|e| anyhow::anyhow!("Failed to get failAllWithError method ID: {e}"))?;

    let method_cache = MethodCache {
        async_handle_table_class: global_class,
        complete_callback_method,
        complete_error_with_code_method,
        fail_all_method,
    };

    // Store in cache
    {
        let mut cache_guard = cache_mutex.lock();
        *cache_guard = Some(method_cache.clone());
    }

    Ok(method_cache)
}

/// Callback job type handled by dedicated callback workers
type CallbackJob = (Arc<JavaVM>, jlong, CallbackResult, bool);

/// Global unbounded callback queue sender
static CALLBACK_SENDER: std::sync::OnceLock<Sender<CallbackJob>> = std::sync::OnceLock::new();

fn get_callback_worker_threads() -> usize {
    if let Ok(val) = std::env::var("GLIDE_CALLBACK_WORKER_THREADS") {
        val.parse::<usize>()
            .unwrap_or(DEFAULT_CALLBACK_WORKER_THREADS)
            .max(1)
    } else {
        DEFAULT_CALLBACK_WORKER_THREADS
    }
}

pub fn init_callback_workers() -> &'static Sender<CallbackJob> {
    CALLBACK_SENDER.get_or_init(|| {
        let (tx, rx) = channel::<CallbackJob>();
        let rx = Arc::new(std::sync::Mutex::new(rx));
        let worker_threads = get_callback_worker_threads();

        for i in 0..worker_threads {
            let rx_clone = Arc::clone(&rx);
            thread::Builder::new()
                .name(format!("glide-jni-callback-{i}"))
                .spawn(move || {
                    // Pre-attach to JVM once at thread start. attach_current_thread_as_daemon
                    // keeps the thread attached for its entire lifetime (no detach on drop).
                    // This eliminates per-callback attach overhead and the attach failure window.
                    let Some(jvm) = JVM.get() else {
                        log::error!("Callback worker {i}: JVM not cached, cannot start");
                        return;
                    };
                    let Ok(mut env) = jvm.attach_current_thread_as_daemon() else {
                        log::error!("Callback worker {i}: failed to attach to JVM at startup");
                        return;
                    };

                    loop {
                        let job_opt = {
                            let guard = rx_clone.lock().unwrap();
                            guard.recv().ok()
                        };
                        let Some((_, callback_id, result, binary_mode)) = job_opt else {
                            break;
                        };

                        // Process callback with pre-attached env
                        process_callback_job_with_env(&mut env, callback_id, result, binary_mode);
                    }
                })
                .expect("Failed to spawn callback worker thread");
        }

        tx
    })
}

/// Process a callback with an already-attached JNIEnv.
/// Used by pre-attached callback worker threads.
fn process_callback_job_with_env(
    env: &mut JNIEnv,
    callback_id: jlong,
    result: CallbackResult,
    binary_mode: bool,
) {
    if take_timed_out_callback(callback_id) {
        glide_logger::log_debug_rate_limited!(
            "jni_callback",
            5,
            format!(
                "Rust task completed for callback_id={} after Java timeout — result discarded.",
                callback_id
            )
        );
        return;
    }

    match result {
        Ok(server_value) => {
            let _ = env.push_local_frame(16);

            let java_result = if should_use_direct_buffer(&server_value) {
                create_direct_byte_buffer(env, server_value, !binary_mode)
            } else {
                crate::resp_value_to_java(env, server_value, !binary_mode)
            };

            if take_timed_out_callback(callback_id) {
                let _ = unsafe { env.pop_local_frame(&JObject::null()) };
                return;
            }

            match java_result {
                Ok(java_result) => {
                    if let Err(e) = complete_java_callback(env, callback_id, &java_result) {
                        log::error!("JNI completion failed for callback {callback_id}: {e}");
                        let _ = env.exception_clear();
                        invalidate_jni_caches();
                        fail_all_pending_futures(
                            env,
                            "JNI callback completion failed — cached method IDs may be stale",
                        );
                    }
                }
                Err(e) => {
                    let error_code = 0;
                    let error_msg = format!("Response conversion failed: {e}");
                    if let Err(e2) = complete_java_callback_with_error_code(
                        env,
                        callback_id,
                        error_code,
                        &error_msg,
                    ) {
                        log::error!("JNI error completion failed for callback {callback_id}: {e2}");
                        let _ = env.exception_clear();
                        invalidate_jni_caches();
                        fail_all_pending_futures(
                            env,
                            "JNI error callback completion failed — cached method IDs may be stale",
                        );
                    }
                }
            }
            let _ = unsafe { env.pop_local_frame(&JObject::null()) };
        }
        Err(server_err) => {
            if take_timed_out_callback(callback_id) {
                return;
            }

            let error_code = error_type(&server_err) as i32;
            let error_msg = error_message(&server_err);
            if let Err(e) =
                complete_java_callback_with_error_code(env, callback_id, error_code, &error_msg)
            {
                log::error!("JNI error completion failed for callback {callback_id}: {e}");
                let _ = env.exception_clear();
                invalidate_jni_caches();
                fail_all_pending_futures(
                    env,
                    "JNI error callback completion failed — cached method IDs may be stale",
                );
            }
        }
    }
}

/// Wraps `err` as a `ClientError`, so a connection error doesn't close the Java client.
/// A timeout passes through unchanged, since rebuilding it would lose `is_timeout`.
pub(crate) fn client_error_unless_timeout(err: ServerError, context: &'static str) -> ServerError {
    if err.is_timeout() {
        err
    } else {
        ServerError::from((
            redis::ErrorKind::ClientError,
            context,
            glide_core::errors::error_text(&err),
        ))
    }
}

/// Enqueue callback job to dedicated workers.
/// If the channel is dead (all workers terminated), sweeps all pending futures with error.
pub fn complete_callback(
    jvm: Arc<JavaVM>,
    callback_id: jlong,
    result: CallbackResult,
    binary_mode: bool,
) {
    let sender = init_callback_workers();
    if let Err(e) = sender.send((jvm.clone(), callback_id, result, binary_mode)) {
        log::error!("Callback channel dead, sweeping all pending futures: {e}");
        // Workers are dead — sweep the entire AsyncRegistry table
        if let Ok(mut env) = jvm.attach_current_thread_as_daemon() {
            fail_all_pending_futures(
                &mut env,
                "Native callback workers terminated — all pending requests failed",
            );
        } else {
            log::error!(
                "FATAL: Cannot attach to JVM to sweep futures — all pending requests will hang"
            );
        }
    }
}

/// Fail all pending futures in AsyncRegistry by calling failAllWithError from Java.
/// Used when fatal infrastructure failures are detected (channel dead, native panic).
pub fn fail_all_pending_futures(env: &mut JNIEnv, error_msg: &str) {
    let cache = match get_method_cache(env) {
        Ok(c) => c,
        Err(e) => {
            log::error!("Cannot sweep futures — failed to get method cache: {e}");
            return;
        }
    };
    let _ = env.push_local_frame(4);
    let msg = match env.new_string(error_msg) {
        Ok(s) => s,
        Err(e) => {
            log::error!("Cannot sweep futures — failed to create error string: {e}");
            let _ = unsafe { env.pop_local_frame(&JObject::null()) };
            return;
        }
    };
    if let Err(e) = unsafe {
        env.call_static_method_unchecked(
            &cache.async_handle_table_class,
            cache.fail_all_method,
            signature::ReturnType::Primitive(signature::Primitive::Void),
            &[JValue::Object(&msg).as_jni()],
        )
    } {
        log::error!("Failed to sweep pending futures via failAllWithError: {e}");
        let _ = env.exception_clear();
    }
    let _ = unsafe { env.pop_local_frame(&JObject::null()) };
}

/// Complete Java CompletableFuture with success result using cached method IDs.
pub fn complete_java_callback(
    env: &mut JNIEnv,
    callback_id: jlong,
    result: &JObject,
) -> Result<()> {
    let method_cache = get_method_cache(env)?;

    unsafe {
        env.call_static_method_unchecked(
            &method_cache.async_handle_table_class,
            method_cache.complete_callback_method,
            jni::signature::ReturnType::Primitive(jni::signature::Primitive::Boolean),
            &[
                JValue::Long(callback_id).as_jni(),
                JValue::Object(result).as_jni(),
            ],
        )
    }?;

    Ok(())
}

/// Complete Java CompletableFuture with error code and message using cached method IDs.
pub fn complete_java_callback_with_error_code(
    env: &mut JNIEnv,
    callback_id: jlong,
    error_code: i32,
    error: &str,
) -> Result<()> {
    let method_cache = get_method_cache(env)?;
    let _ = env.push_local_frame(4);
    let error_string = env.new_string(error)?;
    unsafe {
        env.call_static_method_unchecked(
            &method_cache.async_handle_table_class,
            method_cache.complete_error_with_code_method,
            jni::signature::ReturnType::Primitive(jni::signature::Primitive::Boolean),
            &[
                JValue::Long(callback_id).as_jni(),
                JValue::Int(error_code).as_jni(),
                JValue::Object(&error_string).as_jni(),
            ],
        )
    }?;
    let _ = unsafe { env.pop_local_frame(&JObject::null()) };
    Ok(())
}

/// Check if response should use DirectByteBuffer based on size threshold (16KB)
fn should_use_direct_buffer(value: &ServerValue) -> bool {
    const THRESHOLD: usize = 16 * 1024; // 16KB threshold

    match value {
        redis::Value::BulkString(data) => data.len() > THRESHOLD,
        redis::Value::Array(arr) => {
            // Only offload arrays composed of simple scalar types. Nested arrays/maps lose fidelity
            if arr.iter().any(|elem| !is_simple_scalar(elem)) {
                return false;
            }

            // Calculate total estimated size of array elements
            let total_size: usize = arr.iter().map(estimate_value_size).sum();
            total_size > THRESHOLD
        }
        redis::Value::Map(map) => {
            // Direct buffers are only safe when both keys and values are bulk strings; complex
            // structures (arrays, integers, maps) need full decoding to preserve types.
            if map.iter().any(|(k, v)| {
                !matches!(k, redis::Value::BulkString(_))
                    || !matches!(v, redis::Value::BulkString(_))
            }) {
                return false;
            }

            // Calculate total size of map (keys + values)
            let total_size: usize = map
                .iter()
                .map(|(k, v)| estimate_value_size(k) + estimate_value_size(v))
                .sum();
            total_size > THRESHOLD
        }
        redis::Value::Set(set) => {
            // Sets must also contain only scalar elements to be safely serialized.
            if set.iter().any(|elem| !is_simple_scalar(elem)) {
                return false;
            }

            // Calculate total size of set elements
            let total_size: usize = set.iter().map(estimate_value_size).sum();
            total_size > THRESHOLD
        }
        _ => false, // Other types (Int, Double, Boolean, etc.) are typically small
    }
}

fn is_simple_scalar(value: &ServerValue) -> bool {
    matches!(
        value,
        redis::Value::BulkString(_)
            | redis::Value::SimpleString(_)
            | redis::Value::Int(_)
            | redis::Value::Boolean(_)
            | redis::Value::Double(_)
            | redis::Value::Nil
            | redis::Value::Okay
            | redis::Value::BigNumber(_)
    )
}

/// Estimate the memory size of a ServerValue for threshold calculations
fn estimate_value_size(value: &ServerValue) -> usize {
    match value {
        redis::Value::Nil => 0,
        redis::Value::SimpleString(s) => s.len(),
        redis::Value::BulkString(data) => data.len(),
        redis::Value::Int(_) => 8,    // 64-bit int
        redis::Value::Double(_) => 8, // 64-bit double
        redis::Value::Boolean(_) => 1,
        redis::Value::Array(arr) => {
            arr.iter().map(estimate_value_size).sum::<usize>() + (arr.len() * 8) // overhead
        }
        redis::Value::Map(map) => {
            map.iter()
                .map(|(k, v)| estimate_value_size(k) + estimate_value_size(v))
                .sum::<usize>()
                + (map.len() * 16) // overhead for key-value pairs
        }
        redis::Value::Set(set) => {
            set.iter().map(estimate_value_size).sum::<usize>() + (set.len() * 8) // overhead
        }
        redis::Value::VerbatimString { text, .. } => text.len(),
        redis::Value::BigNumber(num) => num.to_string().len(), // Estimate size as string representation
        redis::Value::Push { data, .. } => data.iter().map(estimate_value_size).sum::<usize>(),
        redis::Value::ServerError(_) => 128, // Estimate for error messages
        redis::Value::Okay => 2,             // "OK"
        redis::Value::Attribute { data, .. } => estimate_value_size(data.as_ref()),
    }
}

/// Create DirectByteBuffer for large responses (>16KB) with zero-copy optimization
fn create_direct_byte_buffer<'local>(
    env: &mut JNIEnv<'local>,
    value: ServerValue,
    encoding_utf8: bool,
) -> Result<JObject<'local>, crate::errors::FFIError> {
    match value {
        redis::Value::BulkString(data) => {
            let (id, ptr, len) = register_native_buffer(data.into());
            let bb = unsafe { env.new_direct_byte_buffer(ptr.cast(), len)? };
            // Register Java-side cleaner to free native buffer when GC'd
            let obj: JObject = bb.into();
            let out = env.new_local_ref(&obj)?;
            register_buffer_cleaner(env, &out, id)?;
            Ok(out)
        }
        redis::Value::Array(arr) => {
            let serialized = serialize_array_to_bytes(arr, encoding_utf8)?;
            let (id, ptr, len) = register_native_buffer(serialized);
            let bb = unsafe { env.new_direct_byte_buffer(ptr.cast(), len)? };
            let obj: JObject = bb.into();
            let out = env.new_local_ref(&obj)?;
            register_buffer_cleaner(env, &out, id)?;
            Ok(out)
        }
        redis::Value::Map(map) => {
            let serialized = serialize_map_vec_to_bytes(map, encoding_utf8)?;
            let (id, ptr, len) = register_native_buffer(serialized);
            let bb = unsafe { env.new_direct_byte_buffer(ptr.cast(), len)? };
            let obj: JObject = bb.into();
            let out = env.new_local_ref(&obj)?;
            register_buffer_cleaner(env, &out, id)?;
            Ok(out)
        }
        _ => {
            // Fall back to regular conversion for other large types
            crate::resp_value_to_java(env, value, encoding_utf8)
        }
    }
}

fn register_buffer_cleaner<'local>(
    env: &mut JNIEnv<'local>,
    buffer: &JObject<'local>,
    id: u64,
) -> Result<(), crate::errors::FFIError> {
    let cache = get_glide_core_client_cache_safe(env).map_err(|_e| {
        // Map to a representative JNI error variant
        jni::errors::Error::JNIEnvMethodNotFound("GlideCoreClient cache")
    })?;
    unsafe {
        env.call_static_method_unchecked(
            &cache.class,
            cache.register_native_buffer_cleaner,
            signature::ReturnType::Primitive(signature::Primitive::Void),
            &[
                JValue::Object(buffer).as_jni(),
                JValue::Long(id as jlong).as_jni(),
            ],
        )?
    };

    Ok(())
}

/// Serialize array to bytes for DirectByteBuffer (simplified binary format)
fn serialize_array_to_bytes(
    arr: Vec<ServerValue>,
    _encoding_utf8: bool,
) -> Result<Vec<u8>, crate::errors::FFIError> {
    const NULL_VALUE: i32 = -1;
    const FALSE_BOOL: u8 = 0;
    const TRUE_BOOL: u8 = 1;

    let mut bytes = Vec::new();

    // Write array marker and length
    bytes.push(b'*'); // RESP array prefix
    bytes.extend_from_slice(&(arr.len() as u32).to_be_bytes());

    for value in arr {
        match value {
            redis::Value::Nil => {
                bytes.push(b'$'); // Bulk string marker
                bytes.extend_from_slice(&NULL_VALUE.to_be_bytes()); // -1 indicates null in binary format
            }
            redis::Value::BulkString(data) => {
                bytes.push(b'$'); // Bulk string marker
                bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
                bytes.extend_from_slice(&data);
            }
            redis::Value::SimpleString(s) => {
                // Normalize "ok" to "OK" while avoiding unnecessary allocations
                if s == "OK" {
                    let data = s.into_bytes();
                    bytes.push(b'+'); // Simple string marker
                    bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
                    bytes.extend_from_slice(&data);
                } else if s.eq_ignore_ascii_case("ok") {
                    bytes.push(b'+');
                    bytes.extend_from_slice(&2u32.to_be_bytes());
                    bytes.extend_from_slice(b"OK");
                } else {
                    let data = s.into_bytes();
                    bytes.push(b'+');
                    bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
                    bytes.extend_from_slice(&data);
                }
            }
            redis::Value::Okay => {
                let data = b"OK";
                bytes.push(b'+');
                bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
                bytes.extend_from_slice(data);
            }
            redis::Value::Int(n) => {
                bytes.push(b':'); // Integer marker
                bytes.extend_from_slice(&n.to_be_bytes());
            }
            redis::Value::Double(n) => {
                bytes.push(b','); // Double marker
                bytes.extend_from_slice(&n.to_be_bytes());
            }
            redis::Value::Boolean(b) => {
                bytes.push(b'?'); // Boolean marker
                bytes.push(if b { TRUE_BOOL } else { FALSE_BOOL });
            }
            redis::Value::BigNumber(n) => {
                let data = n.to_string().into_bytes();
                bytes.push(b'('); // BigNumber marker
                bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
                bytes.extend_from_slice(&data);
            }
            _ => {
                // For complex nested types, store as serialized string representation
                let repr = format!("{:?}", value);
                let data = repr.into_bytes();
                bytes.push(b'#'); // Complex type marker
                bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
                bytes.extend_from_slice(&data);
            }
        }
    }

    Ok(bytes)
}

/// Serialize map Vec<(K,V)> to bytes for DirectByteBuffer (simplified binary format)
fn serialize_map_vec_to_bytes(
    map: Vec<(ServerValue, ServerValue)>,
    _encoding_utf8: bool,
) -> Result<Vec<u8>, crate::errors::FFIError> {
    let mut bytes = Vec::new();

    // Write map marker and length
    bytes.push(b'%'); // Map prefix
    bytes.extend_from_slice(&(map.len() as u32).to_be_bytes());

    for (key, value) in map {
        // Serialize key
        if let redis::Value::BulkString(key_data) = key {
            bytes.extend_from_slice(&(key_data.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&key_data);
        } else {
            let key_repr = format!("{:?}", key).into_bytes();
            bytes.extend_from_slice(&(key_repr.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&key_repr);
        }

        // Serialize value
        if let redis::Value::BulkString(value_data) = value {
            bytes.extend_from_slice(&(value_data.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&value_data);
        } else {
            let value_repr = format!("{:?}", value).into_bytes();
            bytes.extend_from_slice(&(value_repr.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&value_repr);
        }
    }

    Ok(bytes)
}

/// Extract optional string parameter from JNI.
pub fn get_optional_string_param_raw(env: &mut JNIEnv, param: jstring) -> Option<String> {
    if param.is_null() {
        return None;
    }
    unsafe {
        let js = jni::objects::JString::from_raw(param);
        env.get_string(&js)
            .ok()
            .map(|s| s.to_str().unwrap_or("").to_string())
    }
}

/// JNI init hook to cache JVM and GlideCoreClient class/methods with correct classloader context.
///
/// This is called from `GlideCoreClient`'s static initializer in Java. We cache the class and
/// method IDs here rather than in `JNI_OnLoad` because `GlideCoreClient` may not be findable
/// via `env.find_class()` during `JNI_OnLoad` in environments with non-standard classloaders
/// (AWS Lambda, Spring Boot with nested JARs). The `class` parameter passed by JNI is already
/// loaded by the application classloader, bypassing `find_class` issues entirely.
///
/// Other caches (`MethodCache`, `JavaValueConversionCache`) are safe to initialize in
/// `JNI_OnLoad` because they only reference standard Java classes (`java/lang/Long`,
/// `java/util/HashMap`, etc.) which are always available from the bootstrap classloader.
#[unsafe(no_mangle)]
pub extern "system" fn Java_glide_internal_GlideCoreClient_onNativeInit(
    mut env: JNIEnv,
    class: JClass,
) {
    // Cache JVM
    if let Ok(jvm) = env.get_java_vm() {
        let _ = JVM.set(Arc::new(jvm));
    }

    // Cache GlideCoreClient class and method IDs with correct classloader context.
    // The 'class' parameter is GlideCoreClient, already loaded by the application classloader.
    if let Ok(global) = env.new_global_ref(&class)
        && let (Ok(on_native_push), Ok(register_cleaner)) = (
            env.get_static_method_id(&class, "onNativePush", "(J[B[B[B)V"),
            env.get_static_method_id(
                &class,
                "registerNativeBufferCleaner",
                "(Ljava/nio/ByteBuffer;J)V",
            ),
        )
    {
        let cache = GlideCoreClientCache {
            class: global,
            on_native_push,
            register_native_buffer_cleaner: register_cleaner,
        };
        let cache_mutex = GLIDE_CORE_CLIENT_CACHE.get_or_init(|| Mutex::new(None));
        *cache_mutex.lock() = Some(cache);
    }
}

/// Native free for DirectByteBuffer-backed native memory (called by Java Cleaner)
#[unsafe(no_mangle)]
pub extern "system" fn Java_glide_internal_GlideCoreClient_freeNativeBuffer(
    _env: JNIEnv,
    _class: JClass,
    id: jlong,
) {
    let id = id as u64;
    let _ = free_native_buffer(id);
}

#[derive(Clone)]
struct GlideCoreClientCache {
    class: GlobalRef,
    on_native_push: JStaticMethodID,
    register_native_buffer_cleaner: JStaticMethodID,
}

static GLIDE_CORE_CLIENT_CACHE: std::sync::OnceLock<Mutex<Option<GlideCoreClientCache>>> =
    std::sync::OnceLock::new();

/// Get GlideCoreClient cache, with fallback dynamic initialization.
///
/// Preferred path: return the cache populated by `onNativeInit` (correct classloader context).
/// Fallback: if `onNativeInit` wasn't called or failed, attempt `find_class` with the provided
/// `env`. This may fail in non-standard classloader environments but keeps the client resilient
/// in standard JVM setups.
fn get_glide_core_client_cache_safe(env: &mut JNIEnv) -> Result<GlideCoreClientCache> {
    let cache_mutex = GLIDE_CORE_CLIENT_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache_mutex.lock();
        if let Some(ref cache) = *guard {
            return Ok(cache.clone());
        }
    }

    // Fallback: try to initialize dynamically using the provided env
    let class = env.find_class("glide/internal/GlideCoreClient")?;
    let global = env.new_global_ref(&class)?;
    let on_native_push = env.get_static_method_id(&class, "onNativePush", "(J[B[B[B)V")?;
    let register_cleaner = env.get_static_method_id(
        &class,
        "registerNativeBufferCleaner",
        "(Ljava/nio/ByteBuffer;J)V",
    )?;

    let cache = GlideCoreClientCache {
        class: global,
        on_native_push,
        register_native_buffer_cleaner: register_cleaner,
    };

    let mut guard = cache_mutex.lock();
    if guard.is_none() {
        *guard = Some(cache);
    }

    Ok(guard.as_ref().cloned().unwrap())
}

/// Complete a callback with an error synchronously from the JNI calling thread.
/// This bypasses the async callback channel entirely — used for immediate rejection
/// (e.g., inflight limit exceeded) where the Java thread must not park.
///
/// Requires the calling thread to already have a JNIEnv (which JNI entry points always do).
pub fn complete_error_sync(
    env: &mut JNIEnv,
    callback_id: jni::sys::jlong,
    message: &str,
    error_code: i32,
) {
    let Ok(method_cache) = get_method_cache(env) else {
        log::error!(
            "complete_error_sync: method cache not initialized for callback_id={}",
            callback_id
        );
        return;
    };

    // Create the error message string — a small Java heap allocation,
    // not affected by native memory pressure.
    let Ok(error_msg) = env.new_string(message) else {
        log::error!(
            "complete_error_sync: failed to create error string for callback_id={}",
            callback_id
        );
        return;
    };

    // Call AsyncRegistry.completeCallbackWithErrorCode(callbackId, errorCode, errorMessage)
    let result = unsafe {
        env.call_static_method_unchecked(
            &method_cache.async_handle_table_class,
            method_cache.complete_error_with_code_method,
            jni::signature::ReturnType::Primitive(jni::signature::Primitive::Boolean),
            &[
                jni::sys::jvalue { j: callback_id },
                jni::sys::jvalue { i: error_code },
                jni::sys::jvalue {
                    l: error_msg.as_raw(),
                },
            ],
        )
    };

    if let Err(e) = result {
        log::error!(
            "complete_error_sync: JNI call failed for callback_id={}: {:?}",
            callback_id,
            e
        );
        let _ = env.exception_clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        client_error_unless_timeout, forget_submission_order, generate_safe_handle,
        register_submission_order, resolve_submission_order, resolve_worker_threads,
        serialize_array_to_bytes, spawn_in_submission_order, starts_in_submission_order,
        submission_order_requested,
    };
    use glide_core::errors::{RequestErrorType, error_type};
    use redis::{RedisError, Value, parse_redis_value};

    #[test]
    fn client_error_unless_timeout_passes_timeouts_through() {
        let err: RedisError = std::io::Error::from(std::io::ErrorKind::TimedOut).into();
        let bridged = client_error_unless_timeout(err, "ctx");
        assert_eq!(error_type(&bridged), RequestErrorType::Timeout);
    }

    #[test]
    fn client_error_unless_timeout_keeps_connection_errors_out_of_disconnect() {
        let err: RedisError = std::io::Error::from(std::io::ErrorKind::ConnectionReset).into();
        assert_eq!(error_type(&err), RequestErrorType::Disconnect);
        let bridged = client_error_unless_timeout(err, "ctx");
        assert_eq!(error_type(&bridged), RequestErrorType::Unspecified);
    }

    #[test]
    fn worker_threads_default_when_unset_or_invalid() {
        let default = super::DEFAULT_RUNTIME_WORKER_THREADS;
        assert_eq!(resolve_worker_threads(None), default);
        assert_eq!(resolve_worker_threads(Some("")), default);
        assert_eq!(resolve_worker_threads(Some("many")), default);
        assert_eq!(resolve_worker_threads(Some("-1")), default);
    }

    #[test]
    fn worker_threads_zero_is_raised_to_one() {
        assert_eq!(resolve_worker_threads(Some("0")), 1);
    }

    #[test]
    fn worker_threads_override_under_the_cap_is_honored() {
        assert_eq!(resolve_worker_threads(Some("4")), 4);
    }

    #[test]
    fn worker_threads_override_is_capped_at_64() {
        assert_eq!(resolve_worker_threads(Some("64")), 64);
        assert_eq!(resolve_worker_threads(Some("65")), 64);
        assert_eq!(resolve_worker_threads(Some(&usize::MAX.to_string())), 64);
    }

    #[test]
    fn ordinary_handles_and_pooled_ids_never_collide() {
        // Both allocators share one sequence (invariant on `allocate_client_id`).
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for _ in 0..1000 {
            let handle = generate_safe_handle();
            assert!(
                seen.insert(handle),
                "generate_safe_handle produced a duplicate id: {handle}"
            );
            let pooled = glide_core::pool::allocate_client_id();
            assert!(
                seen.insert(pooled),
                "allocate_client_id collided with an ordinary handle: {pooled}"
            );
        }
    }

    #[test]
    fn serialize_array_to_bytes_encodes_bool_double_bignumber_and_nil() {
        let big_number_value = parse_redis_value(b"(123456789012345678901234567890\r\n").unwrap();
        let Value::BigNumber(big_number) = big_number_value else {
            panic!("expected big number from parser");
        };

        let payload = vec![
            Value::Boolean(true),
            Value::Double(42.25),
            Value::BigNumber(big_number),
            Value::Nil,
        ];

        let bytes = match serialize_array_to_bytes(payload, false) {
            Ok(bytes) => bytes,
            Err(err) => panic!("serialization failed: {err}"),
        };

        // Array header: '*' + 4-byte element count.
        assert_eq!(bytes[0], b'*');
        assert_eq!(u32::from_be_bytes(bytes[1..5].try_into().unwrap()), 4);

        // Element 1: boolean true ('?'+1).
        assert_eq!(bytes[5], b'?');
        assert_eq!(bytes[6], 1);

        // Element 2: double (',' + 8 bytes).
        assert_eq!(bytes[7], b',');
        let decoded_double = f64::from_be_bytes(bytes[8..16].try_into().unwrap());
        assert_eq!(decoded_double, 42.25);

        // Element 3: big number ('(' + len + utf8 digits).
        assert_eq!(bytes[16], b'(');
        let big_number_len = u32::from_be_bytes(bytes[17..21].try_into().unwrap()) as usize;
        let big_number_text = std::str::from_utf8(&bytes[21..21 + big_number_len]).unwrap();
        assert_eq!(big_number_text, "123456789012345678901234567890");

        // Element 4: null bulk string ('$' + -1).
        let null_offset = 21 + big_number_len;
        assert_eq!(bytes[null_offset], b'$');
        assert_eq!(
            i32::from_be_bytes(bytes[null_offset + 1..null_offset + 5].try_into().unwrap()),
            -1
        );
    }

    #[test]
    fn submission_order_is_opt_in() {
        assert!(!submission_order_requested(None));
        assert!(submission_order_requested(Some("1")));
        for value in ["0", "", "true", " 1", "01", "2"] {
            assert!(!submission_order_requested(Some(value)), "{value:?}");
        }
    }

    #[test]
    fn a_client_setting_overrides_the_environment_variable() {
        assert!(resolve_submission_order(Some(true), None));
        assert!(resolve_submission_order(Some(true), Some("0")));
        assert!(!resolve_submission_order(Some(false), Some("1")));
        assert!(!resolve_submission_order(Some(false), None));
        assert!(resolve_submission_order(None, Some("1")));
        for value in [None, Some("0"), Some(""), Some("true")] {
            assert!(!resolve_submission_order(None, value), "{value:?}");
        }
    }

    #[test]
    fn only_clients_registered_as_ordered_start_in_submission_order() {
        // Fresh handles, so other tests' clients cannot collide with them.
        let ordered = generate_safe_handle();
        let unordered = generate_safe_handle();
        register_submission_order(ordered, true);
        register_submission_order(unordered, false);
        assert!(starts_in_submission_order(ordered));
        assert!(!starts_in_submission_order(unordered));
        forget_submission_order(ordered);
        forget_submission_order(unordered);
        assert!(!starts_in_submission_order(ordered));
    }

    #[test]
    fn commands_start_in_submission_order() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for i in 0..10_000 {
            let started = started.clone();
            spawn_in_submission_order(&runtime, async move {
                started.lock().unwrap().push(i);
                // Requeue on the worker, as a command waiting for its reply does.
                tokio::task::yield_now().await;
            });
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while started.lock().unwrap().len() < 10_000 {
            assert!(
                std::time::Instant::now() < deadline,
                "commands did not all start"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let started = started.lock().unwrap();
        assert!(
            started.windows(2).all(|w| w[0] < w[1]),
            "commands started out of order"
        );
    }
}
