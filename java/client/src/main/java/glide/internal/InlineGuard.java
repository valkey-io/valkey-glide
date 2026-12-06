/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;
import java.util.concurrent.atomic.AtomicReferenceFieldUpdater;
import java.util.concurrent.locks.LockSupport;

/**
 * Keeps caller code off the native runtime worker when responses are completed inline ({@code
 * GLIDE_JNI_INLINE_CALLBACKS=1}).
 *
 * <p>The future returned to the caller is a {@link Guarded} future. Every dependent stage that is
 * attached to it (thenApply, whenComplete, thenCompose, orTimeout, ...) first calls {@link
 * Guarded#newIncompleteFuture()}, which records "stage attached" with a CAS. The completing thread
 * CASes "completing in place" first: it wins only when no stage and no relay is attached, so no
 * caller code runs on the worker. A stage that attaches during that short window waits until the
 * completion is published and then runs on the attaching thread. If a stage or relay is already
 * attached, the completion is handed to the continuation pool.
 *
 * <p>A thread blocked in {@link #get()}/{@link #get(long, TimeUnit)}/{@link #join()} parks in this
 * class ({@link java.util.concurrent.locks.LockSupport}), not through a {@link CompletableFuture}
 * {@code Signaller}, so a blocked waiter does not appear in {@link
 * CompletableFuture#getNumberOfDependents()}. The in-place test is then "no dependent at all"
 * ({@code getNumberOfDependents() == 0}); it no longer nets a separately read waiter count against
 * the dependent count, so a timed {@code get()} that times out can never leave a relay to run on
 * the worker. Every public completion method wakes such a waiter at once (so {@code cancel}, {@code
 * completeExceptionally} and the {@code orTimeout} timer behave as on a plain future), and a waiter
 * re-checks {@link #isDone()} every 10 ms as a backstop for completion paths that bypass the public
 * methods.
 *
 * <p>{@link CompletableFuture#allOf}, {@link CompletableFuture#anyOf} and the either/both methods
 * attach relays without {@code newIncompleteFuture()}; such a relay shows in {@link
 * CompletableFuture#getNumberOfDependents()}, so the completion is handed off. The one remaining
 * window, documented in the class and unchanged from before, is a relay attached in the few
 * instructions between the dependents check and the completion. With the switch off, {@link #wrap}
 * returns its argument unchanged.
 */
public final class InlineGuard {
    static final boolean ENABLED = "1".equals(System.getenv("GLIDE_JNI_INLINE_CALLBACKS"));

    /** Java 8 has no newIncompleteFuture() hook: there every completion is handed off. */
    static final boolean HOOK =
            !System.getProperty("java.specification.version", "1.8").startsWith("1.");

    /** Default callback worker threads; mirrors DEFAULT_CALLBACK_WORKER_THREADS in jni_client.rs. */
    static final int DEFAULT_CONTINUATION_THREADS = 2;

    private static final class Pool {
        static final AtomicInteger N = new AtomicInteger();
        static final ExecutorService EXEC =
                Executors.newFixedThreadPool(
                        continuationThreads(),
                        r -> {
                            Thread t = new Thread(r, "glide-continuation-" + N.getAndIncrement());
                            t.setDaemon(true);
                            return t;
                        });
    }

    /**
     * Size of the hand-off pool. It matches the native callback workers (environment variable {@code
     * GLIDE_CALLBACK_WORKER_THREADS}, default {@value #DEFAULT_CONTINUATION_THREADS}) so that a
     * caller stage handed off here has no smaller a thread budget than the same stage gets on the
     * callback workers with the switch off. A stage that blocks on a nested request (for example
     * {@code client.get(a).thenApply(v -> client.get(b).join())}) can exhaust either pool; the two
     * are sized the same, so the switch does not make that worse.
     */
    static int continuationThreads() {
        String v = System.getenv("GLIDE_CALLBACK_WORKER_THREADS");
        if (v != null) {
            try {
                int n = Integer.parseInt(v.trim());
                if (n > 0) {
                    return n;
                }
            } catch (NumberFormatException ignored) {
                // fall through to the default
            }
        }
        return DEFAULT_CONTINUATION_THREADS;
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

        @SuppressWarnings({"rawtypes", "unchecked"})
        private static final AtomicReferenceFieldUpdater<Guarded, ConcurrentLinkedQueue> PARKED =
                AtomicReferenceFieldUpdater.newUpdater(
                        Guarded.class, ConcurrentLinkedQueue.class, "parked");

        @SuppressWarnings("rawtypes")
        private static final AtomicReferenceFieldUpdater<Guarded, Thread> SINGLE =
                AtomicReferenceFieldUpdater.newUpdater(Guarded.class, Thread.class, "singleWaiter");

        private volatile int state;

        /** Threads waiting in get()/join() (for diagnostics and tests). */
        private volatile int waiters;

        /** The one thread parked in get()/join() when only one waits (the usual case). */
        private volatile Thread singleWaiter;

        /** Further threads parked in get()/join(); created by the second waiter, else null. */
        private volatile ConcurrentLinkedQueue<Thread> parked;

        /** Longest a blocked get()/join() parks before it re-checks isDone(). */
        static final long BACKSTOP_MS = 10L;

        private static final long BACKSTOP_NANOS = TimeUnit.MILLISECONDS.toNanos(BACKSTOP_MS);

        /** The thread completing this future in place, so it never waits for its own publication. */
        private volatile Thread completer;

        int waiters() {
            return waiters;
        }

        @Override
        public T get() throws InterruptedException, ExecutionException {
            awaitDone(0L);
            return super.get();
        }

        @Override
        public T get(long timeout, TimeUnit unit)
                throws InterruptedException, ExecutionException, TimeoutException {
            if (!awaitDone(unit.toNanos(timeout))) {
                throw new TimeoutException();
            }
            return super.get();
        }

        @Override
        public T join() {
            boolean interrupted = false;
            try {
                while (true) {
                    try {
                        awaitDone(0L);
                        break;
                    } catch (InterruptedException e) {
                        // CompletableFuture.join() is not interruptible: keep waiting, restore the flag.
                        interrupted = true;
                    }
                }
            } finally {
                if (interrupted) {
                    Thread.currentThread().interrupt();
                }
            }
            return super.join();
        }

        /**
         * Park until this future is done. A waiter here never registers a {@link CompletableFuture}
         * {@code Signaller}, so it is invisible to {@link #getNumberOfDependents()}. It adds its thread
         * to {@link #parked} and parks; a completer unparks every thread in that queue.
         *
         * <p>Every public completion method ({@link #complete}, {@link #completeExceptionally}, {@link
         * #cancel}, {@link #obtrudeValue}, {@link #obtrudeException}, and so the timers of {@code
         * orTimeout}/{@code completeOnTimeout}) wakes waiters at once. Paths that complete the future
         * without a public method (for example {@code completeAsync}) are caught by the wait itself,
         * which re-checks {@link #isDone()} at least every {@value #BACKSTOP_MS} ms.
         *
         * @param nanos timeout in nanoseconds, or {@code 0} to wait without a deadline
         * @return {@code true} once done, {@code false} only on timeout
         */
        private boolean awaitDone(long nanos) throws InterruptedException {
            if (isDone()) {
                return true;
            }
            boolean timed = nanos > 0;
            long deadline = timed ? System.nanoTime() + nanos : 0L;
            Thread me = Thread.currentThread();
            // The first waiter takes the single slot; only a second concurrent waiter needs the queue.
            // Either is published before isDone() is read; see wakeWaiters() for why no wake-up is lost.
            boolean single = SINGLE.compareAndSet(this, null, me);
            ConcurrentLinkedQueue<Thread> q = single ? null : parkedQueue();
            WAITERS.incrementAndGet(this);
            if (q != null) {
                q.add(me);
            }
            try {
                while (!isDone()) {
                    if (Thread.interrupted()) {
                        throw new InterruptedException();
                    }
                    if (timed) {
                        long rem = deadline - System.nanoTime();
                        if (rem <= 0) {
                            return false;
                        }
                        LockSupport.parkNanos(this, Math.min(rem, BACKSTOP_NANOS));
                    } else {
                        LockSupport.parkNanos(this, BACKSTOP_NANOS);
                    }
                }
                return true;
            } finally {
                if (single) {
                    singleWaiter = null;
                } else {
                    q.remove(me);
                }
                WAITERS.decrementAndGet(this);
            }
        }

        private ConcurrentLinkedQueue<Thread> parkedQueue() {
            ConcurrentLinkedQueue<Thread> q = parked;
            if (q == null) {
                PARKED.compareAndSet(this, null, new ConcurrentLinkedQueue<Thread>());
                q = parked;
            }
            return q;
        }

        @Override
        public boolean complete(T value) {
            boolean done = super.complete(value);
            wakeWaiters();
            return done;
        }

        @Override
        public boolean completeExceptionally(Throwable ex) {
            boolean done = super.completeExceptionally(ex);
            wakeWaiters();
            return done;
        }

        @Override
        public boolean cancel(boolean mayInterruptIfRunning) {
            boolean done = super.cancel(mayInterruptIfRunning);
            wakeWaiters();
            return done;
        }

        @Override
        public void obtrudeValue(T value) {
            super.obtrudeValue(value);
            wakeWaiters();
        }

        @Override
        public void obtrudeException(Throwable ex) {
            super.obtrudeException(ex);
            wakeWaiters();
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
                    // A stage attached by the completing thread itself (a relay running inside
                    // complete()) must not wait for a publication only that thread can make; that
                    // would hang the worker. Other threads wait until the completion is published.
                    if (completer == Thread.currentThread()) {
                        break;
                    }
                    Thread.yield();
                } else {
                    break;
                }
            }
            return new CompletableFuture<>();
        }

        void deliver(T value, Throwable error) {
            if (HOOK
                    && state == FRESH
                    && getNumberOfDependents() == 0
                    && STATE.compareAndSet(this, FRESH, COMPLETING)) {
                completer = Thread.currentThread();
                try {
                    finish(value, error);
                } finally {
                    state = DONE;
                }
            } else {
                Pool.EXEC.execute(() -> finish(value, error));
            }
        }

        /** Completes through the overridden public methods, which wake blocked waiters. */
        private void finish(T value, Throwable error) {
            if (error != null) {
                completeExceptionally(error);
            } else {
                complete(value);
            }
        }

        /**
         * Unpark threads waiting in {@link #awaitDone(long)}; called after the result is set. No
         * wake-up is lost: a waiter publishes itself (single slot or queue) and then reads the result
         * ({@link #isDone()}), while a completer writes the result and then reads the slot and the
         * queue, all through volatile accesses. So either the completer sees the waiter and unparks it,
         * or the waiter sees the result and does not park. The {@value #BACKSTOP_MS} ms park slice is a
         * further backstop.
         */
        private void wakeWaiters() {
            Thread t = singleWaiter;
            if (t != null) {
                LockSupport.unpark(t);
            }
            ConcurrentLinkedQueue<Thread> q = parked;
            if (q != null) {
                for (Thread w : q) {
                    LockSupport.unpark(w);
                }
            }
        }
    }
}
