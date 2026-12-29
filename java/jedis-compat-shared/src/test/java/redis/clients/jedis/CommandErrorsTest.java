/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;

import glide.api.models.exceptions.ConnectionException;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ExecutionException;
import org.junit.jupiter.api.Test;
import redis.clients.jedis.exceptions.JedisAccessControlException;
import redis.clients.jedis.exceptions.JedisConnectionException;
import redis.clients.jedis.exceptions.JedisDataException;
import redis.clients.jedis.exceptions.JedisException;

class CommandErrorsTest {
    @Test
    void queuedCommandsPreserveAccessErrors() {
        Response<String> response = new Response<>(BuilderFactory.STRING);
        RequestException cause = new RequestException("NOPERM: command denied");
        response.set(cause);
        JedisAccessControlException error =
                assertThrows(JedisAccessControlException.class, response::get);
        assertSame(cause, error.getCause());
    }

    @Test
    void preservesServerErrorAndCause() {
        for (String text : new String[] {"WRONGTYPE: bad key", "ERR NOPERM is not a code here"}) {
            RequestException cause = new RequestException(text);
            JedisException error = CommandErrors.translate("LPUSH failed", new ExecutionException(cause));
            assertEquals(JedisDataException.class, error.getClass());
            assertEquals(text, error.getMessage());
            assertSame(cause, error.getCause());
        }
    }

    @Test
    void distinguishesAccessErrors() {
        for (String text : new String[] {"WRONGPASS: invalid user", "NOPERM command denied"}) {
            RequestException cause = new RequestException(text);
            JedisException error = CommandErrors.translate("AUTH failed", new CompletionException(cause));
            assertEquals(JedisAccessControlException.class, error.getClass());
            assertEquals(text, error.getMessage());
            assertSame(cause, error.getCause());
        }
    }

    @Test
    void transportFailuresAreNotDataErrors() {
        assertEquals(
                JedisConnectionException.class,
                CommandErrors.translate("GET failed", new ConnectionException("lost")).getClass());
        assertEquals(
                JedisException.class,
                CommandErrors.translate("GET failed", new TimeoutException("timeout")).getClass());
    }
}
