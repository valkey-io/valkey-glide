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
            AtomicReference<String> stageThread = new AtomicReference<>();
            AtomicBoolean stageFinished = new AtomicBoolean();
            CompletableFuture<CompletableFuture<String>> slowRef = new CompletableFuture<>();
            attacher.execute(
                    () ->
                            slowRef.complete(
                                    client
                                            .get(key)
                                            .thenApply(
                                                    v -> {
                                                        stageThread.set(Thread.currentThread().getName());
                                                        stageStarted.countDown();
                                                        sleepUninterruptibly(STAGE_SLEEP_MS);
                                                        stageFinished.set(true);
                                                        return v;
                                                    })));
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
            assertFalse(
                    stageThread.get().startsWith("glide-worker"),
                    "the stage ran on the runtime worker " + stageThread.get());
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
        GlideClusterClient client =
                GlideClusterClient.createClient(commonClusterClientConfig().requestTimeout(5000).build())
                        .get();
        try {
            AtomicReference<String> stageThread = new AtomicReference<>();
            client
                    .scan(ClusterScanCursor.initialCursor(), ScanOptions.builder().count(10L).build())
                    .thenApply(
                            result -> {
                                stageThread.set(Thread.currentThread().getName());
                                return result;
                            })
                    .get(10, TimeUnit.SECONDS);
            assertNotNull(stageThread.get(), "the scan stage did not run");
            assertFalse(
                    stageThread.get().startsWith("glide-worker"),
                    "the scan stage ran on the runtime worker " + stageThread.get());
        } finally {
            client.close();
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
        GlideClient client =
                GlideClient.createClient(commonClientConfig().requestTimeout(5000).build()).get();
        IsolatedScope scope = client.scopedConnection(Duration.ofSeconds(10)).get(10, TimeUnit.SECONDS);
        try {
            AtomicReference<String> stageThread = new AtomicReference<>();
            scope
                    .executeCommand("PING")
                    .thenApply(
                            result -> {
                                stageThread.set(Thread.currentThread().getName());
                                return result;
                            })
                    .get(10, TimeUnit.SECONDS);
            assertNotNull(stageThread.get(), "the scope stage did not run");
            assertFalse(
                    stageThread.get().startsWith("glide-worker"),
                    "the scope stage ran on the runtime worker " + stageThread.get());
        } finally {
            scope.close();
            client.close();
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
