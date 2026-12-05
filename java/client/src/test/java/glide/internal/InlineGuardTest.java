/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

public class InlineGuardTest {

    @BeforeEach
    void requireHook() {
        assumeTrue(InlineGuard.HOOK, "newIncompleteFuture() hook needs Java 9+");
    }

    @Test
    void noDependent_completesInPlace() {
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        g.deliver("v", null);
        assertTrue(g.isDone());
        assertEquals("v", g.join());
    }

    @Test
    void attachedStage_neverRunsOnTheCompletingThread() throws Exception {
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
        while ((g.waiters() == 0 || g.getNumberOfDependents() == 0) && System.nanoTime() < deadline) {
            Thread.sleep(1);
        }
        assertEquals(1, g.waiters());
        g.deliver("v", null);
        assertTrue(g.isDone(), "a future with only a blocked waiter is completed in place");
        waiter.join(5000);
        assertEquals("v", got.get());
        assertEquals(0, g.waiters());
    }

    @Test
    void error_isDeliveredToTheStage() {
        InlineGuard.Guarded<String> g = new InlineGuard.Guarded<>();
        CompletableFuture<String> stage = g.thenApply(v -> v);
        RuntimeException boom = new RuntimeException("boom");
        g.deliver(null, boom);
        ExecutionException e =
                assertThrows(ExecutionException.class, () -> stage.get(5, TimeUnit.SECONDS));
        assertSame(boom, e.getCause());
        assertInstanceOf(RuntimeException.class, e.getCause());
    }
}
