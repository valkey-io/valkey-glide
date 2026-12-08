/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.standalone;

import static glide.TestUtilities.isWindows;
import static glide.api.BaseClient.OK;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;

import glide.api.GlideClient;
import glide.api.MonitorClient;
import glide.api.models.configuration.GlideClientConfiguration;
import glide.api.models.configuration.NodeAddress;
import glide.api.models.pool.ClientPool;
import glide.api.models.pool.ClientPoolConfig;
import glide.api.models.pool.PooledGlideClient;
import glide.api.models.scope.IsolatedScope;
import glide.cluster.ValkeyCluster;
import java.time.Duration;
import java.util.Arrays;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import lombok.SneakyThrows;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/** The server listens only on a Unix domain socket ({@code --port 0}). */
@Timeout(60)
public class UnixSocketTests {

    private static ValkeyCluster server;
    private static String socketPath;

    @BeforeAll
    @SneakyThrows
    public static void startServer() {
        assumeTrue(!isWindows(), "Unix domain sockets are not supported on Windows");
        server =
                new ValkeyCluster(
                        /* tls */ false,
                        /* clusterMode */ false,
                        /* shardCount */ 1,
                        /* replicaCount */ 0,
                        /* loadModule */ null,
                        /* addresses */ null,
                        /* tlsAuthClients */ false,
                        /* unixSocket */ true);
        socketPath = server.getNodesAddr().get(0).getUnixSocketPath();
    }

    @AfterAll
    @SneakyThrows
    public static void stopServer() {
        if (server != null) {
            server.close();
        }
    }

    private GlideClientConfiguration.GlideClientConfigurationBuilder<?, ?> socketConfig() {
        return GlideClientConfiguration.builder()
                .address(NodeAddress.builder().unixSocketPath(socketPath).build())
                .requestTimeout(2000);
    }

    /** Asserts that the server flags the client's connection as a Unix socket client (`U`). */
    @SneakyThrows
    private static String assertUsesUnixSocket(GlideClient client) {
        String info = client.customCommand(new String[] {"CLIENT", "INFO"}).get().toString();
        String flags =
                Arrays.stream(info.split("\\s+"))
                        .filter(field -> field.startsWith("flags="))
                        .findFirst()
                        .orElseThrow(() -> new AssertionError("no flags in CLIENT INFO: " + info));
        assertTrue(flags.substring("flags=".length()).contains("U"), info);
        return info;
    }

    @Test
    @SneakyThrows
    public void connectOverUnixSocket() {
        try (GlideClient client =
                GlideClient.createClient(socketConfig().databaseId(2).build()).get()) {
            assertEquals(OK, client.set("uds-key", "uds-value").get());
            assertEquals("uds-value", client.get("uds-key").get());
            String info = assertUsesUnixSocket(client);
            assertTrue(info.contains(" db=2 "), info);
        }
    }

    @Test
    @SneakyThrows
    public void monitorOverUnixSocket() {
        CountDownLatch seen = new CountDownLatch(1);
        String expectedAddr = "unix:" + socketPath;
        try (MonitorClient monitor =
                        MonitorClient.create(
                                socketConfig().build(),
                                msg -> {
                                    if ("SET".equalsIgnoreCase(msg.getCommand())
                                            && expectedAddr.equals(msg.getClientAddr())) {
                                        seen.countDown();
                                    }
                                });
                GlideClient client = GlideClient.createClient(socketConfig().build()).get()) {
            client.set("uds-monitor-key", "value").get();
            assertTrue(seen.await(15, TimeUnit.SECONDS), "SET over the socket not seen by MONITOR");
        }
    }

    @Test
    @SneakyThrows
    public void clientPoolOverUnixSocket() {
        try (ClientPool pool =
                        ClientPool.create(
                                ClientPoolConfig.builder()
                                        .maxSize(1)
                                        .minIdle(1)
                                        .acquireTimeout(Duration.ofSeconds(10))
                                        .clientConfig(socketConfig().build())
                                        .build());
                PooledGlideClient pooled = pool.acquire().get(10, TimeUnit.SECONDS)) {
            assertEquals(OK, pooled.set("uds-pool-key", "pooled").get());
            assertUsesUnixSocket(pooled.unwrap());
        }
    }

    @Test
    @SneakyThrows
    public void scopedConnectionOverUnixSocket() {
        try (GlideClient client = GlideClient.createClient(socketConfig().build()).get()) {
            try (IsolatedScope scope =
                    client.scopedConnection(Duration.ofSeconds(10)).get(10, TimeUnit.SECONDS)) {
                scope.set("uds-scope-key", "scoped").get(5, TimeUnit.SECONDS);
                assertEquals("scoped", scope.get("uds-scope-key").get(5, TimeUnit.SECONDS));
            }
            assertEquals("scoped", client.get("uds-scope-key").get());
        }
    }
}
