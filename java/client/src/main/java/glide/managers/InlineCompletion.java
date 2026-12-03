/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.managers;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executor;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Completes the future returned for a command without running caller code on a native runtime
 * worker.
 *
 * <p>With inline completion ({@code GLIDE_JNI_INLINE_CALLBACKS=1}) the tokio worker that received
 * the response runs GLIDE's own conversion stage. Completing the caller's future there would also
 * run everything the caller attached to it (thenApply, whenComplete, ...) and wake threads blocked
 * in get()/join() from that worker, so a slow or blocking continuation would stall every connection
 * the worker serves. {@link #complete} therefore completes the future on the worker only when
 * nothing depends on it yet (completing it then runs no caller code: stages attached later run on
 * the attaching thread); when anything depends on it, the completion is handed to a small daemon
 * pool ({@code glide-continuation-N}). On any other thread (the callback worker pool) the future is
 * completed in place, as before.
 *
 * <p>The dependents check and the completion are two steps, so a stage attached by another thread
 * in between can still run on the worker. The window is the few instructions between the two.
 */
final class InlineCompletion {

    private InlineCompletion() {}

    private static final Executor CONTINUATIONS = newContinuationPool();

    private static Executor newContinuationPool() {
        int n = Math.max(2, Runtime.getRuntime().availableProcessors() / 4);
        AtomicInteger seq = new AtomicInteger();
        ThreadPoolExecutor pool =
                new ThreadPoolExecutor(
                        n,
                        n,
                        60,
                        TimeUnit.SECONDS,
                        new LinkedBlockingQueue<>(),
                        r -> {
                            Thread t = new Thread(r, "glide-continuation-" + seq.getAndIncrement());
                            t.setDaemon(true);
                            return t;
                        });
        pool.allowCoreThreadTimeOut(true);
        return pool;
    }

    /** True when the current thread is a native runtime worker that completes inline. */
    static boolean onRuntimeWorker() {
        return Thread.currentThread().getName().startsWith("glide-worker");
    }

    /** Whether completing {@code future} now on this thread could run caller code here. */
    static boolean mustHandOff(CompletableFuture<?> future) {
        return future.getNumberOfDependents() > 0 && onRuntimeWorker();
    }

    static <T> void complete(CompletableFuture<T> future, T value) {
        if (mustHandOff(future)) {
            CONTINUATIONS.execute(() -> future.complete(value));
        } else {
            future.complete(value);
        }
    }

    static void completeExceptionally(CompletableFuture<?> future, Throwable error) {
        if (mustHandOff(future)) {
            CONTINUATIONS.execute(() -> future.completeExceptionally(error));
        } else {
            future.completeExceptionally(error);
        }
    }
}
