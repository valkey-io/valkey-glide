/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;

import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

public class InlineGuardTest {

    private void requireHook() {
        assumeTrue(InlineGuard.HOOK, "newIncompleteFuture() hook needs Java 9+");
    }

    @Test
    void noDependent_completesInPlace() {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        g.deliver("v", null);
        assertTrue(g.isDone());
        assertEquals("v", g.join());
    }

    @Test
    void attachedStage_neverRunsOnTheCompletingThread() throws Exception {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        AtomicReference<Thread> ran = new AtomicReference<>();
        CompletableFuture<String> stage =
                g.thenApply(
                        v -> {
                            ran.set(Thread.currentThread());
                            return v + "!";
                        });
        g.deliver("v", null);
        assertEquals("v!", stage.get(5, TimeUnit.SECONDS));
        assertNotSame(Thread.currentThread(), ran.get());
        assertTrue(ran.get().getName().startsWith("glide-continuation-"));
    }

    @Test
    void stageOnAllOfResult_neverRunsOnTheCompletingThread() throws Exception {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        AtomicReference<Thread> ran = new AtomicReference<>();
        CompletableFuture<Void> all =
                CompletableFuture.allOf(g).thenRun(() -> ran.set(Thread.currentThread()));
        CompletableFuture<Object> any = CompletableFuture.anyOf(g);
        g.deliver("v", null);
        all.get(5, TimeUnit.SECONDS);
        assertEquals("v", any.get(5, TimeUnit.SECONDS));
        assertNotSame(Thread.currentThread(), ran.get());
    }

    @Test
    void blockedWaiter_isWokenAndCompletedInPlace() throws Exception {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        AtomicReference<String> got = new AtomicReference<>();
        Thread waiter =
                new Thread(
                        () -> {
                            try {
                                got.set(g.get());
                            } catch (Exception e) {
                                got.set("error " + e);
                            }
                        });
        waiter.start();
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (g.waiters() == 0 && System.nanoTime() < deadline) {
            Thread.sleep(1);
        }
        assertEquals(1, g.waiters());
        // A blocked get()/join() parks in the guard, not through a Signaller, so it is NOT a
        // CompletableFuture dependent. The in-place test is then simply "no dependent attached".
        assertEquals(0, g.getNumberOfDependents());
        g.deliver("v", null);
        assertTrue(g.isDone(), "a future with only a blocked waiter is completed in place");
        waiter.join(5000);
        assertEquals("v", got.get());
        assertEquals(0, g.waiters());
    }

    @Test
    void error_isDeliveredToTheStage() {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        CompletableFuture<String> stage = g.thenApply(v -> v);
        RuntimeException boom = new RuntimeException("boom");
        g.deliver(null, boom);
        ExecutionException e =
                assertThrows(ExecutionException.class, () -> stage.get(5, TimeUnit.SECONDS));
        assertSame(boom, e.getCause());
        assertInstanceOf(RuntimeException.class, e.getCause());
    }

    /**
     * Finding 4: a timed get() that times out must not leave a lingering dependent. With the old
     * design a blocked waiter registered a Signaller counted in getNumberOfDependents(), and a
     * timeout between the two observations let a relay complete in place on the worker. Now a waiter
     * parks in the guard, so a timed-out get() leaves getNumberOfDependents() at 0, and a relay that
     * is present still forces a hand-off.
     */
    @Test
    void timedOutWaiter_leavesNoDependent_andRelayStillHandsOff() throws Exception {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        assertThrows(TimeoutException.class, () -> g.get(50, TimeUnit.MILLISECONDS));
        assertEquals(0, g.waiters(), "the timed-out waiter is gone");
        assertEquals(0, g.getNumberOfDependents(), "a timed-out waiter leaves no Signaller behind");

        AtomicReference<Thread> relayThread = new AtomicReference<>();
        CompletableFuture<Void> relay =
                CompletableFuture.allOf(g).thenRun(() -> relayThread.set(Thread.currentThread()));
        g.deliver("v", null);
        relay.get(5, TimeUnit.SECONDS);
        assertNotSame(
                Thread.currentThread(),
                relayThread.get(),
                "the relay must not run on the completing thread");
    }

    /**
     * Finding 3: a relay attached in the race window must never hang the completing thread. The relay
     * re-enters newIncompleteFuture() on the completing thread; that must not spin for a publication
     * only the completing thread can make. Stressed across many iterations racing a relay against the
     * completion; the old code hangs here, which @Timeout turns into a failure.
     */
    @Test
    @Timeout(30)
    void reentrantRelayDuringCompletion_doesNotHang() throws Exception {
        requireHook();
        for (int i = 0; i < 4000; i++) {
            InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
            // allOf attaches a relay invisibly to the state word; its body re-attaches a stage to g,
            // which re-enters newIncompleteFuture(). If the relay lands in the in-place window it runs
            // on the completing thread.
            CompletableFuture<?> reentrant =
                    CompletableFuture.allOf(g).thenCompose(ignored -> g.thenApply(v -> v));
            Thread attacher = new Thread(() -> CompletableFuture.allOf(g).thenRun(() -> {}));
            attacher.start();
            g.deliver("v", null);
            attacher.join(5000);
            reentrant.get(5, TimeUnit.SECONDS);
            assertTrue(g.isDone());
        }
    }

    /** Finding 5: the hand-off pool matches the callback workers' default size (2). */
    @Test
    void continuationPool_matchesCallbackWorkerSizing() {
        // No GLIDE_CALLBACK_WORKER_THREADS set in the unit-test JVM: both default to 2.
        assertEquals(2, InlineGuard.DEFAULT_CONTINUATION_THREADS);
        assertEquals(InlineGuard.DEFAULT_CONTINUATION_THREADS, InlineGuard.continuationThreads());
    }

    /** Starts a thread blocked in g.get() and returns it once it is counted as a waiter. */
    private static Thread blockedGetter(
            InlineGuard.Guarded<String> g, AtomicReference<Throwable> thrown) throws Exception {
        Thread t =
                new Thread(
                        () -> {
                            try {
                                g.get();
                            } catch (Throwable e) {
                                thrown.set(e);
                            }
                        });
        t.setDaemon(true);
        t.start();
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (g.waiters() == 0 && System.nanoTime() < deadline) {
            Thread.sleep(1);
        }
        assertEquals(1, g.waiters(), "the getter did not start waiting");
        return t;
    }

    /** A waiter blocked in get() wakes at once when another thread cancels the future. */
    @Test
    void blockedGet_wakesOnCancelFromAnotherThread() throws Exception {
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        AtomicReference<Throwable> thrown = new AtomicReference<>();
        Thread waiter = blockedGetter(g, thrown);
        Thread other = new Thread(() -> g.cancel(true));
        other.start();
        waiter.join(200);
        assertFalse(waiter.isAlive(), "get() did not wake within 200 ms of cancel(true)");
        assertInstanceOf(CancellationException.class, thrown.get());
    }

    /** A waiter blocked in get() wakes at once when another thread fails the future. */
    @Test
    void blockedGet_wakesOnCompleteExceptionallyFromAnotherThread() throws Exception {
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        AtomicReference<Throwable> thrown = new AtomicReference<>();
        Thread waiter = blockedGetter(g, thrown);
        RuntimeException boom = new RuntimeException("boom");
        Thread other = new Thread(() -> g.completeExceptionally(boom));
        other.start();
        waiter.join(200);
        assertFalse(waiter.isAlive(), "get() did not wake within 200 ms of completeExceptionally");
        assertInstanceOf(ExecutionException.class, thrown.get());
        assertSame(boom, thrown.get().getCause());
    }

    /** Java 9+: a waiter blocked in get() wakes when the orTimeout timer fails the future. */
    @Test
    void blockedGet_wakesOnOrTimeout() throws Exception {
        requireHook();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        AtomicReference<Throwable> thrown = new AtomicReference<>();
        Thread waiter = blockedGetter(g, thrown);
        // orTimeout is Java 9 API; the client compiles against the Java 8 API, hence reflection.
        CompletableFuture.class
                .getMethod("orTimeout", long.class, TimeUnit.class)
                .invoke(g, 50L, TimeUnit.MILLISECONDS);
        waiter.join(250);
        assertFalse(waiter.isAlive(), "get() did not wake within 200 ms of orTimeout(50 ms) firing");
        assertInstanceOf(ExecutionException.class, thrown.get());
        assertInstanceOf(TimeoutException.class, thrown.get().getCause());
    }
}
