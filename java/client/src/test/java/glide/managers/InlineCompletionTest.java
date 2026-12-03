/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.managers;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

public class InlineCompletionTest {

    /** Runs the action on a thread named like a native runtime worker and waits for it. */
    private static void onWorker(Runnable action) throws InterruptedException {
        Thread t = new Thread(action, "glide-worker");
        t.start();
        t.join(5000);
        assertFalse(t.isAlive());
    }

    @Test
    void noDependents_completesInPlace() throws Exception {
        CompletableFuture<String> f = new CompletableFuture<>();
        AtomicReference<Boolean> doneRightAfter = new AtomicReference<>();
        onWorker(
                () -> {
                    InlineCompletion.complete(f, "v");
                    doneRightAfter.set(f.isDone());
                });
        assertTrue(doneRightAfter.get());
        assertEquals("v", f.get());
    }

    @Test
    void attachedStage_runsOffTheWorker() throws Exception {
        CompletableFuture<String> f = new CompletableFuture<>();
        AtomicReference<String> ranOn = new AtomicReference<>();
        CompletableFuture<String> stage =
                f.thenApply(
                        v -> {
                            ranOn.set(Thread.currentThread().getName());
                            return v;
                        });
        onWorker(() -> InlineCompletion.complete(f, "v"));
        assertEquals("v", stage.get(5, TimeUnit.SECONDS));
        assertTrue(ranOn.get().startsWith("glide-continuation-"), ranOn.get());
    }

    @Test
    void blockingStage_doesNotHoldTheWorker() throws Exception {
        CompletableFuture<String> slow = new CompletableFuture<>();
        CountDownLatch release = new CountDownLatch(1);
        CompletableFuture<String> stage =
                slow.thenApply(
                        v -> {
                            try {
                                release.await(10, TimeUnit.SECONDS);
                            } catch (InterruptedException e) {
                                Thread.currentThread().interrupt();
                            }
                            return v;
                        });
        CompletableFuture<String> next = new CompletableFuture<>();
        // The "worker" completes the blocked request, then the next one; it must not wait for the
        // first request's continuation.
        onWorker(
                () -> {
                    InlineCompletion.complete(slow, "a");
                    InlineCompletion.complete(next, "b");
                });
        assertEquals("b", next.getNow(null));
        assertFalse(stage.isDone());
        release.countDown();
        assertEquals("a", stage.get(5, TimeUnit.SECONDS));
    }

    @Test
    void blockedWaiter_isHandedOff() throws Exception {
        CompletableFuture<String> f = new CompletableFuture<>();
        Thread waiter = new Thread(() -> f.join(), "waiter");
        waiter.start();
        for (int i = 0; i < 500 && f.getNumberOfDependents() == 0; i++) Thread.sleep(2);
        AtomicReference<Boolean> handOff = new AtomicReference<>();
        onWorker(() -> handOff.set(InlineCompletion.mustHandOff(f)));
        assertTrue(handOff.get());
        onWorker(() -> InlineCompletion.complete(f, "v"));
        waiter.join(5000);
        assertFalse(waiter.isAlive());
    }

    @Test
    void otherThreads_completeInPlace() {
        CompletableFuture<String> f = new CompletableFuture<>();
        f.thenApply(v -> v);
        assertFalse(InlineCompletion.mustHandOff(f));
        InlineCompletion.complete(f, "v");
        assertTrue(f.isDone());
    }
}
