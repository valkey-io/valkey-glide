/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;

/**
 * Keeps caller code off the native runtime worker when responses are completed inline ({@code
 * GLIDE_JNI_INLINE_CALLBACKS=1}).
 *
 * <p>The future returned to the caller is a {@link Guarded} future. Every dependent stage that is
 * attached to it (thenApply, whenComplete, thenCompose, orTimeout, ...) first calls {@link
 * Guarded#newIncompleteFuture()}, which records "stage attached" with a CAS. The completing thread
 * CASes "completing in place" first: if it wins, no stage is attached and only blocked {@code
 * get()}/{@code join()} waiters are woken, so no caller code runs on the worker; an attacher that
 * arrives meanwhile waits until the completion is published and then runs its stage itself. If a
 * stage is already attached, the completion is handed to a small continuation pool.
 *
 * <p>{@link CompletableFuture#allOf}, {@link CompletableFuture#anyOf} and the either/both methods
 * attach relays without {@code newIncompleteFuture()}. A relay still shows in {@link
 * CompletableFuture#getNumberOfDependents()}, while a thread blocked in {@code get()}/{@code
 * join()} is counted by this class before it waits, so the completion is handed off whenever there
 * are more dependents than counted waiters. Remaining gaps: a relay attached in the few
 * instructions between that check and the completion, or while a counted waiter has not yet started
 * to wait, runs on the completing thread. With the switch off, {@link #wrap} returns its argument
 * unchanged.
 */
public final class InlineGuard {
    static final boolean ENABLED = "1".equals(System.getenv("GLIDE_JNI_INLINE_CALLBACKS"));

    /** Java 8 has no newIncompleteFuture() hook: there every completion is handed off. */
    static final boolean HOOK =
            !System.getProperty("java.specification.version", "1.8").startsWith("1.");

    private static final class Pool {
        static final AtomicInteger N = new AtomicInteger();
        static final ExecutorService EXEC =
                Executors.newFixedThreadPool(
                        Math.max(2, Runtime.getRuntime().availableProcessors() / 4),
                        r -> {
                            Thread t = new Thread(r, "glide-continuation-" + N.getAndIncrement());
                            t.setDaemon(true);
                            return t;
                        });
    }

    private InlineGuard() {}

    /** Returns a guarded view of {@code f} when inline completion is on, else {@code f} itself. */
    public static <T> CompletableFuture<T> wrap(CompletableFuture<T> f) {
        if (!ENABLED) {
            return f;
        }
        Guarded<T> g = new Guarded<>();
        f.whenComplete(g::deliver);
        return g;
    }

    /** Caller-facing future that records whether a dependent stage was attached. */
    static final class Guarded<T> extends CompletableFuture<T> {
        private static final int FRESH = 0;
        private static final int COMPLETING = 1;
        private static final int ATTACHED = 2;
        private static final int DONE = 3;

        @SuppressWarnings("rawtypes")
        private static final AtomicIntegerFieldUpdater<Guarded> STATE =
                AtomicIntegerFieldUpdater.newUpdater(Guarded.class, "state");

        @SuppressWarnings("rawtypes")
        private static final AtomicIntegerFieldUpdater<Guarded> WAITERS =
                AtomicIntegerFieldUpdater.newUpdater(Guarded.class, "waiters");

        private volatile int state;

        /** Threads in get()/join() on this future (each may add one dependent while it waits). */
        private volatile int waiters;

        int waiters() {
            return waiters;
        }

        @Override
        public T get() throws java.lang.InterruptedException, java.util.concurrent.ExecutionException {
            if (isDone()) {
                return super.get();
            }
            WAITERS.incrementAndGet(this);
            try {
                return super.get();
            } finally {
                WAITERS.decrementAndGet(this);
            }
        }

        @Override
        public T get(long timeout, java.util.concurrent.TimeUnit unit)
                throws java.lang.InterruptedException,
                        java.util.concurrent.ExecutionException,
                        java.util.concurrent.TimeoutException {
            if (isDone()) {
                return super.get(timeout, unit);
            }
            WAITERS.incrementAndGet(this);
            try {
                return super.get(timeout, unit);
            } finally {
                WAITERS.decrementAndGet(this);
            }
        }

        @Override
        public T join() {
            if (isDone()) {
                return super.join();
            }
            WAITERS.incrementAndGet(this);
            try {
                return super.join();
            } finally {
                WAITERS.decrementAndGet(this);
            }
        }

        // Overrides CompletableFuture.newIncompleteFuture() on Java 9+ (not declared with @Override
        // because the client compiles against the Java 8 API, which does not have it).
        public <U> CompletableFuture<U> newIncompleteFuture() {
            for (; ; ) {
                int s = state;
                if (s == FRESH) {
                    if (STATE.compareAndSet(this, FRESH, ATTACHED)) {
                        break;
                    }
                } else if (s == COMPLETING) {
                    Thread.yield();
                } else {
                    break;
                }
            }
            return new CompletableFuture<>();
        }

        void deliver(T value, Throwable error) {
            // Waiters are read before dependents: a waiter that arrives in between only adds to the
            // dependents, which hands the completion off (the safe side).
            int blocked = waiters;
            if (HOOK
                    && state == FRESH
                    && getNumberOfDependents() <= blocked
                    && STATE.compareAndSet(this, FRESH, COMPLETING)) {
                finish(value, error);
                state = DONE;
            } else {
                Pool.EXEC.execute(() -> finish(value, error));
            }
        }

        private void finish(T value, Throwable error) {
            if (error != null) {
                completeExceptionally(error);
            } else {
                complete(value);
            }
        }
    }
}
