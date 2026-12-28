/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;

import glide.api.models.configuration.GlideClientConfiguration;
import glide.api.models.configuration.NodeDiscoveryMode;
import org.junit.jupiter.api.Test;

class ConfigurationMapperNodeDiscoveryTest {

    /**
     * Connections start with STANDARD discovery, so a node that cannot be connected to still fails
     * client creation.
     */
    @Test
    void mappedConfigUsesStandardNodeDiscoveryByDefault() {
        GlideClientConfiguration cfg =
                ConfigurationMapper.mapToGlideConfig(
                        "localhost", 6379, DefaultJedisClientConfig.builder().build(), true);
        assertEquals(NodeDiscoveryMode.STANDARD, cfg.getNodeDiscoveryMode());
    }

    /** The requested discovery mode is applied, for both the Jedis 5.x and 4.x layers. */
    @Test
    void mappedConfigUsesRequestedNodeDiscovery() {
        for (boolean jedis5 : new boolean[] {true, false}) {
            GlideClientConfiguration cfg =
                    ConfigurationMapper.mapToGlideConfig(
                            "localhost",
                            6379,
                            DefaultJedisClientConfig.builder().build(),
                            jedis5,
                            NodeDiscoveryMode.STATIC);
            assertEquals(NodeDiscoveryMode.STATIC, cfg.getNodeDiscoveryMode());
        }
    }
}
