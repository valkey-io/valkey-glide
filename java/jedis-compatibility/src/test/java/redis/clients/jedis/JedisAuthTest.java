/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import glide.api.GlideClient;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.util.ArrayDeque;
import java.util.Arrays;
import java.util.Deque;
import java.util.concurrent.CompletableFuture;
import org.apache.commons.pool2.PooledObject;
import org.apache.commons.pool2.impl.DefaultPooledObject;
import org.apache.commons.pool2.impl.GenericObjectPoolConfig;
import org.junit.jupiter.api.Test;
import redis.clients.jedis.exceptions.JedisException;

/** Verifies that {@link Jedis#auth} sends AUTH to the server and reports its reply. */
class JedisAuthTest {

    private static final JedisClientConfig CONFIG = DefaultJedisClientConfig.builder().build();

    @Test
    void auth_with_password_sends_auth() {
        GlideClient client = mock(GlideClient.class);
        when(client.customCommand(new String[] {"AUTH", "pw"}))
                .thenReturn(CompletableFuture.completedFuture("OK"));

        assertEquals("OK", new Jedis(client, CONFIG).auth("pw"));
        verify(client).customCommand(new String[] {"AUTH", "pw"});
    }

    @Test
    void auth_with_user_and_password_sends_auth() {
        GlideClient client = mock(GlideClient.class);
        when(client.customCommand(new String[] {"AUTH", "reader", "pw"}))
                .thenReturn(CompletableFuture.completedFuture("OK"));

        assertEquals("OK", new Jedis(client, CONFIG).auth("reader", "pw"));
        verify(client).customCommand(new String[] {"AUTH", "reader", "pw"});
    }

    @Test
    void auth_with_wrong_password_throws() {
        GlideClient client = mock(GlideClient.class);
        RequestException rejected = new RequestException("WRONGPASS invalid username-password");
        CompletableFuture<Object> wrongPass = new CompletableFuture<>();
        wrongPass.completeExceptionally(rejected);
        when(client.customCommand(new String[] {"AUTH", "reader", "bad"})).thenReturn(wrongPass);

        Jedis jedis = new Jedis(client, CONFIG);
        JedisException e = assertThrows(JedisException.class, () -> jedis.auth("reader", "bad"));
        assertSame(rejected, e.getCause());
        // A rejected AUTH leaves the pooled connection usable.
        assertFalse(jedis.isBroken());
    }

    @Test
    void pool_destroys_connection_after_successful_auth() throws Exception {
        assertAuthDestroysConnection(CompletableFuture.completedFuture("OK"));
    }

    @Test
    void pool_destroys_connection_when_auth_times_out() throws Exception {
        CompletableFuture<Object> timedOut = new CompletableFuture<>();
        timedOut.completeExceptionally(new TimeoutException("Request timed out"));
        assertAuthDestroysConnection(timedOut);
    }

    /** An AUTH the server did not reject may have changed the user, so the pool must not reuse it. */
    private static void assertAuthDestroysConnection(CompletableFuture<Object> reply)
            throws Exception {
        GlideClient authedClient = mock(GlideClient.class);
        when(authedClient.customCommand(new String[] {"AUTH", "admin", "pw"})).thenReturn(reply);
        GlideClient freshClient = mock(GlideClient.class);
        try (JedisPool pool =
                new JedisPool(singleConnection(), new MockClientFactory(authedClient, freshClient))) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                try {
                    jedis.auth("admin", "pw");
                } catch (JedisException e) {
                    // The timeout case; the connection is checked below.
                }
            }
            try (Jedis jedis = pool.getResource()) {
                assertNotSame(
                        first, jedis, "a connection that may have changed user must not be lent again");
            }
            assertEquals(2, pool.getCreatedCount());
            assertEquals(1, pool.getDestroyedCount());
        }
        verify(authedClient).close();
    }

    private static GenericObjectPoolConfig<Jedis> singleConnection() {
        GenericObjectPoolConfig<Jedis> poolConfig = new GenericObjectPoolConfig<>();
        poolConfig.setMaxTotal(1);
        poolConfig.setJmxEnabled(false);
        return poolConfig;
    }

    /** Pool factory that wraps the given GLIDE client mocks, in order, instead of connecting. */
    private static final class MockClientFactory extends GlideJedisFactory {
        private final Deque<GlideClient> clients;

        MockClientFactory(GlideClient... clients) {
            super("localhost", 6379, CONFIG);
            this.clients = new ArrayDeque<>(Arrays.asList(clients));
        }

        @Override
        public PooledObject<Jedis> makeObject() {
            return new DefaultPooledObject<>(createJedis(clients.removeFirst(), getClientConfig()));
        }
    }
}
