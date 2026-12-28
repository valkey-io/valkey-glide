/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;

import glide.api.models.configuration.GlideClientConfiguration;
import glide.api.models.configuration.NodeDiscoveryMode;
import org.junit.jupiter.api.Test;

class ConfigurationMapperNodeDiscoveryTest {

    /**
     * Jedis connects to the given node whatever its role, so the mapped configuration must skip the
     * primary check; otherwise connecting to a replica fails with "No primary node found".
     */
    @Test
    void mappedConfigUsesStaticNodeDiscovery() {
        GlideClientConfiguration cfg =
                ConfigurationMapper.mapToGlideConfig(
                        "localhost", 6379, DefaultJedisClientConfig.builder().build(), true);
        assertEquals(NodeDiscoveryMode.STATIC, cfg.getNodeDiscoveryMode());
    }

    /** The Jedis 4.x layer maps connections the same way. */
    @Test
    void jedis4MappedConfigUsesStaticNodeDiscovery() {
        GlideClientConfiguration cfg =
                ConfigurationMapper.mapToGlideConfig(
                        "localhost", 6379, DefaultJedisClientConfig.builder().build(), false);
        assertEquals(NodeDiscoveryMode.STATIC, cfg.getNodeDiscoveryMode());
    }

    /** The default configuration helper must match the mapped configuration. */
    @Test
    void defaultConfigUsesStaticNodeDiscovery() {
        GlideClientConfiguration cfg =
                ConfigurationMapper.createDefaultConfig("localhost", 6379, false);
        assertEquals(NodeDiscoveryMode.STATIC, cfg.getNodeDiscoveryMode());
    }
}
