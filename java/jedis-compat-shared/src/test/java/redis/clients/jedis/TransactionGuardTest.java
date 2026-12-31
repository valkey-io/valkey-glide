/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertThrows;

import glide.api.GlideClient;
import org.junit.jupiter.api.Test;
import redis.clients.jedis.exceptions.JedisException;

class TransactionGuardTest {

    private AbstractGlideJedis newJedis() {
        // Use the initialized connection path. Guarded operations must never reach the client.
        return new AbstractGlideJedis(
                (GlideClient) null, DefaultJedisClientConfig.builder().build()) {};
    }

    @Test
    void restartAfterDiscardBlocksDirectWrites() {
        try (AbstractGlideJedis jedis = newJedis();
                Transaction tx = jedis.multi()) {
            tx.discard();
            tx.multi();
            assertThrows(IllegalStateException.class, () -> jedis.set("key", "outside"));
            tx.discard();
            jedis.checkNotClosed();
        }
    }

    @Test
    void restartAfterDiscardCannotTakeOverAnotherTransaction() {
        try (AbstractGlideJedis jedis = newJedis();
                Transaction tx = jedis.multi()) {
            tx.discard();
            try (Transaction other = jedis.multi()) {
                assertThrows(JedisException.class, tx::multi);
                assertThrows(IllegalStateException.class, () -> jedis.get("key"));
            }
            tx.multi();
            assertThrows(IllegalStateException.class, () -> jedis.get("key"));
            tx.discard();
            jedis.checkNotClosed();
        }
    }

    @Test
    void connectKeepsActiveTransactionGuard() {
        AbstractGlideJedis jedis = newJedis();
        try (AbstractGlideJedis connection = jedis;
                Transaction tx = connection.multi()) {
            jedis.connect();
            assertThrows(IllegalStateException.class, () -> jedis.get("key"));
        }
        assertThrows(JedisException.class, jedis::connect);
    }
}
