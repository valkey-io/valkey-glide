/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import glide.api.GlideClient;
import glide.api.models.configuration.NodeDiscoveryMode;
import glide.api.models.exceptions.ClosingException;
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
 */
final class StandaloneClientFactory {

    /** The glide-core error for a node that connected and replied, but is not a primary. */
    static final String NO_PRIMARY_NODE_FOUND = "No primary node found";

    private StandaloneClientFactory() {}

    /**
     * Creates a standalone GLIDE client for the given node and Jedis configuration.
     *
     * @param host the server host
     * @param port the server port
     * @param jedisConfig the Jedis configuration
     * @param jedis5CompatibilityLayer whether the Jedis 5.x layer is creating the client
     * @return the connected client
     * @throws ExecutionException if the client cannot be created
     * @throws InterruptedException if interrupted while waiting for the client
     * @throws ConfigurationMapper.JedisConfigurationException if the configuration cannot be
     *     converted
     */
    static GlideClient createClient(
            String host, int port, JedisClientConfig jedisConfig, boolean jedis5CompatibilityLayer)
            throws InterruptedException, ExecutionException {
        try {
            return GlideClient.createClient(
                            ConfigurationMapper.mapToGlideConfig(
                                    host, port, jedisConfig, jedis5CompatibilityLayer))
                    .get();
        } catch (ExecutionException e) {
            if (!isNodeNotPrimary(e)) {
                throw e;
            }
            return GlideClient.createClient(
                            ConfigurationMapper.mapToGlideConfig(
                                    host, port, jedisConfig, jedis5CompatibilityLayer, NodeDiscoveryMode.STATIC))
                    .get();
        }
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
}
