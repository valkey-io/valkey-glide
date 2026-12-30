/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.ConnectionException;
import glide.api.models.exceptions.RequestException;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ExecutionException;
import redis.clients.jedis.exceptions.JedisAccessControlException;
import redis.clients.jedis.exceptions.JedisConnectionException;
import redis.clients.jedis.exceptions.JedisDataException;
import redis.clients.jedis.exceptions.JedisException;

/** Translate GLIDE command failures at the Jedis API boundary. */
final class CommandErrors {
    private CommandErrors() {}

    static JedisException translate(String context, Throwable failure) {
        Throwable cause = failure;
        while ((cause instanceof ExecutionException || cause instanceof CompletionException)
                && cause.getCause() != null) {
            cause = cause.getCause();
        }
        if (cause instanceof JedisException) {
            return (JedisException) cause;
        }
        if (cause instanceof RequestException) {
            String message = cause.getMessage();
            if (message != null
                    && (message.matches("(?s)^(WRONGPASS|NOPERM)(?:[: ].*)?$")
                            || message.startsWith("An error was signalled by the server: - PermissionDenied:"))) {
                return new JedisAccessControlException(message, cause);
            }
            return new JedisDataException(message, cause);
        }
        if (cause instanceof ConnectionException || cause instanceof ClosingException) {
            return new JedisConnectionException(context, cause);
        }
        return new JedisException(context, failure);
    }
}
