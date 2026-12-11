/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import glide.api.models.commands.scan.ClusterScanCursor;
import glide.api.models.commands.scan.ScanOptions;
import glide.api.models.scope.IsolatedScope;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Function;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

/**
 * A slow stage that a caller attaches to one response must not hold up the other requests of the
 * same client, and must not run on a runtime worker thread. Holds with GLIDE_JNI_INLINE_CALLBACKS
 * off (default: callbacks complete on the callback threads) and on (responses complete on the
 * runtime worker, guarded so that attached stages run elsewhere); the suite is run once with each.
 */
@Timeout(60) // seconds
public class InlineGuardTests {

    private static final int OTHERS = 200;
    private static final long STAGE_SLEEP_MS = 1500;
    private static final long REQUEST_TIMEOUT_MS = 1000;

    @ParameterizedTest
    @ValueSource(booleans = {true, false})
    @SneakyThrows
    public void slow_stage_does_not_delay_other_requests(boolean clusterMode) {
        BaseClient client =
                clusterMode
                        ? GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout((int) REQUEST_TIMEOUT_MS).build())
                                .get()
                        : GlideClient.createClient(
                                        commonClientConfig().requestTimeout((int) REQUEST_TIMEOUT_MS).build())
                                .get();
        ExecutorService attacher = Executors.newSingleThreadExecutor();
        try {
            String key = "inline-guard-" + UUID.randomUUID();
            assertEquals("OK", client.set(key, "value").get());

            // Attach the stage from another thread: if the response is already complete, the stage
            // runs on that thread, never on the test thread that issues the other requests.
            CountDownLatch stageStarted = new CountDownLatch(1);
            AtomicReference<Thread> stageThread = new AtomicReference<>();
            AtomicReference<Thread> attacherThread = new AtomicReference<>();
            AtomicBoolean stageFinished = new AtomicBoolean();
            CompletableFuture<CompletableFuture<String>> slowRef = new CompletableFuture<>();
            attacher.execute(
                    () -> {
                        attacherThread.set(Thread.currentThread());
                        slowRef.complete(
                                client
                                        .get(key)
                                        .thenApply(
                                                v -> {
                                                    stageThread.set(Thread.currentThread());
                                                    stageStarted.countDown();
                                                    sleepUninterruptibly(STAGE_SLEEP_MS);
                                                    stageFinished.set(true);
                                                    return v;
                                                }));
                    });
            assertTrue(stageStarted.await(5, TimeUnit.SECONDS), "the slow stage did not start");

            long start = System.nanoTime();
            List<CompletableFuture<String>> others = new ArrayList<>(OTHERS);
            for (int i = 0; i < OTHERS; i++) {
                others.add(client.get(key));
            }
            for (CompletableFuture<String> f : others) {
                assertEquals("value", f.get(REQUEST_TIMEOUT_MS, TimeUnit.MILLISECONDS));
            }
            long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - start);
            assertFalse(stageFinished.get(), "the other requests waited for the slow stage");
            assertTrue(
                    elapsedMs < REQUEST_TIMEOUT_MS,
                    OTHERS + " requests took " + elapsedMs + " ms while a stage slept");
            assertGuardedStageThread(stageThread.get(), attacherThread.get(), "slow");
            // If the response was complete before the stage was attached, the stage ran on the
            // attaching thread and slowRef completes only after it; either way the stage finishes.
            assertEquals("value", slowRef.get(5, TimeUnit.SECONDS).get(5, TimeUnit.SECONDS));
            assertEquals(1L, client.del(new String[] {key}).get());
        } finally {
            attacher.shutdownNow();
            client.close();
        }
    }

    /**
     * A stage attached to a cluster scan must never run on a runtime worker thread. Cluster scan
     * returns a future that is completed from the runtime worker when the switch is on; before the
     * guard was applied to this path the stage ran on that worker. Holds with the switch off and on.
     */
    @Test
    @SneakyThrows
    public void stage_on_cluster_scan_not_on_worker() {
        try (GlideClusterClient client =
                GlideClusterClient.createClient(commonClusterClientConfig().requestTimeout(5000).build())
                        .get()) {
            AtomicReference<Thread> stageThread = new AtomicReference<>();
            // Built before the requests: linking a lambda at its first use can take longer than the
            // reply, and a stage attached after the reply runs on the attaching thread, guard or not.
            Function<Object[], Object[]> stage =
                    result -> {
                        stageThread.set(Thread.currentThread());
                        return result;
                    };
            ScanOptions options = ScanOptions.builder().count(10L).build();
            for (int i = 0; i < 5; i++) {
                stageThread.set(null);
                client
                        .scan(ClusterScanCursor.initialCursor(), options)
                        .thenApply(stage)
                        .get(10, TimeUnit.SECONDS);
                assertGuardedStageThread(stageThread.get(), Thread.currentThread(), "scan");
            }
        }
    }

    /**
     * A stage attached to a scoped-connection command must never run on a runtime worker thread. A
     * scope command's future is completed from the runtime worker when the switch is on; before the
     * guard was applied to this path the stage ran on that worker. Holds with the switch off and on.
     */
    @Test
    @SneakyThrows
    public void stage_on_scope_command_not_on_worker() {
        try (GlideClient client =
                        GlideClient.createClient(commonClientConfig().requestTimeout(5000).build()).get();
                IsolatedScope scope =
                        client.scopedConnection(Duration.ofSeconds(10)).get(10, TimeUnit.SECONDS)) {
            AtomicReference<Thread> stageThread = new AtomicReference<>();
            Function<String, String> stage =
                    result -> {
                        stageThread.set(Thread.currentThread());
                        return result;
                    };
            // BLPOP on a missing key with a 0.2 s timeout: the reply comes well after the stage is
            // attached, so the stage cannot run on this thread by attaching late.
            scope
                    .executeCommand("BLPOP", "inline-guard-" + UUID.randomUUID(), "0.2")
                    .thenApply(stage)
                    .get(10, TimeUnit.SECONDS);
            assertGuardedStageThread(stageThread.get(), Thread.currentThread(), "scope");
        }
    }

    /**
     * With GLIDE_JNI_INLINE_CALLBACKS=1 a stage on a guarded future runs on the guard's hand-off pool
     * (it was attached before the response) or on the attaching thread (attached after). Without the
     * guard it would run on the runtime worker, which Java sees as an unnamed attached thread, so the
     * thread name alone cannot tell the worker apart; this identity check can. With the switch off no
     * future is completed on the runtime worker, so there is nothing to tell apart.
     */
    private static void assertGuardedStageThread(Thread stage, Thread attacher, String what) {
        assertNotNull(stage, "the " + what + " stage did not run");
        if ("1".equals(System.getenv("GLIDE_JNI_INLINE_CALLBACKS"))) {
            assertTrue(
                    stage == attacher || stage.getName().startsWith("glide-continuation-"),
                    "the " + what + " stage ran on " + stage.getName() + ", not on the hand-off pool");
        }
    }

    private static void sleepUninterruptibly(long ms) {
        long end = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(ms);
        boolean interrupted = false;
        for (long left = ms; left > 0; left = TimeUnit.NANOSECONDS.toMillis(end - System.nanoTime())) {
            try {
                Thread.sleep(left);
            } catch (InterruptedException e) {
                interrupted = true;
            }
        }
        if (interrupted) {
            Thread.currentThread().interrupt();
        }
    }
}
