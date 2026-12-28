/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import glide.api.GlideClient;
import glide.api.models.configuration.NodeDiscoveryMode;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.RequestException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;

/**
 * Creates the standalone GLIDE client behind a Jedis compatibility connection.
 *
 * <p>Jedis connects to the given node whatever its role, while GLIDE's default {@link
 * NodeDiscoveryMode#STANDARD} discovery requires the node to be a primary. The client is first
 * created with STANDARD discovery, so an unreachable node, bad credentials or a TLS mismatch still
 * fail here, as they do in Jedis. Only when the node was reached and reported that it is not a
 * primary is the client created again with {@link NodeDiscoveryMode#STATIC} discovery, which
 * connects to the node as given; writes then get the server's READONLY error, as in Jedis.
 *
 * <p>STATIC discovery keeps a node it could not connect to and reconnects in the background, so a
 * client created that way is checked with a PING before it is returned. A node that stopped
 * answering after the first attempt, or an error that only looked like a replica reply, then still
 * fails here instead of returning a client that cannot connect. A permission-denied (NOPERM) reply
 * to the PING is accepted, since it comes from the server and so shows the connection works.
 */
final class StandaloneClientFactory {

    /** The glide-core error for a node that connected and replied, but is not a primary. */
    static final String NO_PRIMARY_NODE_FOUND = "No primary node found";

    /**
     * How GLIDE reports the server's NOPERM reply for a command that the user's ACL does not allow,
     * for example "An error was signalled by the server: - PermissionDenied: User reader has no
     * permissions to run the 'ping' command".
     */
    static final String PERMISSION_DENIED = "PermissionDenied";

    private StandaloneClientFactory() {}

    /**
     * Creates a standalone GLIDE client for the given node and Jedis configuration.
     *
     * @param host the server host
     * @param port the server port
     * @param jedisConfig the Jedis configuration
     * @param jedis5CompatibilityLayer whether the Jedis 5.x layer is creating the client
     * @return the connected client
     * @throws ExecutionException if the client cannot be created or the node does not answer
     * @throws InterruptedException if interrupted while waiting; a client created in the meantime is
     *     closed
     * @throws ConfigurationMapper.JedisConfigurationException if the configuration cannot be
     *     converted
     */
    static GlideClient createClient(
            String host, int port, JedisClientConfig jedisConfig, boolean jedis5CompatibilityLayer)
            throws InterruptedException, ExecutionException {
        try {
            return await(
                    GlideClient.createClient(
                            ConfigurationMapper.mapToGlideConfig(
                                    host, port, jedisConfig, jedis5CompatibilityLayer)));
        } catch (ExecutionException e) {
            if (!isNodeNotPrimary(e)) {
                throw e;
            }
        }

        GlideClient client =
                await(
                        GlideClient.createClient(
                                ConfigurationMapper.mapToGlideConfig(
                                        host, port, jedisConfig, jedis5CompatibilityLayer, NodeDiscoveryMode.STATIC)));
        try {
            client.ping().get();
        } catch (InterruptedException e) {
            closeQuietly(client);
            throw e;
        } catch (ExecutionException e) {
            if (!isPermissionDenied(e)) {
                closeQuietly(client);
                throw e;
            }
        }
        return client;
    }

    /**
     * Whether client creation failed only because the node is not a primary. glide-core reports
     * {@value #NO_PRIMARY_NODE_FOUND} only when every node connected and replied to INFO REPLICATION
     * but none is a primary; connection, authentication and TLS failures are reported as such.
     */
    static boolean isNodeNotPrimary(ExecutionException e) {
        Throwable cause = e.getCause();
        return cause instanceof ClosingException
                && cause.getMessage() != null
                && cause.getMessage().contains(NO_PRIMARY_NODE_FOUND);
    }

    /**
     * Whether a command was refused by the server's ACL ({@value #PERMISSION_DENIED}). The server
     * sent that reply, so the client is connected even though it may not run PING.
     */
    static boolean isPermissionDenied(ExecutionException e) {
        Throwable cause = e.getCause();
        return cause instanceof RequestException
                && cause.getMessage() != null
                && cause.getMessage().contains(PERMISSION_DENIED);
    }

    /** Waits for a client; if interrupted, closes the client once it is created. */
    private static GlideClient await(CompletableFuture<GlideClient> pending)
            throws InterruptedException, ExecutionException {
        try {
            return pending.get();
        } catch (InterruptedException e) {
            pending.thenAccept(StandaloneClientFactory::closeQuietly);
            throw e;
        }
    }

    private static void closeQuietly(GlideClient client) {
        try {
            client.close();
        } catch (Exception ignored) {
            // The client is being discarded; a failure to close it has nowhere to be reported.
        }
    }
}
