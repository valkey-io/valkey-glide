/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import glide.api.GlideClient;
import glide.api.models.exceptions.RequestException;
import java.util.concurrent.CompletableFuture;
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

        try (Jedis jedis = new Jedis(client, CONFIG)) {
            assertEquals("OK", jedis.auth("pw"));
        }
        verify(client).customCommand(new String[] {"AUTH", "pw"});
    }

    @Test
    void auth_with_user_and_password_sends_auth() {
        GlideClient client = mock(GlideClient.class);
        when(client.customCommand(new String[] {"AUTH", "reader", "pw"}))
                .thenReturn(CompletableFuture.completedFuture("OK"));

        try (Jedis jedis = new Jedis(client, CONFIG)) {
            assertEquals("OK", jedis.auth("reader", "pw"));
        }
        verify(client).customCommand(new String[] {"AUTH", "reader", "pw"});
    }

    @Test
    void auth_with_wrong_password_throws() {
        GlideClient client = mock(GlideClient.class);
        RequestException rejected = new RequestException("WRONGPASS invalid username-password");
        CompletableFuture<Object> wrongPass = new CompletableFuture<>();
        wrongPass.completeExceptionally(rejected);
        when(client.customCommand(new String[] {"AUTH", "reader", "bad"})).thenReturn(wrongPass);

        try (Jedis jedis = new Jedis(client, CONFIG)) {
            JedisException e = assertThrows(JedisException.class, () -> jedis.auth("reader", "bad"));
            assertSame(rejected, e.getCause());
            // A rejected AUTH leaves the pooled connection usable.
            assertFalse(jedis.isBroken());
        }
    }
}
