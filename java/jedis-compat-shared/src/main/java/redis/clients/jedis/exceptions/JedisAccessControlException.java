/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis.exceptions;

/** A server rejection due to invalid credentials or insufficient permissions. */
public class JedisAccessControlException extends JedisDataException {
    public JedisAccessControlException(String message) {
        super(message);
    }

    public JedisAccessControlException(String message, Throwable cause) {
        super(message, cause);
    }

    public JedisAccessControlException(Throwable cause) {
        super(cause);
    }
}
