/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import glide.api.logging.Logger;
import glide.api.models.exceptions.CircuitBreakerException;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.ExecAbortException;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Async registry for correlating native callbacks with Java {@link CompletableFuture}s.
 *
 * <p>Responsibilities:
 *
 * <ul>
 *   <li>Maintain a thread-safe mapping from correlation id to the original future
 *   <li>Enforce per-client max inflight requests in Java (0 = defer to core default)
 *   <li>Schedule optional Java-side timeouts with cancellable tasks
 *   <li>Perform atomic cleanup on completion to avoid races and leaks
 * </ul>
 *
 * <p>Timeouts can be enforced at the Java layer (for immediate user feedback) or deferred to the
 * Rust core (when timeoutMillis = 0). Backpressure defaults and concurrency tuning are handled by
 * the Rust core.
 */
public final class AsyncRegistry {

    /** Rate-limit interval for timeout/disconnect log messages (in nanoseconds) */
    private static final long LOG_RATE_LIMIT_NS = 5_000_000_000L; // 5 seconds

    /** Last log timestamp for timeout errors */
    private static final AtomicLong lastTimeoutLogNs = new AtomicLong(0);

    /** Last log timestamp for disconnect errors */
    private static final AtomicLong lastDisconnectLogNs = new AtomicLong(0);

    /** Suppressed timeout log count since last emitted log */
    private static final AtomicLong suppressedTimeoutLogs = new AtomicLong(0);

    /** Suppressed disconnect log count since last emitted log */
    private static final AtomicLong suppressedDisconnectLogs = new AtomicLong(0);

    /** What the registry keeps for one in-flight request. */
    private static final class Entry {
        final CompletableFuture<Object> future;
        final long registeredAtNanos;

        /** Java-side timeout task, or null when the core alone enforces the timeout. */
        volatile ScheduledFuture<?> timeoutTask;

        Entry(CompletableFuture<Object> future, long registeredAtNanos) {
            this.future = future;
            this.registeredAtNanos = registeredAtNanos;
        }

        void cancelTimeout() {
            if (timeoutTask != null) {
                timeoutTask.cancel(false);
            }
        }
    }

    /**
     * In-flight requests by correlation id. One entry per request, so registering and completing a
     * request each touch one map.
     */
    private static final ConcurrentHashMap<Long, Entry> activeFutures =
            new ConcurrentHashMap<>(estimateInitialCapacity());

    /**
     * Per-client inflight request counters. Maps client handle to the number of active requests for
     * that client.
     */
    private static final ConcurrentHashMap<Long, AtomicInteger> clientInflightCounts =
            new ConcurrentHashMap<>();

    /** Thread-safe ID generator for correlation IDs. */
    private static final AtomicLong nextId = new AtomicLong(1);

    /**
     * Shutdown flag to prevent race conditions between register() and shutdown()/failAllWithError().
     * Once set to true, register() will return pre-failed futures instead of adding to the registry.
     */
    private static final AtomicBoolean isShutdown = new AtomicBoolean(false);

    /**
     * Schedulers for timeout tasks, one daemon thread each, so they won't prevent JVM shutdown. Each
     * request's task goes to the scheduler picked by the registering thread, so concurrent callers
     * schedule and cancel on different queues: a single scheduler takes one lock for every schedule
     * and every cancel, which serializes all callers under load. Tasks are cancellable via {@link
     * ScheduledFuture#cancel(boolean)}; deadlines are unchanged.
     */
    private static final ScheduledThreadPoolExecutor[] timeoutSchedulers =
            newTimeoutSchedulers(timeoutSchedulerCount());

    /**
     * Number of timeout scheduler threads: system property {@code glide.timeoutSchedulerThreads} or
     * environment variable {@code GLIDE_TIMEOUT_SCHEDULER_THREADS}; default the number of available
     * processors, capped at {@value #MAX_TIMEOUT_SCHEDULERS}. A value of 1 keeps a single scheduler.
     */
    static int timeoutSchedulerCount() {
        String configured = System.getProperty("glide.timeoutSchedulerThreads");
        if (configured == null) {
            configured = System.getenv("GLIDE_TIMEOUT_SCHEDULER_THREADS");
        }
        return parseTimeoutSchedulerCount(configured, Runtime.getRuntime().availableProcessors());
    }

    static final int MAX_TIMEOUT_SCHEDULERS = 16;

    static int parseTimeoutSchedulerCount(String configured, int processors) {
        int fallback = Math.max(1, Math.min(MAX_TIMEOUT_SCHEDULERS, processors));
        if (configured == null || configured.trim().isEmpty()) {
            return fallback;
        }
        try {
            int n = Integer.parseInt(configured.trim());
            return n < 1 ? fallback : Math.min(MAX_TIMEOUT_SCHEDULERS, n);
        } catch (NumberFormatException e) {
            return fallback;
        }
    }

    private static ScheduledThreadPoolExecutor[] newTimeoutSchedulers(int count) {
        ScheduledThreadPoolExecutor[] schedulers = new ScheduledThreadPoolExecutor[count];
        for (int i = 0; i < count; i++) {
            schedulers[i] =
                    newTimeoutScheduler(count == 1 ? "GlideTimeoutScheduler" : "GlideTimeoutScheduler-" + i);
        }
        return schedulers;
    }

    /**
     * Below this many in-flight requests all timeout tasks go to the first scheduler. Its queue then
     * holds several tasks and a new task (with the latest deadline) does not become the queue's head,
     * so scheduling does not wake the scheduler thread; queues of their own would each hold about one
     * task and wake their thread on every request. Above it, tasks are spread to avoid lock
     * contention.
     */
    static final int SPREAD_MIN_IN_FLIGHT = 256;

    /** The scheduler for a timeout task registered by the current thread. */
    private static ScheduledThreadPoolExecutor timeoutSchedulerForCurrentThread() {
        if (timeoutSchedulers.length == 1) {
            return timeoutSchedulers[0];
        }
        return timeoutSchedulers[
                timeoutSchedulerIndex(
                        Thread.currentThread().getId(), activeFutures.size(), timeoutSchedulers.length)];
    }

    /**
     * Index of the scheduler for a task registered by thread {@code threadId} while {@code inFlight}
     * requests are in flight, the new request included: 0 below {@link #SPREAD_MIN_IN_FLIGHT},
     * otherwise a slot picked by the thread id, in {@code [0, schedulers)}.
     */
    static int timeoutSchedulerIndex(long threadId, int inFlight, int schedulers) {
        if (schedulers == 1 || inFlight < SPREAD_MIN_IN_FLIGHT) {
            return 0;
        }
        return (int) ((threadId ^ (threadId >>> 32)) & 0x7fffffff) % schedulers;
    }

    private static ScheduledThreadPoolExecutor newTimeoutScheduler(String threadName) {
        ScheduledThreadPoolExecutor scheduler =
                new ScheduledThreadPoolExecutor(
                        1,
                        r -> {
                            Thread t = new Thread(r, threadName);
                            t.setDaemon(true);
                            return t;
                        });
        // Almost every request completes before its timeout. Without this, each cancelled task stays
        // queued until its deadline, and the scheduler thread wakes once per request to discard it.
        scheduler.setRemoveOnCancelPolicy(true);
        return scheduler;
    }

    private static final Thread shutdownHook =
            new Thread(AsyncRegistry::handleJvmShutdown, "AsyncRegistry-Shutdown");

    static {
        if (!"false".equalsIgnoreCase(System.getProperty("glide.autoShutdownHook", "true"))) {
            Runtime.getRuntime().addShutdownHook(shutdownHook);
        }
    }

    /**
     * Handler invoked by the automatic JVM shutdown hook.
     *
     * <p>This is intentionally non-destructive. When the JVM is exiting, all shutdown hooks (this one
     * and any registered by the user) run concurrently, and the client must remain usable so that a
     * user's own shutdown hook can still issue commands (e.g. to persist state before exit). Setting
     * the {@link #isShutdown} gate or cancelling in-flight futures here would abort those legitimate
     * requests and previously surfaced as {@code ClosingException: Client is shutting down} (see <a
     * href="https://github.com/valkey-io/valkey-glide/issues/4809">#4809</a>).
     *
     * <p>Eager cleanup is unnecessary at JVM exit: all internal GLIDE threads (callback workers,
     * tokio runtime, timeout scheduler, cleaner) are daemon threads, and native resources are
     * reclaimed by the OS once the process terminates. Deterministic teardown remains available
     * through the explicit {@link #shutdown()} method and {@link
     * glide.internal.GlideCoreClient#close()}.
     */
    static void handleJvmShutdown() {
        // Intentionally a no-op: keep the client usable for concurrent user shutdown hooks.
    }

    /** Estimate initial capacity for the active futures map using inflight limit with margin. */
    private static int estimateInitialCapacity() {
        String env = System.getenv("GLIDE_MAX_INFLIGHT_REQUESTS");
        if (env != null) {
            try {
                int v = Integer.parseInt(env.trim());
                if (v > 0) return Math.max(16, v * 2);
            } catch (NumberFormatException ignored) {
            }
        }

        String prop = System.getProperty("glide.maxInflightRequests");
        if (prop != null) {
            try {
                int v = Integer.parseInt(prop.trim());
                if (v > 0) return Math.max(16, v * 2);
            } catch (NumberFormatException ignored) {
            }
        }

        return 2000; // Default with margin over core's 1000
    }

    /**
     * Register future with client-specific inflight limit, client handle for per-client tracking, and
     * optional Java-side timeout.
     *
     * <p>If the registry is shutting down, the future will be completed exceptionally with a
     * ClosingException and a special correlation ID (0) will be returned to indicate the registration
     * failed.
     *
     * @param future the future to register
     * @param maxInflightRequests per-client limit (0 = no Java-side limit, defer to core)
     * @param clientHandle native client handle for tracking
     * @param timeoutMillis Java-side timeout in milliseconds (0 = use Rust default timeout)
     * @return correlation ID for native callback, or 0 if shutdown is in progress
     */
    public static <T> long register(
            CompletableFuture<T> future, int maxInflightRequests, long clientHandle, long timeoutMillis) {
        // Direct clients key the inflight counter on the native handle.
        return register(future, maxInflightRequests, clientHandle, clientHandle, timeoutMillis);
    }

    /**
     * Register future with an inflight counter key distinct from the native handle.
     *
     * <p>Pooled clients draw their native handle from the same positive id space as directly-created
     * clients, so the two can collide and share one inflight counter. Callers that need a
     * collision-free counter (pooled clients) pass a {@code counterKey} in a disjoint range; the
     * {@code clientHandle} is unused here and retained only for signature parity with native
     * tracking.
     *
     * @param future the future to register
     * @param maxInflightRequests per-client limit (0 = no Java-side limit, defer to core)
     * @param clientHandle native client handle (unused for counting; kept for parity)
     * @param counterKey key for the per-client inflight counter, distinct from any other client's
     * @param timeoutMillis Java-side timeout in milliseconds (0 = use Rust default timeout)
     * @return correlation ID for native callback, or 0 if shutdown is in progress
     */
    public static <T> long register(
            CompletableFuture<T> future,
            int maxInflightRequests,
            long clientHandle,
            long counterKey,
            long timeoutMillis) {
        if (future == null) {
            throw new IllegalArgumentException("Future cannot be null");
        }

        // Check shutdown flag before registering to prevent race conditions
        // This ensures no futures are added after shutdown() starts clearing
        if (isShutdown.get()) {
            future.completeExceptionally(
                    new ClosingException("Client is shutting down, cannot register new requests"));
            return 0L; // Special ID indicating registration failed
        }

        // Client-specific inflight limit check
        // 0 means "use native/core defaults" - no limit enforcement in Java layer
        if (maxInflightRequests > 0) {
            enforceInflightLimit(counterKey, maxInflightRequests);
        }

        long correlationId = nextId.getAndIncrement();

        // Store the original future
        @SuppressWarnings("unchecked")
        CompletableFuture<Object> originalFuture = (CompletableFuture<Object>) future;

        // Store original future for completion by native code
        Entry entry = new Entry(originalFuture, System.nanoTime());
        activeFutures.put(correlationId, entry);

        // Double-check shutdown flag after insertion to handle race with shutdown()
        // If shutdown started between our first check and the put(), clean up and fail
        if (isShutdown.get()) {
            activeFutures.remove(correlationId);
            if (maxInflightRequests > 0) {
                decrementInflightCount(counterKey);
            }
            future.completeExceptionally(
                    new ClosingException("Client is shutting down, cannot register new requests"));
            return 0L;
        }

        // Schedule Java-side timeout if configured (0 = defer to Rust core timeout)
        if (timeoutMillis > 0) {
            entry.timeoutTask = scheduleTimeout(correlationId, originalFuture, timeoutMillis);
        }

        // Set up cleanup on the original future
        // This ensures proper resource cleanup when completed
        setupCleanup(correlationId, entry, maxInflightRequests, counterKey);

        return correlationId;
    }

    /** Enforce per-client inflight limit, throwing RequestException if exceeded. */
    private static void enforceInflightLimit(long clientHandle, int maxInflightRequests) {
        clientInflightCounts.compute(
                clientHandle,
                (key, counter) -> {
                    AtomicInteger value = counter != null ? counter : new AtomicInteger(0);
                    if (value.incrementAndGet() > maxInflightRequests) {
                        value.decrementAndGet();
                        throw new RequestException("Client reached maximum inflight requests");
                    }
                    return value;
                });
    }

    /**
     * Schedule a cancellable timeout task. If the request doesn't complete within timeoutMillis, the
     * future is completed exceptionally with TimeoutException and the native layer is notified.
     */
    private static ScheduledFuture<?> scheduleTimeout(
            long correlationId, CompletableFuture<Object> future, long timeoutMillis) {
        return timeoutSchedulerForCurrentThread()
                .schedule(
                        () -> {
                            if (future.completeExceptionally(new TimeoutException("Request timed out"))) {
                                GlideNativeBridge.markTimedOut(correlationId);
                            }
                        },
                        timeoutMillis,
                        TimeUnit.MILLISECONDS);
    }

    /**
     * Set up cleanup handler for when the future completes (success, error, or timeout). Performs
     * atomic cleanup to avoid races and leaks.
     */
    private static void setupCleanup(
            long correlationId, Entry entry, int maxInflightRequests, long clientHandle) {
        entry.future.whenComplete(
                (result, error) -> {
                    // Atomic cleanup - no race conditions. Cancel the timeout task if it has not
                    // fired yet, without interrupting the scheduler thread.
                    activeFutures.remove(correlationId, entry);
                    entry.cancelTimeout();

                    // Decrement per-client counter if applicable
                    if (maxInflightRequests > 0) {
                        decrementInflightCount(clientHandle);
                    }
                });
    }

    /** Decrement inflight count for client, removing the entry when it reaches zero. */
    private static void decrementInflightCount(long clientHandle) {
        clientInflightCounts.computeIfPresent(
                clientHandle,
                (key, counter) -> {
                    int remaining = counter.decrementAndGet();
                    // Clean up the entry when no more inflight requests
                    // to avoid leaking counters for inactive clients
                    return remaining <= 0 ? null : counter;
                });
    }

    /**
     * Complete callback with proper race condition handling. Returns false if already completed or
     * timed out.
     *
     * @param correlationId the correlation ID from register()
     * @param result the result to complete with
     * @return true if completed, false if already done
     */
    public static boolean completeCallback(long correlationId, Object result) {
        Entry entry = activeFutures.get(correlationId);
        // complete() returns false if already completed
        // This prevents IllegalStateException from completing twice
        // Note: cleanup happens automatically in whenComplete()
        return entry != null && entry.future.complete(result);
    }

    /**
     * Complete with error using a structured error code from native layer. Codes map to glide-core
     * RequestErrorType: 0=Unspecified, 1=ExecAbort, 2=Timeout, 3=Disconnect.
     *
     * @param correlationId the correlation ID from register()
     * @param errorTypeCode error type code from native layer
     * @param errorMessage error message from native layer
     * @return true if completed, false if already done
     */
    public static boolean completeCallbackWithErrorCode(
            long correlationId, int errorTypeCode, String errorMessage) {
        Entry entry = activeFutures.get(correlationId);
        if (entry == null) {
            return false;
        }

        String msg =
                (errorMessage == null || errorMessage.trim().isEmpty())
                        ? "Unknown error from native code"
                        : errorMessage;

        // Log elapsed time for timeout and disconnect errors (rate-limited)
        if (errorTypeCode == 2 || errorTypeCode == 3) {
            long elapsedMs = (System.nanoTime() - entry.registeredAtNanos) / 1_000_000;
            boolean isTimeout = errorTypeCode == 2;
            AtomicLong lastLogRef = isTimeout ? lastTimeoutLogNs : lastDisconnectLogNs;
            AtomicLong suppressedRef = isTimeout ? suppressedTimeoutLogs : suppressedDisconnectLogs;
            String errorTypeName = isTimeout ? "Timeout" : "Disconnect";

            long now = System.nanoTime();
            long lastLog = lastLogRef.get();
            if (now - lastLog >= LOG_RATE_LIMIT_NS && lastLogRef.compareAndSet(lastLog, now)) {
                long suppressed = suppressedRef.getAndSet(0);
                String suffix = suppressed > 0 ? " (suppressed " + suppressed + " similar)" : "";
                Logger.log(
                        Logger.Level.WARN,
                        "AsyncRegistry",
                        errorTypeName + " after " + elapsedMs + "ms: " + msg + suffix);
            } else {
                suppressedRef.incrementAndGet();
            }
        }

        RuntimeException ex;
        switch (errorTypeCode) {
            case 2:
                ex = new TimeoutException(msg);
                break;
            case 3:
                ex = new ClosingException(msg);
                break;
            case 1:
                ex = new ExecAbortException(msg);
                break;
            case 4:
                ex = new CircuitBreakerException(msg);
                break;
            case 5:
                ex = new ClosingException(msg);
                break;
            default:
                ex = new RequestException(msg);
                break;
        }

        return entry.future.completeExceptionally(ex);
    }

    /** Get current pending operation count. */
    public static int getPendingCount() {
        return activeFutures.size();
    }

    /**
     * Explicit, destructive shutdown cleanup - cancel all pending operations and stop the timeout
     * scheduler. Sets the {@link #isShutdown} gate so no new requests are accepted afterward.
     *
     * <p>This is <em>not</em> wired to the automatic JVM shutdown hook (that path is intentionally
     * non-destructive; see {@link #handleJvmShutdown()}). Call this only when you want deterministic
     * teardown of the registry.
     */
    public static void shutdown() {
        // Set shutdown flag first to prevent new registrations
        // This must happen before any clearing to avoid race conditions
        isShutdown.set(true);

        // Cancel timeout tasks without interrupting (they're just scheduled, not running),
        // then user futures with interrupt (may be blocked waiting)
        activeFutures.values().forEach(Entry::cancelTimeout);
        activeFutures.values().forEach(entry -> entry.future.cancel(true));
        activeFutures.clear();
        clientInflightCounts.clear();

        // Shutdown the timeout schedulers
        for (ScheduledThreadPoolExecutor scheduler : timeoutSchedulers) {
            scheduler.shutdownNow();
        }
    }

    /**
     * Fail all pending futures with a {@link ClosingException}. Called from the native layer when a
     * fatal infrastructure failure is detected (e.g., callback worker threads terminated or native
     * panic). This ensures no future is left dangling.
     *
     * @param errorMessage description of the failure cause
     */
    public static void failAllWithError(String errorMessage) {
        // Set shutdown flag first to prevent new registrations
        // This must happen before any clearing to avoid race conditions
        isShutdown.set(true);

        String msg =
                (errorMessage == null || errorMessage.isEmpty())
                        ? "Native callback infrastructure failed"
                        : errorMessage;
        activeFutures.forEach(
                (id, entry) -> entry.future.completeExceptionally(new ClosingException(msg)));
        activeFutures.values().forEach(Entry::cancelTimeout);
        activeFutures.clear();
        clientInflightCounts.clear();
    }

    /** Clean up per-client tracking when a client is closed. */
    public static void cleanupClient(long clientHandle) {
        clientInflightCounts.remove(clientHandle);
    }

    /** Reset all internal state. Intended for test isolation and client shutdown cleanup. */
    public static void reset() {
        // Reset shutdown flag first to allow new registrations
        isShutdown.set(false);

        // Cancel timeout tasks without interrupting
        activeFutures.values().forEach(Entry::cancelTimeout);
        activeFutures.clear();
        clientInflightCounts.clear();
        nextId.set(1);
    }

    /**
     * Returns the count of pending timeout tasks. Intended for testing to verify timeout tasks are
     * cancelled properly and don't accumulate.
     *
     * @return number of active timeout tasks
     */
    public static int getPendingTimeoutCount() {
        int pending = 0;
        for (Entry entry : activeFutures.values()) {
            if (entry.timeoutTask != null && !entry.timeoutTask.isDone()) {
                pending++;
            }
        }
        return pending;
    }

    /** Number of tasks in the timeout schedulers' queues. Intended for testing. */
    static int timeoutQueueSize() {
        int size = 0;
        for (ScheduledThreadPoolExecutor scheduler : timeoutSchedulers) {
            size += scheduler.getQueue().size();
        }
        return size;
    }

    /**
     * Number of tasks in each timeout scheduler's queue, by scheduler index. Intended for testing.
     */
    static int[] timeoutQueueSizes() {
        int[] sizes = new int[timeoutSchedulers.length];
        for (int i = 0; i < sizes.length; i++) {
            sizes[i] = timeoutSchedulers[i].getQueue().size();
        }
        return sizes;
    }

    /** Number of timeout scheduler threads in use. Intended for testing. */
    static int timeoutSchedulerThreads() {
        return timeoutSchedulers.length;
    }

    /**
     * Returns the count of active futures. Intended for testing to verify futures are cleaned up
     * properly.
     *
     * @return number of active futures
     */
    public static int getActiveFutureCount() {
        return activeFutures.size();
    }

    /**
     * Returns whether the registry is in shutdown state. Intended for testing and diagnostics.
     *
     * @return true if shutdown() or failAllWithError() has been called
     */
    public static boolean isShutdown() {
        return isShutdown.get();
    }

    /**
     * Remove the automatic shutdown hook, allowing users to manage shutdown manually. Call this if
     * you want to control shutdown behavior yourself.
     */
    public static void removeShutdownHook() {
        try {
            Runtime.getRuntime().removeShutdownHook(shutdownHook);
        } catch (IllegalStateException ignored) {
            // Hook was never registered or already removed
        }
    }
}
