/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;

import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

/**
 * A caller continuation that blocks must not stall other requests of the same client. With inline
 * completion (GLIDE_JNI_INLINE_CALLBACKS=1) responses are completed on the tokio worker, which
 * (default 1 worker) serves every connection; a continuation run there for longer than the request
 * timeout would make the other requests time out.
 */
@Timeout(60)
public class InlineCompletionTests {

    @ParameterizedTest
    @ValueSource(booleans = {true, false})
    @SneakyThrows
    public void blocking_continuation_does_not_stall_other_requests(boolean clusterMode) {
        BaseClient client =
                clusterMode
                        ? GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(1000).build())
                                .get()
                        : GlideClient.createClient(commonClientConfig().requestTimeout(1000).build()).get();
        try {
            String key = "inline-" + UUID.randomUUID();
            assertEquals("OK", client.set(key, "v").get());

            AtomicReference<String> continuationThread = new AtomicReference<>();
            // BLPOP on an empty list answers (nil) after 200 ms, so the stage below is attached
            // before the response arrives and runs on whichever thread completes the request.
            String emptyList = "{" + key + "}-empty";
            CompletableFuture<String[]> blocked =
                    client
                            .blpop(new String[] {emptyList}, 0.2)
                            .thenApply(
                                    v -> {
                                        continuationThread.set(Thread.currentThread().getName());
                                        try {
                                            Thread.sleep(1500); // longer than the request timeout
                                        } catch (InterruptedException e) {
                                            Thread.currentThread().interrupt();
                                        }
                                        return v;
                                    });

            // While the continuation sleeps, 200 more requests on the same client must complete
            // within their 1000 ms timeout.
            Thread.sleep(400);
            long t0 = System.nanoTime();
            List<CompletableFuture<String>> others = new ArrayList<>();
            for (int i = 0; i < 200; i++) others.add(client.get(key));
            for (CompletableFuture<String> f : others)
                assertEquals("v", f.get(1000, TimeUnit.MILLISECONDS));
            long ms = (System.nanoTime() - t0) / 1_000_000;
            assertFalse(
                    blocked.isDone(), "continuation should still be sleeping, others took " + ms + " ms");

            assertEquals(null, blocked.get(5, TimeUnit.SECONDS));
            String ran = continuationThread.get();
            assertFalse(ran.startsWith("glide-worker"), "continuation ran on " + ran);
            assertFalse(
                    ran.equals(Thread.currentThread().getName()), "continuation ran on the test thread");
        } finally {
            client.close();
        }
    }
}
