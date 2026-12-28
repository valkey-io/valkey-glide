/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.Mockito.mockStatic;

import glide.api.GlideClient;
import glide.api.models.configuration.GlideClientConfiguration;
import java.util.concurrent.CompletableFuture;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.function.Executable;
import org.mockito.MockedStatic;
import redis.clients.jedis.exceptions.JedisException;

/**
 * An interrupt while the standalone GLIDE client is being created is wrapped in an unchecked
 * exception. The thread's interrupt flag must still be set afterwards, so callers can see it.
 */
public class ClientCreationInterruptTest {

    @AfterEach
    void clearInterrupt() {
        Thread.interrupted();
    }

    @Test
    public void jedisConnectKeepsInterruptFlag() {
        assertInterruptKept(() -> new Jedis("localhost", 6379).connect());
    }

    @Test
    public void jedisPooledKeepsInterruptFlag() {
        assertInterruptKept(() -> new JedisPooled("localhost", 6379));
    }

    @Test
    public void connectionProviderConstructorKeepsInterruptFlag() {
        ConnectionProvider provider =
                new ConnectionProvider() {
                    @Override
                    public Connection getConnection() {
                        return new Connection(new HostAndPort("localhost", 6379));
                    }

                    @Override
                    public JedisClientConfig getClientConfig() {
                        return DefaultJedisClientConfig.builder().build();
                    }

                    @Override
                    public void close() {}
                };
        assertInterruptKept(() -> new UnifiedJedis(provider));
    }

    @Test
    public void poolFactoryKeepsInterruptFlag() {
        GlideJedisFactory factory =
                new GlideJedisFactory("localhost", 6379, DefaultJedisClientConfig.builder().build());
        assertInterruptKept(factory::makeObject);
    }

    private static void assertInterruptKept(Executable create) {
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(new CompletableFuture<GlideClient>());

            Thread.currentThread().interrupt();
            JedisException e = assertThrows(JedisException.class, create);

            assertInstanceOf(InterruptedException.class, e.getCause());
            assertTrue(Thread.currentThread().isInterrupted());
        }
    }
}
