/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static org.junit.jupiter.api.Assertions.assertEquals;

import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

/**
 * Commands that one thread of one client issues without waiting for their replies are applied by
 * the server in the order they were issued, when submission order is turned on.
 *
 * <p>Each key receives an increasing sequence through RPUSH; LRANGE then shows the order in which
 * the server applied the pushes. Every push must be applied exactly once. The order of one thread's
 * commands is asserted in standalone mode when the client starts commands in submission order
 * (GLIDE_SUBMISSION_ORDER=1, set by the submissionOrderTest task) and its runtime has one worker
 * thread (the default). Otherwise the test only reports how many keys were reordered.
 *
 * <p>Commands start in order, but a command that finds its node connection's request queue full
 * waits for room, and a later command that finds room is sent first. Cluster mode reaches that
 * point under load (CI runners), so there, and with several submitting threads, the order is
 * reported, not asserted.
 */
@Timeout(120)
public class OrderingTests {

    private static final int KEYS = 32;
    private static final int KEYS_PER_THREAD = 4;
    private static final int PUSHES_PER_KEY = 500;

    /**
     * Submission order is kept only when GLIDE_SUBMISSION_ORDER=1 turns it on and the runtime has one
     * worker thread.
     */
    private static final boolean ORDER_EXPECTED =
            "1".equals(System.getenv().getOrDefault("GLIDE_TOKIO_WORKER_THREADS", "1").trim())
                    && "1".equals(System.getenv("GLIDE_SUBMISSION_ORDER"));

    /** Room for every push of every thread to be in flight at once. */
    private static final int INFLIGHT = KEYS * PUSHES_PER_KEY;

    @ParameterizedTest
    @ValueSource(booleans = {true, false})
    @SneakyThrows
    public void commands_from_one_thread_apply_in_issue_order(boolean clusterMode) {
        try (BaseClient client = createClient(clusterMode)) {
            String[] keys = newKeys("one-thread");
            List<CompletableFuture<Long>> pending = new ArrayList<>(KEYS * PUSHES_PER_KEY);
            for (int i = 0; i < PUSHES_PER_KEY; i++) {
                for (String key : keys) {
                    pending.add(client.rpush(key, new String[] {Integer.toString(i)}));
                }
            }
            CompletableFuture.allOf(pending.toArray(new CompletableFuture[0])).get();
            report("one-thread", clusterMode, client, keys, ORDER_EXPECTED && !clusterMode);
        }
    }

    @ParameterizedTest
    @ValueSource(booleans = {true, false})
    @SneakyThrows
    public void commands_from_many_threads_are_each_applied_once(boolean clusterMode) {
        int threads = 8;
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        try (BaseClient client = createClient(clusterMode)) {
            CountDownLatch start = new CountDownLatch(1);
            List<Future<String[]>> results = new ArrayList<>();
            for (int t = 0; t < threads; t++) {
                String[] keys = Arrays.copyOf(newKeys("thread-" + t), KEYS_PER_THREAD);
                results.add(
                        pool.submit(
                                () -> {
                                    start.await();
                                    List<CompletableFuture<Long>> pending = new ArrayList<>();
                                    for (int i = 0; i < PUSHES_PER_KEY; i++) {
                                        for (String key : keys) {
                                            pending.add(client.rpush(key, new String[] {Integer.toString(i)}));
                                        }
                                    }
                                    CompletableFuture.allOf(pending.toArray(new CompletableFuture[0])).get();
                                    return keys;
                                }));
            }
            start.countDown();
            List<String> all = new ArrayList<>();
            for (Future<String[]> result : results) {
                all.addAll(Arrays.asList(result.get()));
            }
            report("threads-" + threads, clusterMode, client, all.toArray(new String[0]), false);
        } finally {
            pool.shutdownNow();
        }
    }

    private static String[] newKeys(String prefix) {
        String run = UUID.randomUUID().toString();
        String[] keys = new String[KEYS];
        for (int k = 0; k < KEYS; k++) {
            keys[k] = "ordering-" + prefix + "-" + run + "-" + k;
        }
        return keys;
    }

    @SneakyThrows
    private static void report(
            String mode, boolean clusterMode, BaseClient client, String[] keys, boolean assertOrder) {
        int outOfOrder = 0;
        long descents = 0;
        for (String key : keys) {
            String[] applied = client.lrange(key, 0, -1).get();
            assertEquals(PUSHES_PER_KEY, applied.length, key);
            int[] seen = new int[PUSHES_PER_KEY];
            int keyDescents = 0;
            for (int i = 0; i < PUSHES_PER_KEY; i++) {
                int v = Integer.parseInt(applied[i]);
                seen[v]++;
                if (i > 0 && v < Integer.parseInt(applied[i - 1])) {
                    keyDescents++;
                }
            }
            for (int c : seen) {
                assertEquals(1, c, key + ": every push applied exactly once");
            }
            if (keyDescents > 0) {
                outOfOrder++;
                descents += keyDescents;
            }
        }
        System.out.println(
                "ORDERING mode="
                        + mode
                        + " cluster="
                        + clusterMode
                        + " keys_out_of_order="
                        + outOfOrder
                        + "/"
                        + keys.length
                        + " descents="
                        + descents);
        if (assertOrder) {
            assertEquals(0, outOfOrder, mode + ": keys whose pushes were applied out of issue order");
        }
    }

    @SneakyThrows
    private static BaseClient createClient(boolean clusterMode) {
        return clusterMode
                ? GlideClusterClient.createClient(
                                commonClusterClientConfig()
                                        .inflightRequestsLimit(INFLIGHT)
                                        .requestTimeout(10000)
                                        .build())
                        .get()
                : GlideClient.createClient(
                                commonClientConfig().inflightRequestsLimit(INFLIGHT).requestTimeout(10000).build())
                        .get();
    }
}
