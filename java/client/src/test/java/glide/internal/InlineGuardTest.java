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

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicInteger;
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

    /**
     * A guard whose blocked waiters re-check isDone() only every 30 s, so that the wake tests below
     * pass only if a completion unparks the waiter (wakeWaiters()), not through the 10 ms backstop.
     */
    private static final class SlowBackstop extends InlineGuard.Guarded<String> {
        @Override
        long backstopNanos() {
            return TimeUnit.SECONDS.toNanos(30);
        }
    }

    @Test
    void blockedWaiter_isWokenAndCompletedInPlace() throws Exception {
        requireHook();
        InlineGuard.Guarded<String> g = new SlowBackstop();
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
     * A guard whose complete() attaches a relay inside the in-place window: after deliver() has found
     * no dependent and marked the future COMPLETING, and before the result is published. That window
     * is a few instructions wide; this subclass (the reason Guarded is not final) opens it
     * deterministically. allOf() pushes the relay without newIncompleteFuture(), as a racing thread
     * would. The relay then runs inside complete() on the completing thread, and its stage attaches
     * to this future again, re-entering newIncompleteFuture() there while the state is COMPLETING.
     */
    private static final class ReentrantRelayProbe extends InlineGuard.Guarded<String> {
        volatile Thread completing;
        volatile CompletableFuture<Void> relay;
        final AtomicReference<Thread> relayThread = new AtomicReference<>();

        @Override
        public boolean complete(String value) {
            if (relay == null && Thread.currentThread() == completing) {
                relay =
                        CompletableFuture.allOf(this)
                                .thenRun(
                                        () -> {
                                            relayThread.set(Thread.currentThread());
                                            thenApply(v -> v); // re-enters newIncompleteFuture()
                                        });
            }
            return super.complete(value);
        }
    }

    /**
     * A stage that re-enters newIncompleteFuture() on the completing thread inside the in-place
     * window must not hang that thread: the guard must not wait for a publication only that thread
     * can make. deliver() runs on its own thread with a bounded wait, so a guard that spins there
     * fails the assertion instead of hanging the test.
     */
    @Test
    @Timeout(30)
    void reentryOnTheCompletingThreadInTheWindow_doesNotHang() throws Exception {
        requireHook();
        for (int i = 0; i < 100; i++) {
            ReentrantRelayProbe g = new ReentrantRelayProbe();
            Thread completing = new Thread(() -> g.deliver("v", null), "completing-" + i);
            completing.setDaemon(true);
            g.completing = completing;
            completing.start();
            completing.join(5000);
            assertFalse(
                    completing.isAlive(), "deliver() did not return: it spins in newIncompleteFuture()");
            assertSame(
                    completing,
                    g.relayThread.get(),
                    "the relay did not run inside the in-place completion on the completing thread");
            g.relay.get(5, TimeUnit.SECONDS);
            assertEquals("v", g.join());
        }
    }

    /** A relay attached from another thread while the completion runs never hangs it either. */
    @Test
    @Timeout(30)
    void relayRacingTheCompletion_doesNotHang() throws Exception {
        requireHook();
        for (int i = 0; i < 2000; i++) {
            InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
            CompletableFuture<CompletableFuture<String>> reentrant = new CompletableFuture<>();
            Thread attacher =
                    new Thread(
                            () ->
                                    CompletableFuture.allOf(g)
                                            .thenRun(() -> reentrant.complete(g.thenApply(v -> v))));
            attacher.setDaemon(true);
            Thread completing = new Thread(() -> g.deliver("v", null));
            completing.setDaemon(true);
            attacher.start();
            completing.start();
            completing.join(5000);
            assertFalse(completing.isAlive(), "deliver() did not return");
            attacher.join(5000);
            assertEquals("v", reentrant.get(5, TimeUnit.SECONDS).get(5, TimeUnit.SECONDS));
        }
    }

    /** The default pool size matches the callback workers' default, whatever the environment. */
    @Test
    void continuationPool_matchesCallbackWorkerSizing() {
        assertEquals(2, InlineGuard.DEFAULT_CONTINUATION_THREADS);
        assertEquals(
                InlineGuard.workerThreads(System.getenv("GLIDE_CALLBACK_WORKER_THREADS")),
                InlineGuard.continuationThreads());
    }

    /**
     * GLIDE_CALLBACK_WORKER_THREADS is parsed as jni_client.rs parses it for the callback workers
     * ({@code parse::<usize>().unwrap_or(2).max(1)}), so both pools get the same size.
     */
    @Test
    void workerThreads_parsesLikeTheNativeCallbackWorkers() {
        assertEquals(2, InlineGuard.workerThreads(null));
        assertEquals(3, InlineGuard.workerThreads("3"));
        assertEquals(3, InlineGuard.workerThreads("+3"));
        assertEquals(1, InlineGuard.workerThreads("1"));
        assertEquals(1, InlineGuard.workerThreads("0"));
        assertEquals(2, InlineGuard.workerThreads(" 1 "));
        assertEquals(2, InlineGuard.workerThreads("1 "));
        assertEquals(2, InlineGuard.workerThreads(""));
        assertEquals(2, InlineGuard.workerThreads("-1"));
        assertEquals(2, InlineGuard.workerThreads("-0"));
        assertEquals(2, InlineGuard.workerThreads("two"));
        assertEquals(2, InlineGuard.workerThreads("+"));
        assertEquals(2, InlineGuard.workerThreads("\u0661")); // ARABIC-INDIC DIGIT ONE
        assertEquals(2, InlineGuard.workerThreads("\uff13")); // FULLWIDTH DIGIT THREE
    }

    /** get() with a zero or negative timeout polls: it never blocks, as on a plain future. */
    @Test
    @Timeout(10)
    void nonpositiveTimedGet_pollsWithoutBlocking() throws Exception {
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        for (long timeout : new long[] {0L, -1L}) {
            long start = System.nanoTime();
            assertThrows(TimeoutException.class, () -> g.get(timeout, TimeUnit.MILLISECONDS));
            assertTrue(System.nanoTime() - start < TimeUnit.SECONDS.toNanos(1), "get(" + timeout + ")");
        }
        assertEquals(0, g.waiters());
        g.deliver("v", null);
        waitUntilDone(g);
        assertEquals("v", g.get(0L, TimeUnit.MILLISECONDS));
        assertEquals("v", g.get(-1L, TimeUnit.MILLISECONDS));
    }

    /**
     * get(timeout, unit) matches a plain CompletableFuture for every combination of a pending or
     * completed future, an interrupted or uninterrupted caller, and a timeout of -1, 0 or 20 ms: the
     * same value or exception, and the same interrupt flag afterwards.
     */
    @Test
    @Timeout(10)
    void timedGet_handlesInterruptLikeCompletableFuture() throws Exception {
        List<String> differ = new ArrayList<>();
        int cases = 0;
        for (boolean done : new boolean[] {false, true}) {
            for (boolean interrupted : new boolean[] {false, true}) {
                for (long timeout : new long[] {-1L, 0L, 20L}) {
                    InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
                    CompletableFuture<String> plain = new CompletableFuture<>();
                    if (done) {
                        g.deliver("v", null);
                        waitUntilDone(g);
                        plain.complete("v");
                    }
                    String want = timedGetOutcome(plain, interrupted, timeout);
                    String got = timedGetOutcome(g, interrupted, timeout);
                    cases++;
                    if (!want.equals(got)) {
                        differ.add(
                                (done ? "done" : "pending")
                                        + (interrupted ? ", interrupted" : "")
                                        + ", timeout "
                                        + timeout
                                        + ": CompletableFuture "
                                        + want
                                        + ", guard "
                                        + got);
                    }
                }
            }
        }
        assertEquals(12, cases);
        assertTrue(differ.isEmpty(), differ.size() + " of 12 cases differ: " + differ);
    }

    /** Calls f.get(timeout, ms), optionally interrupted first; reports the result and the flag. */
    private static String timedGetOutcome(
            CompletableFuture<String> f, boolean interrupted, long timeout) {
        Thread.interrupted();
        if (interrupted) {
            Thread.currentThread().interrupt();
        }
        String outcome;
        try {
            outcome = "value " + f.get(timeout, TimeUnit.MILLISECONDS);
        } catch (Exception e) {
            outcome = e.getClass().getSimpleName();
        }
        return outcome + ", flag " + Thread.interrupted();
    }

    private static void waitUntilDone(CompletableFuture<?> f) throws InterruptedException {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (!f.isDone() && System.nanoTime() < deadline) {
            Thread.sleep(1);
        }
        assertTrue(f.isDone());
    }

    /** Records each value the guard hands back. */
    private static final class Undelivered {
        final AtomicInteger calls = new AtomicInteger();
        final AtomicReference<String> value = new AtomicReference<>();

        void accept(String v) {
            value.set(v);
            calls.incrementAndGet();
        }

        void awaitCalls(int n) throws InterruptedException {
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
            while (calls.get() < n && System.nanoTime() < deadline) {
                Thread.sleep(1);
            }
        }
    }

    /** A value delivered after the caller cancelled goes to the handler, once. */
    @Test
    void cancelThenDeliver_handsTheValueBackOnce() throws Exception {
        Undelivered u = new Undelivered();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>(u::accept);
        assertTrue(g.cancel(true));
        g.deliver("scope", null);
        u.awaitCalls(1);
        Thread.sleep(50);
        assertEquals(1, u.calls.get());
        assertEquals("scope", u.value.get());
        assertTrue(g.isCancelled());
    }

    /** Cancelled while the delivery is handed to the pool (a stage is attached): handed back once. */
    @Test
    void cancelWithStageAttached_handsTheValueBackOnce() throws Exception {
        Undelivered u = new Undelivered();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>(u::accept);
        CompletableFuture<String> stage = g.thenApply(v -> v);
        assertTrue(g.cancel(true));
        g.deliver("scope", null);
        u.awaitCalls(1);
        Thread.sleep(50);
        assertEquals(1, u.calls.get());
        assertEquals("scope", u.value.get());
        assertTrue(stage.isCompletedExceptionally());
    }

    /** A value delivered after the caller completed the future itself goes to the handler, once. */
    @Test
    void callerCompletesFirst_handsTheValueBackOnce() throws Exception {
        Undelivered u = new Undelivered();
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>(u::accept);
        assertTrue(g.complete("mine"));
        g.deliver("scope", null);
        u.awaitCalls(1);
        Thread.sleep(50);
        assertEquals(1, u.calls.get());
        assertEquals("scope", u.value.get());
        assertEquals("mine", g.join());
    }

    /** A value the future takes is not handed back, on the in-place path or the pool path. */
    @Test
    void normalDelivery_doesNotCallTheHandler() throws Exception {
        Undelivered u = new Undelivered();
        InlineGuard.Guarded<String> inPlace = new InlineGuard.Guarded<>(u::accept);
        inPlace.deliver("a", null);
        waitUntilDone(inPlace);
        InlineGuard.Guarded<String> handedOff = new InlineGuard.Guarded<>(u::accept);
        CompletableFuture<String> stage = handedOff.thenApply(v -> v);
        handedOff.deliver("b", null);
        assertEquals("b", stage.get(5, TimeUnit.SECONDS));
        Thread.sleep(50);
        assertEquals("a", inPlace.join());
        assertEquals(0, u.calls.get());
    }

    /** An error is never handed back, whether or not the future is already complete. */
    @Test
    void error_doesNotCallTheHandler() throws Exception {
        Undelivered u = new Undelivered();
        RuntimeException boom = new RuntimeException("boom");
        InlineGuard.Guarded<String> open = new InlineGuard.Guarded<>(u::accept);
        open.deliver(null, boom);
        waitUntilDone(open);
        InlineGuard.Guarded<String> cancelled = new InlineGuard.Guarded<>(u::accept);
        cancelled.cancel(true);
        cancelled.deliver(null, boom);
        Thread.sleep(50);
        assertTrue(open.isCompletedExceptionally());
        assertEquals(0, u.calls.get());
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
        InlineGuard.Guarded<String> g = new SlowBackstop();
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
        InlineGuard.Guarded<String> g = new SlowBackstop();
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
        InlineGuard.Guarded<String> g = new SlowBackstop();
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
