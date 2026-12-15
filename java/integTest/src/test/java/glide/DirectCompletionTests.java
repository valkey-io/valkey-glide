/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static glide.api.BaseClient.OK;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_NODES;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_PRIMARIES;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.util.concurrent.ExecutionException;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

/** Commands on clients with direct completion turned on, standalone and cluster. */
@Timeout(60)
public class DirectCompletionTests {

    @SneakyThrows
    private static BaseClient directClient(boolean cluster, int requestTimeoutMs) {
        if (cluster) {
            return GlideClusterClient.createClient(
                            commonClusterClientConfig()
                                    .directCompletion(true)
                                    .requestTimeout(requestTimeoutMs)
                                    .build())
                    .get();
        }
        return GlideClient.createClient(
                        commonClientConfig().directCompletion(true).requestTimeout(requestTimeoutMs).build())
                .get();
    }

    @SneakyThrows
    private static void onEveryNode(BaseClient client, String[] args, boolean primariesOnly) {
        if (client instanceof GlideClusterClient) {
            ((GlideClusterClient) client)
                    .customCommand(args, primariesOnly ? ALL_PRIMARIES : ALL_NODES)
                    .get();
        } else {
            ((GlideClient) client).customCommand(args).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    public void commands_keep_their_results(boolean cluster) {
        try (BaseClient client = directClient(cluster, 2000)) {
            String[] keys = {"{dc1}java-direct", "{dc2}java-direct", "{dc3}java-direct"};
            for (int i = 0; i < keys.length; i++) {
                assertEquals(OK, client.set(keys[i], "v" + i).get());
            }
            assertEquals("v1", client.get(keys[1]).get());
            // Cross-slot in cluster mode: one part per slot, answered in key order.
            assertArrayEquals(
                    new String[] {"v0", "v1", "v2", null},
                    client.mget(new String[] {keys[0], keys[1], keys[2], "{dc4}java-direct-missing"}).get());
            assertEquals(3L, client.del(keys).get());
            // A server error reply is the command's error, and the connection stays usable.
            client.lpush("{dc1}java-direct-list", new String[] {"x"}).get();
            ExecutionException e =
                    assertThrows(ExecutionException.class, () -> client.get("{dc1}java-direct-list").get());
            assertInstanceOf(RequestException.class, e.getCause());
            assertTrue(e.getCause().getMessage().contains("WRONGTYPE"), e.getCause().getMessage());
            assertEquals(1L, client.del(new String[] {"{dc1}java-direct-list"}).get());
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    public void request_timeout_bounds_a_stalled_command(boolean cluster) {
        try (BaseClient client = directClient(cluster, 200)) {
            assertEquals(OK, client.set("{dc1}java-direct-timeout", "v").get());
            onEveryNode(client, new String[] {"CLIENT", "PAUSE", "1500", "ALL"}, true);
            long start = System.nanoTime();
            ExecutionException e =
                    assertThrows(
                            ExecutionException.class, () -> client.get("{dc1}java-direct-timeout").get());
            long elapsedMs = (System.nanoTime() - start) / 1_000_000;
            assertInstanceOf(TimeoutException.class, e.getCause());
            assertTrue(elapsedMs < 1000, "not bounded by the request timeout: " + elapsedMs + " ms");
            Thread.sleep(1600);
            assertEquals("v", client.get("{dc1}java-direct-timeout").get());
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    public void client_recovers_after_its_connections_are_closed(boolean cluster) {
        try (BaseClient client = directClient(cluster, 2000);
                BaseClient killer = directClient(cluster, 2000)) {
            assertEquals(OK, client.set("{dc1}java-direct-closed", "v").get());
            // Close every other connection on the server side (the killer's own is skipped).
            onEveryNode(
                    killer, new String[] {"CLIENT", "KILL", "TYPE", "normal", "SKIPME", "yes"}, false);
            // Commands in flight at the close may fail; the client then recovers.
            boolean recovered = false;
            long deadline = System.currentTimeMillis() + 10_000;
            while (!recovered && System.currentTimeMillis() < deadline) {
                try {
                    String[] values =
                            client
                                    .mget(new String[] {"{dc1}java-direct-closed", "{dc2}java-direct-closed"})
                                    .get();
                    recovered = "v".equals(values[0]) && values[1] == null;
                } catch (ExecutionException ignored) {
                    Thread.sleep(20);
                }
            }
            assertTrue(recovered, "the client did not recover after its connections were closed");
            assertEquals("v", client.get("{dc1}java-direct-closed").get());
        }
    }
}
