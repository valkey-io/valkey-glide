/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import glide.api.logging.Logger;
import glide.api.models.exceptions.CircuitBreakerException;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.ExecAbortException;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.LockSupport;

/**
 * Async registry for correlating native callbacks with Java {@link CompletableFuture}s.
 *
 * <p>Responsibilities:
 *
 * <ul>
 *   <li>Maintain a thread-safe mapping from correlation id to the original future
 *   <li>Enforce per-client max inflight requests in Java (0 = defer to core default)
 *   <li>Enforce optional Java-side timeouts
 *   <li>Perform atomic cleanup on completion to avoid races and leaks
 * </ul>
 *
 * <p>Each request is one {@link Entry} in one map. Completion removes the entry and then completes
 * the future, so no cleanup stage is attached to the future. Java-side timeouts are enforced by one
 * daemon sweeper thread that scans the in-flight entries (bounded by the inflight limit) every 1-10
 * ms, instead of one scheduled task per request. The Rust core enforces the same request timeout,
 * so the Java check is a backstop that fires at most one sweep interval after the deadline.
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

    /**
     * One record per in-flight request: the future, its registration time, its Java-side deadline and
     * the inflight counter it holds.
     */
    private static final class Entry {
        final CompletableFuture<Object> future;
        final long registeredAtNanos;

        /** {@link System#nanoTime()} deadline; meaningful only when {@link #hasDeadline}. */
        final long deadlineNanos;

        final boolean hasDeadline;

        /** Inflight counter held by this request, or null when no Java-side limit applies. */
        final AtomicInteger counter;

        Entry(
                CompletableFuture<Object> future,
                long registeredAtNanos,
                long timeoutMillis,
                AtomicInteger counter) {
            this.future = future;
            this.registeredAtNanos = registeredAtNanos;
            this.hasDeadline = timeoutMillis > 0;
            this.deadlineNanos =
                    hasDeadline ? registeredAtNanos + TimeUnit.MILLISECONDS.toNanos(timeoutMillis) : 0L;
            this.counter = counter;
        }

        void release() {
            if (counter != null) {
                counter.decrementAndGet();
            }
        }
    }

    /** In-flight requests by correlation id. */
    private static final ConcurrentHashMap<Long, Entry> activeFutures =
            new ConcurrentHashMap<>(estimateInitialCapacity());

    /**
     * Per-client inflight request counters, keyed by the counter key. Read lock-free on the hot path;
     * an entry is removed when its client closes ({@link #cleanupClient(long)}).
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

    /** Longest and shortest sleep of the timeout sweeper between scans. */
    private static final long MAX_SWEEP_INTERVAL_NANOS = TimeUnit.MILLISECONDS.toNanos(10);

    private static final long MIN_SWEEP_INTERVAL_NANOS = TimeUnit.MILLISECONDS.toNanos(1);

    /**
     * Sweep interval: a twentieth of the shortest Java-side timeout registered so far, clamped to [1
     * ms, 10 ms].
     */
    private static volatile long sweepIntervalNanos = MAX_SWEEP_INTERVAL_NANOS;

    /** Daemon sweeper thread; started on the first registration that carries a timeout. */
    private static volatile Thread timeoutSweeper;

    private static final Object sweeperLock = new Object();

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
     * tokio runtime, timeout sweeper, cleaner) are daemon threads, and native resources are reclaimed
     * by the OS once the process terminates. Deterministic teardown remains available through the
     * explicit {@link #shutdown()} method and {@link glide.internal.GlideCoreClient#close()}.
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
        if (isShutdown.get()) {
            future.completeExceptionally(
                    new ClosingException("Client is shutting down, cannot register new requests"));
            return 0L; // Special ID indicating registration failed
        }

        // Client-specific inflight limit check (0 = defer to native/core defaults)
        AtomicInteger counter =
                maxInflightRequests > 0 ? acquireInflight(counterKey, maxInflightRequests) : null;

        long correlationId = nextId.getAndIncrement();

        @SuppressWarnings("unchecked")
        CompletableFuture<Object> originalFuture = (CompletableFuture<Object>) future;
        Entry entry = new Entry(originalFuture, System.nanoTime(), timeoutMillis, counter);
        activeFutures.put(correlationId, entry);

        // Double-check shutdown flag after insertion to handle race with shutdown()
        if (isShutdown.get()) {
            if (activeFutures.remove(correlationId, entry)) {
                entry.release();
            }
            future.completeExceptionally(
                    new ClosingException("Client is shutting down, cannot register new requests"));
            return 0L;
        }

        if (timeoutMillis > 0) {
            ensureSweeper(timeoutMillis);
        }

        return correlationId;
    }

    /** Take one inflight slot of the client's counter, throwing RequestException if none is left. */
    private static AtomicInteger acquireInflight(long counterKey, int maxInflightRequests) {
        AtomicInteger counter = clientInflightCounts.get(counterKey);
        if (counter == null) {
            counter = clientInflightCounts.computeIfAbsent(counterKey, k -> new AtomicInteger(0));
        }
        if (counter.incrementAndGet() > maxInflightRequests) {
            counter.decrementAndGet();
            throw new RequestException("Client reached maximum inflight requests");
        }
        return counter;
    }

    /** Start the timeout sweeper if needed and shorten its interval for short timeouts. */
    private static void ensureSweeper(long timeoutMillis) {
        long wanted =
                Math.max(
                        MIN_SWEEP_INTERVAL_NANOS,
                        Math.min(MAX_SWEEP_INTERVAL_NANOS, TimeUnit.MILLISECONDS.toNanos(timeoutMillis) / 20));
        if (wanted < sweepIntervalNanos) {
            sweepIntervalNanos = wanted;
        }
        if (timeoutSweeper != null) {
            return;
        }
        synchronized (sweeperLock) {
            if (timeoutSweeper == null) {
                Thread t = new Thread(AsyncRegistry::sweepLoop, "GlideTimeoutSweeper");
                t.setDaemon(true);
                t.start();
                timeoutSweeper = t;
            }
        }
    }

    private static void sweepLoop() {
        while (timeoutSweeper == Thread.currentThread()) {
            LockSupport.parkNanos(sweepIntervalNanos);
            sweepOnce(System.nanoTime());
        }
    }

    /**
     * Fail every entry past its deadline with a TimeoutException, and drop entries whose future was
     * already completed by someone else (for example cancelled by the caller).
     */
    static void sweepOnce(long nowNanos) {
        for (Map.Entry<Long, Entry> me : activeFutures.entrySet()) {
            Entry e = me.getValue();
            if (e.future.isDone()) {
                if (activeFutures.remove(me.getKey(), e)) {
                    e.release();
                }
            } else if (e.hasDeadline && nowNanos - e.deadlineNanos >= 0) {
                long id = me.getKey();
                if (activeFutures.remove(id, e)) {
                    e.release();
                    if (e.future.completeExceptionally(new TimeoutException("Request timed out"))) {
                        GlideNativeBridge.markTimedOut(id);
                    }
                }
            }
        }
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
        Entry e = activeFutures.remove(correlationId);
        if (e == null) {
            return false;
        }
        e.release();
        return e.future.complete(result);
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
        Entry e = activeFutures.remove(correlationId);
        if (e == null) {
            return false;
        }
        e.release();

        String msg =
                (errorMessage == null || errorMessage.trim().isEmpty())
                        ? "Unknown error from native code"
                        : errorMessage;

        // Log elapsed time for timeout and disconnect errors (rate-limited)
        if (errorTypeCode == 2 || errorTypeCode == 3) {
            long elapsedMs = (System.nanoTime() - e.registeredAtNanos) / 1_000_000;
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

        return e.future.completeExceptionally(ex);
    }

    /** Get current pending operation count. */
    public static int getPendingCount() {
        return activeFutures.size();
    }

    /**
     * Explicit, destructive shutdown cleanup - cancel all pending operations and stop the timeout
     * sweeper. Sets the {@link #isShutdown} gate so no new requests are accepted afterward.
     *
     * <p>This is <em>not</em> wired to the automatic JVM shutdown hook (that path is intentionally
     * non-destructive; see {@link #handleJvmShutdown()}). Call this only when you want deterministic
     * teardown of the registry.
     */
    public static void shutdown() {
        isShutdown.set(true);

        // Cancel user futures with interrupt (may be blocked waiting)
        activeFutures.values().forEach(e -> e.future.cancel(true));
        activeFutures.clear();
        clientInflightCounts.clear();

        stopSweeper();
    }

    private static void stopSweeper() {
        synchronized (sweeperLock) {
            Thread t = timeoutSweeper;
            timeoutSweeper = null;
            if (t != null) {
                LockSupport.unpark(t);
            }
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
        isShutdown.set(true);

        String msg =
                (errorMessage == null || errorMessage.isEmpty())
                        ? "Native callback infrastructure failed"
                        : errorMessage;
        activeFutures.forEach((id, e) -> e.future.completeExceptionally(new ClosingException(msg)));
        activeFutures.clear();
        clientInflightCounts.clear();
    }

    /** Clean up per-client tracking when a client is closed. */
    public static void cleanupClient(long clientHandle) {
        clientInflightCounts.remove(clientHandle);
    }

    /** Reset all internal state. Intended for test isolation and client shutdown cleanup. */
    public static void reset() {
        isShutdown.set(false);
        activeFutures.clear();
        clientInflightCounts.clear();
        nextId.set(1);
    }

    /**
     * Returns the count of pending requests that carry a Java-side timeout. Intended for testing to
     * verify timeouts are cleaned up properly and don't accumulate.
     *
     * @return number of active requests with a Java-side deadline
     */
    public static int getPendingTimeoutCount() {
        int n = 0;
        for (Entry e : activeFutures.values()) {
            if (e.hasDeadline) n++;
        }
        return n;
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
