/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;

import java.lang.reflect.Method;
import java.net.URI;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

class AbstractUnifiedJedisUriConfigTest {

    @Test
    void buildConfigFromUriSplitsPasswordOnFirstColonOnly() throws Exception {
        JedisClientConfig config =
                invokeBuildConfigFromUri(URI.create("redis://user:pass:with:colons@localhost/2"));
        assertEquals("user", config.getUser());
        assertEquals("pass:with:colons", config.getPassword());
        assertEquals(2, config.getDatabase());
    }

    @Test
    void buildConfigFromUriDecodesPercentEncodedCredentials() throws Exception {
        JedisClientConfig config =
                invokeBuildConfigFromUri(URI.create("redis://user:pass%3Aword@localhost/0"));
        assertEquals("user", config.getUser());
        assertEquals("pass:word", config.getPassword());
    }

    @Test
    void buildConfigFromUriPasswordOnlyWithColon() throws Exception {
        JedisClientConfig config =
                invokeBuildConfigFromUri(URI.create("redis://:secret:colon@localhost/0"));
        assertEquals("secret:colon", config.getPassword());
    }

    /** Both buildConfigFromURI copies must keep the config's SslOptions. */
    @ParameterizedTest
    @ValueSource(classes = {AbstractUnifiedJedis.class, BaseUnifiedJedis.class})
    void buildConfigFromUriKeepsSslOptions(Class<?> owner) throws Exception {
        SslOptions sslOptions = SslOptions.builder().build();
        JedisClientConfig base = DefaultJedisClientConfig.builder().sslOptions(sslOptions).build();
        Method method =
                owner.getDeclaredMethod("buildConfigFromURI", URI.class, JedisClientConfig.class);
        method.setAccessible(true);
        JedisClientConfig config =
                (JedisClientConfig) method.invoke(null, URI.create("redis://localhost:6379"), base);

        assertSame(sslOptions, config.getSslOptions());
    }

    private static JedisClientConfig invokeBuildConfigFromUri(URI uri) throws Exception {
        Method method =
                AbstractUnifiedJedis.class.getDeclaredMethod(
                        "buildConfigFromURI", URI.class, JedisClientConfig.class);
        method.setAccessible(true);
        return (JedisClientConfig) method.invoke(null, uri, null);
    }
}
