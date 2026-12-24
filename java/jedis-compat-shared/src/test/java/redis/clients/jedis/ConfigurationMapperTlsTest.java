/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertAll;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.models.configuration.AdvancedBaseClientConfiguration;
import glide.api.models.configuration.BaseClientConfiguration;
import java.util.Collections;
import java.util.function.Function;
import java.util.stream.Stream;
import org.junit.jupiter.api.Named;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;
import redis.clients.jedis.exceptions.JedisException;

/** TLS decisions made by the standalone and cluster Jedis-to-GLIDE mappers. */
class ConfigurationMapperTlsTest {

    static Stream<Named<Function<JedisClientConfig, BaseClientConfiguration>>> mappers() {
        return Stream.of(
                Named.of(
                        "standalone",
                        config -> ConfigurationMapper.mapToGlideConfig("localhost", 6379, config, true)),
                Named.of(
                        "cluster",
                        config ->
                                ClusterConfigurationMapper.mapToGlideClusterConfig(
                                        Collections.singleton(new HostAndPort("localhost", 6379)), config, true)));
    }

    /** As in Jedis, SslOptions alone asks for TLS. */
    @ParameterizedTest
    @MethodSource("mappers")
    void sslOptionsWithoutSslFlagEnablesTls(
            Function<JedisClientConfig, BaseClientConfiguration> mapper) {
        JedisClientConfig config =
                DefaultJedisClientConfig.builder().sslOptions(SslOptions.builder().build()).build();

        assertTrue(mapper.apply(config).isUseTLS());
    }

    /** SslVerifyMode.INSECURE is kept next to the default connection timeout. */
    @ParameterizedTest
    @MethodSource("mappers")
    void insecureVerifyModeIsKeptWithConnectionTimeout(
            Function<JedisClientConfig, BaseClientConfiguration> mapper) {
        JedisClientConfig config =
                DefaultJedisClientConfig.builder()
                        .ssl(true)
                        .sslOptions(SslOptions.builder().sslVerifyMode(SslVerifyMode.INSECURE).build())
                        .build();

        AdvancedBaseClientConfiguration advanced = mapper.apply(config).getAdvancedConfiguration();

        assertAll(
                () -> assertTrue(advanced.getTlsAdvancedConfiguration().isUseInsecureTLS()),
                () ->
                        assertEquals(
                                DefaultJedisClientConfig.DEFAULT_TIMEOUT_MILLIS, advanced.getConnectionTimeout()));
    }

    /** GLIDE cannot run a custom HostnameVerifier, so it is rejected even next to SslOptions. */
    @ParameterizedTest
    @MethodSource("mappers")
    void customHostnameVerifierIsRejectedWithSslOptions(
            Function<JedisClientConfig, BaseClientConfiguration> mapper) {
        JedisClientConfig config =
                DefaultJedisClientConfig.builder()
                        .sslOptions(SslOptions.builder().sslVerifyMode(SslVerifyMode.INSECURE).build())
                        .hostnameVerifier((hostname, session) -> false)
                        .build();

        assertThrows(JedisException.class, () -> mapper.apply(config));
    }
}
