/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.mockito.ArgumentMatchers.anyLong;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.never;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import glide.api.GlideClient;
import glide.api.models.exceptions.ConnectionException;
import glide.api.models.exceptions.GlideException;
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

/**
 * Verifies that every connection borrowed from the Jedis 5.x {@link JedisPool} starts on the pool's
 * configured database, following upstream Jedis {@code JedisFactory.activateObject}, that a
 * connection whose SELECT or AUTH outcome is unknown is destroyed instead of lent again, that a
 * successful AUTH is undone when the connection is returned, and that a destroyed connection closes
 * its GLIDE client exactly once. The GLIDE client is mocked, so no server is needed.
 */
class JedisPoolDatabaseRestoreTest {

    private static final int CONFIGURED_DATABASE = 9;
    private static final int OTHER_DATABASE = 15;

    private static final JedisClientConfig CONFIG =
            DefaultJedisClientConfig.builder().database(CONFIGURED_DATABASE).build();

    private static final JedisClientConfig LOGIN_CONFIG =
            DefaultJedisClientConfig.builder().user("pooluser").password("poolpw").build();

    @Test
    void activateObject_selects_configured_database_when_database_differs() throws Exception {
        GlideClient client = clientAcceptingSelect();
        Jedis jedis = new Jedis(client, CONFIG);
        jedis.select(OTHER_DATABASE);

        newFactory().activateObject(new DefaultPooledObject<>(jedis));

        verify(client).select((long) CONFIGURED_DATABASE);
        assertEquals(CONFIGURED_DATABASE, jedis.getDB());
    }

    @Test
    void activateObject_skips_select_when_database_matches() throws Exception {
        GlideClient client = clientAcceptingSelect();
        Jedis jedis = new Jedis(client, CONFIG);

        newFactory().activateObject(new DefaultPooledObject<>(jedis));

        verify(client, never()).select(anyLong());
        assertEquals(CONFIGURED_DATABASE, jedis.getDB());
    }

    @Test
    void activateObject_throws_when_restore_select_fails() {
        GlideClient client = clientAcceptingSelect();
        when(client.select((long) CONFIGURED_DATABASE))
                .thenReturn(failedSelect(new RequestException("NOPERM SELECT")));
        Jedis jedis = new Jedis(client, CONFIG);
        jedis.select(OTHER_DATABASE);

        assertThrows(
                JedisException.class,
                () -> newFactory().activateObject(new DefaultPooledObject<>(jedis)),
                "a failed restore SELECT must stop Commons Pool from lending the connection");
    }

    @Test
    void pool_next_borrower_starts_on_configured_database() {
        GlideClient client = clientAcceptingSelect();
        try (JedisPool pool = new JedisPool(singleConnection(), new MockClientFactory(client))) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                jedis.select(OTHER_DATABASE);
            }
            try (Jedis jedis = pool.getResource()) {
                assertSame(first, jedis, "maxTotal=1 must reuse the pooled connection");
                assertEquals(CONFIGURED_DATABASE, jedis.getDB());
            }
            verify(client).select((long) CONFIGURED_DATABASE);
            assertEquals(1, pool.getCreatedCount());
            assertEquals(0, pool.getDestroyedCount());
        }
    }

    @Test
    void pool_replaces_connection_when_restore_select_fails() throws Exception {
        GlideClient failingClient = clientAcceptingSelect();
        when(failingClient.select((long) CONFIGURED_DATABASE))
                .thenReturn(failedSelect(new RequestException("NOPERM SELECT")));
        GlideClient freshClient = clientAcceptingSelect();
        try (JedisPool pool =
                new JedisPool(singleConnection(), new MockClientFactory(failingClient, freshClient))) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                jedis.select(OTHER_DATABASE);
            }
            try (Jedis jedis = pool.getResource()) {
                assertNotSame(first, jedis, "the connection whose restore failed must not be lent");
                assertEquals(CONFIGURED_DATABASE, jedis.getDB());
            }
            assertEquals(2, pool.getCreatedCount());
            assertEquals(1, pool.getDestroyedCount());
            verify(failingClient).close();
            verify(freshClient, never()).select(anyLong());
        }
    }

    @Test
    void pool_destroys_connection_when_select_times_out() throws Exception {
        assertSelectFailureDestroysConnection(new TimeoutException("Request timed out"));
    }

    @Test
    void pool_destroys_connection_when_select_loses_connection() throws Exception {
        assertSelectFailureDestroysConnection(new ConnectionException("Connection lost"));
    }

    @Test
    void pool_reuses_connection_when_server_rejects_select() {
        GlideClient client = clientAcceptingSelect();
        when(client.select((long) OTHER_DATABASE))
                .thenReturn(failedSelect(new RequestException("ERR DB index is out of range")));
        try (JedisPool pool = new JedisPool(singleConnection(), new MockClientFactory(client))) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                assertThrows(JedisException.class, () -> jedis.select(OTHER_DATABASE));
            }
            try (Jedis jedis = pool.getResource()) {
                assertSame(first, jedis, "a SELECT the server rejected was not applied");
                assertEquals(CONFIGURED_DATABASE, jedis.getDB());
            }
            assertEquals(0, pool.getDestroyedCount());
        }
    }

    @Test
    void pool_closes_glide_client_once_when_broken_connection_is_destroyed() throws Exception {
        GlideClient client = clientAcceptingSelect();
        try (JedisPool pool = new JedisPool(singleConnection(), new MockClientFactory(client))) {
            Jedis jedis = pool.getResource();
            jedis.setBroken(true);
            jedis.close();
            assertEquals(1, pool.getDestroyedCount());
        }
        verify(client).close();
    }

    @Test
    void pool_closes_glide_client_once_on_pool_close_after_normal_return() throws Exception {
        GlideClient client = clientAcceptingSelect();
        try (JedisPool pool = new JedisPool(singleConnection(), new MockClientFactory(client))) {
            Jedis jedis = pool.getResource();
            jedis.close();
            verify(client, never()).close();
        }
        verify(client).close();
    }

    @Test
    void select_keeps_interrupt_flag_when_interrupted() {
        GlideClient client = mock(GlideClient.class);
        when(client.select(anyLong())).thenReturn(new CompletableFuture<>());
        Jedis jedis = new Jedis(client, CONFIG);

        Thread.currentThread().interrupt();
        try {
            assertThrows(JedisException.class, () -> jedis.select(OTHER_DATABASE));
            assertTrue(Thread.currentThread().isInterrupted(), "select must restore the interrupt flag");
            assertTrue(jedis.isBroken(), "an interrupted SELECT may still have been applied");
        } finally {
            Thread.interrupted();
        }
    }

    @Test
    void pool_restores_login_after_successful_auth() {
        GlideClient client = mock(GlideClient.class);
        when(client.customCommand(new String[] {"AUTH", "admin", "pw"}))
                .thenReturn(CompletableFuture.completedFuture("OK"));
        when(client.customCommand(new String[] {"AUTH", "pooluser", "poolpw"}))
                .thenReturn(CompletableFuture.completedFuture("OK"));
        try (JedisPool pool =
                new JedisPool(singleConnection(), new MockClientFactory(LOGIN_CONFIG, client))) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                jedis.auth("admin", "pw");
            }
            try (Jedis jedis = pool.getResource()) {
                assertSame(first, jedis, "a connection given back the pool's login must be lent again");
            }
            verify(client).customCommand(new String[] {"AUTH", "pooluser", "poolpw"});
            assertEquals(1, pool.getCreatedCount());
            assertEquals(0, pool.getDestroyedCount());
        }
    }

    @Test
    void pool_replaces_connection_when_restore_auth_fails() throws Exception {
        GlideClient authedClient = mock(GlideClient.class);
        when(authedClient.customCommand(new String[] {"AUTH", "admin", "pw"}))
                .thenReturn(CompletableFuture.completedFuture("OK"));
        CompletableFuture<Object> rejected = new CompletableFuture<>();
        rejected.completeExceptionally(new RequestException("WRONGPASS invalid username-password"));
        when(authedClient.customCommand(new String[] {"AUTH", "pooluser", "poolpw"}))
                .thenReturn(rejected);
        GlideClient freshClient = mock(GlideClient.class);
        MockClientFactory factory = new MockClientFactory(LOGIN_CONFIG, authedClient, freshClient);
        try (JedisPool pool = new JedisPool(singleConnection(), factory)) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                jedis.auth("admin", "pw");
            }
            try (Jedis jedis = pool.getResource()) {
                assertNotSame(first, jedis, "a connection whose login was not restored must not be lent");
            }
            verify(authedClient).customCommand(new String[] {"AUTH", "pooluser", "poolpw"});
            assertEquals(2, pool.getCreatedCount());
            assertEquals(1, pool.getDestroyedCount());
        }
        verify(authedClient).close();
    }

    @Test
    void pool_destroys_connection_after_auth_when_pool_has_no_login() throws Exception {
        assertAuthDestroysConnection(CompletableFuture.completedFuture("OK"));
    }

    @Test
    void pool_destroys_connection_when_auth_times_out() throws Exception {
        CompletableFuture<Object> timedOut = new CompletableFuture<>();
        timedOut.completeExceptionally(new TimeoutException("Request timed out"));
        assertAuthDestroysConnection(timedOut);
    }

    private static void assertSelectFailureDestroysConnection(GlideException failure)
            throws Exception {
        GlideClient failingClient = mock(GlideClient.class);
        when(failingClient.select(anyLong())).thenReturn(failedSelect(failure));
        GlideClient freshClient = clientAcceptingSelect();
        try (JedisPool pool =
                new JedisPool(singleConnection(), new MockClientFactory(failingClient, freshClient))) {
            Jedis first;
            try (Jedis jedis = pool.getResource()) {
                first = jedis;
                assertThrows(JedisException.class, () -> jedis.select(OTHER_DATABASE));
            }
            try (Jedis jedis = pool.getResource()) {
                assertNotSame(first, jedis, "a SELECT with an unknown outcome must not be lent again");
                assertEquals(CONFIGURED_DATABASE, jedis.getDB());
            }
            assertEquals(2, pool.getCreatedCount());
            assertEquals(1, pool.getDestroyedCount());
        }
        verify(failingClient).close();
    }

    /** With no pool login to restore, an AUTH the server did not reject retires the connection. */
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

    private static GlideJedisFactory newFactory() {
        return new GlideJedisFactory("localhost", 6379, CONFIG);
    }

    private static GlideClient clientAcceptingSelect() {
        GlideClient client = mock(GlideClient.class);
        when(client.select(anyLong())).thenReturn(CompletableFuture.completedFuture("OK"));
        return client;
    }

    private static CompletableFuture<String> failedSelect(GlideException failure) {
        CompletableFuture<String> future = new CompletableFuture<>();
        future.completeExceptionally(failure);
        return future;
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
            this(CONFIG, clients);
        }

        MockClientFactory(JedisClientConfig config, GlideClient... clients) {
            super("localhost", 6379, config);
            this.clients = new ArrayDeque<>(Arrays.asList(clients));
        }

        @Override
        public PooledObject<Jedis> makeObject() {
            return new DefaultPooledObject<>(createJedis(clients.removeFirst(), getClientConfig()));
        }
    }
}
