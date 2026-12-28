/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package compatibility.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.models.configuration.NodeAddress;
import glide.cluster.ValkeyCluster;
import java.io.IOException;
import java.net.ServerSocket;
import java.util.List;
import java.util.Locale;
import java.util.UUID;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import redis.clients.jedis.DefaultJedisClientConfig;
import redis.clients.jedis.HostAndPort;
import redis.clients.jedis.Jedis;
import redis.clients.jedis.JedisClientConfig;
import redis.clients.jedis.JedisPool;
import redis.clients.jedis.exceptions.JedisConnectionException;
import redis.clients.jedis.exceptions.JedisException;

/**
 * Connecting the Jedis compatibility layer directly to a replica, as real Jedis allows (issue
 * #8252). Uses its own standalone primary with one replica, because the shared standalone test
 * server has no replicas.
 */
@Timeout(60)
public class JedisReplicaConnectionTest {

    private static final long REPLICATION_WAIT_MILLIS = 10_000;

    private static ValkeyCluster replicatedServer;
    private static NodeAddress primary;
    private static NodeAddress replica;

    @BeforeAll
    static void startPrimaryWithReplica() throws Exception {
        replicatedServer = new ValkeyCluster(false, false, 1, 1, null, null);
        List<NodeAddress> nodes = replicatedServer.getNodesAddr();
        primary = nodes.get(0);
        replica = nodes.get(1);
    }

    @AfterAll
    static void stopPrimaryWithReplica() throws Exception {
        if (replicatedServer != null) {
            replicatedServer.close();
        }
    }

    @Test
    void jedisConnectsToReplicaAndReads() throws InterruptedException {
        String key = "jedis_replica_read_" + UUID.randomUUID();
        try (Jedis writer = new Jedis(primary.getHost(), primary.getPort());
                Jedis reader = new Jedis(replica.getHost(), replica.getPort())) {
            assertEquals("PONG", reader.ping());

            writer.set(key, "value");
            assertEquals("value", awaitReplicatedValue(reader, key));

            writer.del(key);
        }
    }

    @Test
    void jedisWriteToReplicaFailsWithReadOnlyError() {
        try (Jedis reader = new Jedis(replica.getHost(), replica.getPort())) {
            JedisException error =
                    assertThrows(JedisException.class, () -> reader.set("jedis_replica_write", "value"));
            // The server's READONLY error, which GLIDE reports as "ReadOnly: You can't write against
            // a read only replica."
            assertTrue(
                    messageChain(error).toLowerCase(Locale.ROOT).contains("readonly"),
                    "Expected the server's READONLY error, got: " + messageChain(error));
        }
    }

    @Test
    void jedisStillConnectsToPrimaryAndWrites() {
        String key = "jedis_primary_write_" + UUID.randomUUID();
        try (Jedis writer = new Jedis(primary.getHost(), primary.getPort())) {
            assertEquals("OK", writer.set(key, "value"));
            assertEquals("value", writer.get(key));
            writer.del(key);
        }
    }

    @Test
    void jedisPoolConnectsToReplica() {
        try (JedisPool pool = new JedisPool(replica.getHost(), replica.getPort());
                Jedis reader = pool.getResource()) {
            assertEquals("PONG", reader.ping());
        }
    }

    @Test
    void jedisToUnreachableNodeFailsAtConnect() throws IOException {
        try (Jedis jedis = new Jedis(primary.getHost(), unusedPort())) {
            assertThrows(JedisConnectionException.class, jedis::ping);
        }
    }

    /** A user whose ACL denies PING can still connect to a replica, as with real Jedis. */
    @Test
    void jedisUserWithoutPingPermissionConnectsToReplica() {
        String user = "jedis_no_ping_" + UUID.randomUUID().toString().replace("-", "");
        String password = "pw_" + UUID.randomUUID();
        try (Jedis admin = new Jedis(replica.getHost(), replica.getPort())) {
            admin.aclSetUser(user, "on", ">" + password, "~*", "&*", "+@all", "-ping");
            try {
                JedisClientConfig config =
                        DefaultJedisClientConfig.builder().user(user).password(password).build();
                try (Jedis reader =
                        new Jedis(new HostAndPort(replica.getHost(), replica.getPort()), config)) {
                    reader.connect();
                    assertEquals(null, reader.get("jedis_no_ping_missing_key"));
                    JedisException denied = assertThrows(JedisException.class, reader::ping);
                    assertTrue(
                            messageChain(denied).toLowerCase(Locale.ROOT).contains("permission"),
                            "Expected the server's NOPERM error, got: " + messageChain(denied));
                }
            } finally {
                admin.aclDelUser(user);
            }
        }
    }

    @Test
    void jedisWithBadCredentialsFailsAtConnect() {
        JedisClientConfig badCredentials =
                DefaultJedisClientConfig.builder().user("no_such_user").password("wrong").build();
        for (NodeAddress node : new NodeAddress[] {primary, replica}) {
            try (Jedis jedis =
                    new Jedis(new HostAndPort(node.getHost(), node.getPort()), badCredentials)) {
                assertThrows(JedisConnectionException.class, jedis::ping, "node " + node.getPort());
            }
        }
    }

    @Test
    void jedisPoolToUnreachableNodeFailsToGetResource() throws IOException {
        try (JedisPool pool = new JedisPool(primary.getHost(), unusedPort())) {
            assertThrows(JedisException.class, pool::getResource);
        }
    }

    /** A local port with nothing listening on it. */
    private static int unusedPort() throws IOException {
        try (ServerSocket socket = new ServerSocket(0)) {
            return socket.getLocalPort();
        }
    }

    /** Polls the replica until the primary's write has been replicated. */
    private static String awaitReplicatedValue(Jedis reader, String key) throws InterruptedException {
        long deadline = System.currentTimeMillis() + REPLICATION_WAIT_MILLIS;
        String value = reader.get(key);
        while (value == null && System.currentTimeMillis() < deadline) {
            Thread.sleep(50);
            value = reader.get(key);
        }
        return value;
    }

    private static String messageChain(Throwable error) {
        StringBuilder messages = new StringBuilder();
        for (Throwable current = error; current != null; current = current.getCause()) {
            messages.append(current.getMessage()).append(" | ");
        }
        return messages.toString();
    }
}
