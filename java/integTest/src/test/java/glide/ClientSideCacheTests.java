/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static glide.TestUtilities.getRandomString;
import static glide.TestUtilities.waitFor;
import static glide.api.BaseClient.OK;
import static glide.api.models.GlideString.gs;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Named.named;

import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import glide.api.OpenTelemetry;
import glide.api.models.GlideString;
import glide.api.models.configuration.ClientSideCache;
import glide.api.models.configuration.CompressionConfiguration;
import glide.api.models.configuration.EvictionPolicy;
import glide.api.models.exceptions.ConfigurationError;
import glide.api.models.exceptions.RequestException;
import java.util.HashMap;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.stream.Stream;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.function.Executable;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.Arguments;
import org.junit.jupiter.params.provider.MethodSource;
import org.junit.jupiter.params.provider.ValueSource;

/**
 * Integration tests for client-side caching functionality.
 *
 * <p>These tests verify the behavior of client-side caching across both standalone and cluster
 * modes. The tests cover cache hit/miss metrics, TTL expiration, eviction policies, and various
 * edge cases.
 */
@Timeout(35) // seconds
public class ClientSideCacheTests {

    /** Creates test clients with cache configuration for both standalone and cluster modes. */
    public static Stream<Arguments> getCacheEnabledClients() {
        return cacheEnabledClients(false);
    }

    /** Like {@link #getCacheEnabledClients()}, with the {@code GET} fast path enabled. */
    public static Stream<Arguments> getFastPathCacheClients() {
        return cacheEnabledClients(true);
    }

    @SneakyThrows
    private static Stream<Arguments> cacheEnabledClients(boolean fastPath) {
        // Create separate cache instances to avoid sharing between standalone and cluster clients
        ClientSideCache standaloneCache =
                ClientSideCache.builder()
                        .maxCacheKb(1L)
                        .entryTtlMs(60000L)
                        .enableMetrics(true)
                        .fastPath(fastPath)
                        .build();

        ClientSideCache clusterCache =
                ClientSideCache.builder()
                        .maxCacheKb(1L)
                        .entryTtlMs(60000L)
                        .enableMetrics(true)
                        .fastPath(fastPath)
                        .build();

        GlideClient standaloneClient =
                GlideClient.createClient(commonClientConfig().clientSideCache(standaloneCache).build())
                        .get();

        GlideClusterClient clusterClient =
                GlideClusterClient.createClient(
                                commonClusterClientConfig().clientSideCache(clusterCache).build())
                        .get();

        return Stream.of(
                Arguments.of(named("GlideClient", standaloneClient)),
                Arguments.of(named("GlideClusterClient", clusterClient)));
    }

    /** Creates test clients without cache configuration for both standalone and cluster modes. */
    @SneakyThrows
    public static Stream<Arguments> getNoCacheClients() {
        GlideClient standaloneClient = GlideClient.createClient(commonClientConfig().build()).get();

        GlideClusterClient clusterClient =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get();

        return Stream.of(
                Arguments.of(named("GlideClient", standaloneClient)),
                Arguments.of(named("GlideClusterClient", clusterClient)));
    }

    /** Creates test clients with cache but metrics disabled. */
    @SneakyThrows
    public static Stream<Arguments> getCacheNoMetricsClients() {
        // Create separate cache instances to avoid sharing between standalone and cluster clients
        ClientSideCache standaloneCache =
                ClientSideCache.builder().maxCacheKb(1L).entryTtlMs(60000L).enableMetrics(false).build();

        ClientSideCache clusterCache =
                ClientSideCache.builder().maxCacheKb(1L).entryTtlMs(60000L).enableMetrics(false).build();

        GlideClient standaloneClient =
                GlideClient.createClient(commonClientConfig().clientSideCache(standaloneCache).build())
                        .get();

        GlideClusterClient clusterClient =
                GlideClusterClient.createClient(
                                commonClusterClientConfig().clientSideCache(clusterCache).build())
                        .get();

        return Stream.of(
                Arguments.of(named("GlideClient", standaloneClient)),
                Arguments.of(named("GlideClusterClient", clusterClient)));
    }

    /**
     * Test basic cache hit/miss behavior with metrics tracking.
     *
     * <p>This test verifies:
     *
     * <ul>
     *   <li>First GET results in cache miss
     *   <li>Subsequent GETs result in cache hits
     *   <li>Cache entry count is tracked correctly
     *   <li>Hit rate and miss rate calculations are accurate
     * </ul>
     */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_basic_cache_hit_with_metrics(BaseClient client) {
        String key = "cache_test_key_" + getRandomString(10);
        String value = "cache_test_value";

        // Set a key
        assertEquals(OK, client.set(key, value).get());

        // First GET - cache miss
        assertEquals(value, client.get(key).get());

        // Entry count should be 1
        assertEquals(1L, client.getCacheEntryCount().get(), "Expected 1 entry in cache");

        // Second GET - cache hit
        assertEquals(value, client.get(key).get());

        // Third GET - cache hit
        assertEquals(value, client.get(key).get());

        // Verify metrics: 1 miss + 2 hits = 3 total
        Double hitRate = client.getCacheHitRate().get();
        Double missRate = client.getCacheMissRate().get();

        assertEquals(2.0 / 3.0, hitRate, 0.001, "Expected 66.67% hit rate");
        assertEquals(1.0 / 3.0, missRate, 0.001, "Expected 33.33% miss rate");
        assertEquals(1.0, hitRate + missRate, 0.0001, "Rates should sum to 1.0");

        // Verify total lookups: 1 miss + 2 hits = 3
        Long totalLookups = client.getCacheTotalLookups().get();
        assertEquals(3L, totalLookups, "Expected 3 total lookups (1 miss + 2 hits)");
    }

    /** A cache metric on a client without a cache is a configuration error. */
    @Test
    @SneakyThrows
    public void cacheMetricWithoutCacheIsConfigurationError() {
        try (GlideClient client = GlideClient.createClient(commonClientConfig().build()).get()) {
            ExecutionException exception =
                    assertThrows(ExecutionException.class, () -> client.getCacheHitRate().get());
            assertInstanceOf(ConfigurationError.class, exception.getCause());
        }
    }

    /** Test that cache works but metrics are disabled when configured. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheNoMetricsClients")
    @SneakyThrows
    public void test_cache_without_metrics(BaseClient client) {
        String key = "key_" + getRandomString(10);
        String value = "value";

        // Cache should work
        assertEquals(OK, client.set(key, value).get());
        assertEquals(value, client.get(key).get());
        assertEquals(value, client.get(key).get()); // Should be cached

        // Entry count should still work
        assertEquals(1L, client.getCacheEntryCount().get(), "Expected 1 entry in cache");

        // Metrics should fail
        ExecutionException hitRateException =
                assertThrows(ExecutionException.class, () -> client.getCacheHitRate().get());
        assertTrue(hitRateException.getCause().getMessage().toLowerCase().contains("metrics"));

        ExecutionException missRateException =
                assertThrows(ExecutionException.class, () -> client.getCacheMissRate().get());
        assertTrue(missRateException.getCause().getMessage().toLowerCase().contains("metrics"));

        ExecutionException evictionsException =
                assertThrows(ExecutionException.class, () -> client.getCacheEvictions().get());
        assertTrue(evictionsException.getCause().getMessage().toLowerCase().contains("metrics"));

        ExecutionException expirationsException =
                assertThrows(ExecutionException.class, () -> client.getCacheExpirations().get());
        assertTrue(expirationsException.getCause().getMessage().toLowerCase().contains("metrics"));

        ExecutionException totalLookupsException =
                assertThrows(ExecutionException.class, () -> client.getCacheTotalLookups().get());
        assertTrue(totalLookupsException.getCause().getMessage().toLowerCase().contains("metrics"));
    }

    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_nil_values_not_cached(BaseClient client) {
        String nonExistentKey = "nonexistent_key_" + getRandomString(10);

        // GET non-existent key (returns null)
        assertEquals(null, client.get(nonExistentKey).get());

        // Entry count should be 0
        assertEquals(0L, client.getCacheEntryCount().get(), "Expected 0 entries in cache");

        // GET again - should NOT be cached (NIL values not cached)
        assertEquals(null, client.get(nonExistentKey).get());

        // Miss rate should be 100%
        Double missRate = client.getCacheMissRate().get();
        assertEquals(1.0, missRate, 0.001, "Expected 100% miss rate");

        // Total lookups should be 2
        Long totalLookups = client.getCacheTotalLookups().get();
        assertEquals(2L, totalLookups, "Expected 2 total lookups");
    }

    /** Test that cache entries expire after their TTL. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_ttl_expiration(BaseClient client) {
        // Create cache with short TTL
        ClientSideCache shortTtlCache =
                ClientSideCache.builder().maxCacheKb(1L).entryTtlMs(1000L).enableMetrics(true).build();

        BaseClient shortTtlClient;
        if (client instanceof GlideClient) {
            shortTtlClient =
                    GlideClient.createClient(commonClientConfig().clientSideCache(shortTtlCache).build())
                            .get();
        } else {
            shortTtlClient =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig().clientSideCache(shortTtlCache).build())
                            .get();
        }

        try {
            String key = "ttl_key_" + getRandomString(10);
            String value = "ttl_value";

            // Set and GET
            assertEquals(OK, shortTtlClient.set(key, value).get());
            assertEquals(value, shortTtlClient.get(key).get());

            assertEquals(1L, shortTtlClient.getCacheEntryCount().get(), "Expected 1 entry in cache");

            // Second GET - from cache
            assertEquals(value, shortTtlClient.get(key).get());

            // Wait for TTL to expire
            Thread.sleep(1100);

            // GET after expiration - should fetch from server again
            assertEquals(value, shortTtlClient.get(key).get());

            // Expiration count should be 1
            Long expirations = shortTtlClient.getCacheExpirations().get();
            assertEquals(1L, expirations, "Expected 1 expiration");

            // Miss rate should be 2 misses out of 3 total = 66.67%
            Double missRate = shortTtlClient.getCacheMissRate().get();
            assertEquals(2.0 / 3.0, missRate, 0.001, "Expected 66.67% miss rate");

            // Total lookups should be 3
            Long totalLookups = shortTtlClient.getCacheTotalLookups().get();
            assertEquals(3L, totalLookups, "Expected 3 total lookups");
        } finally {
            shortTtlClient.close();
        }
    }

    /** Test caching behavior with multiple keys. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_multiple_keys(BaseClient client) {
        // Create keys with consistent names
        String[] keys = new String[3];
        String[] values = new String[3];

        // Set 3 keys
        for (int i = 0; i < 3; i++) {
            keys[i] = "key" + (i + 1) + "_" + getRandomString(5);
            values[i] = "value" + (i + 1);
            assertEquals(OK, client.set(keys[i], values[i]).get());
        }

        // GET each key twice (miss + hit)
        for (int i = 0; i < 3; i++) {
            assertEquals(values[i], client.get(keys[i]).get()); // First GET - cache miss
            assertEquals(values[i], client.get(keys[i]).get()); // Second GET - cache hit
        }

        // Entry count should be 3
        assertEquals(3L, client.getCacheEntryCount().get(), "Expected 3 entries in cache");

        // Verify metrics: 3 misses + 3 hits = 50% hit rate
        Double hitRate = client.getCacheHitRate().get();
        assertEquals(0.5, hitRate, 0.001, "Expected 50% hit rate");

        // Total lookups should be 6
        Long totalLookups = client.getCacheTotalLookups().get();
        assertEquals(6L, totalLookups, "Expected 6 total lookups (3 misses + 3 hits)");
    }

    /** Test that clients without cache configuration cannot access cache metrics. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getNoCacheClients")
    @SneakyThrows
    public void test_no_cache_metrics(BaseClient client) {
        String key = "key_" + getRandomString(10);
        String value = "value";

        // Set and GET multiple times
        assertEquals(OK, client.set(key, value).get());
        assertEquals(value, client.get(key).get());
        assertEquals(value, client.get(key).get());
        assertEquals(value, client.get(key).get());

        // Metrics should error
        ExecutionException hitRateException =
                assertThrows(ExecutionException.class, () -> client.getCacheHitRate().get());
        assertTrue(hitRateException.getCause().getMessage().toLowerCase().contains("not enabled"));

        ExecutionException missRateException =
                assertThrows(ExecutionException.class, () -> client.getCacheMissRate().get());
        assertTrue(missRateException.getCause().getMessage().toLowerCase().contains("not enabled"));

        ExecutionException evictionsException =
                assertThrows(ExecutionException.class, () -> client.getCacheEvictions().get());
        assertTrue(evictionsException.getCause().getMessage().toLowerCase().contains("not enabled"));

        ExecutionException expirationsException =
                assertThrows(ExecutionException.class, () -> client.getCacheExpirations().get());
        assertTrue(expirationsException.getCause().getMessage().toLowerCase().contains("not enabled"));

        ExecutionException entryCountException =
                assertThrows(ExecutionException.class, () -> client.getCacheEntryCount().get());
        assertTrue(entryCountException.getCause().getMessage().toLowerCase().contains("not enabled"));

        ExecutionException totalLookupsException =
                assertThrows(ExecutionException.class, () -> client.getCacheTotalLookups().get());
        assertTrue(totalLookupsException.getCause().getMessage().toLowerCase().contains("not enabled"));
    }

    /** Test LRU (Least Recently Used) eviction policy. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_eviction_policy_lru(BaseClient client) {
        // Create cache with LRU eviction policy
        ClientSideCache lruCache =
                ClientSideCache.builder()
                        .maxCacheKb(1L) // 1 KB to force eviction
                        .entryTtlMs(0L)
                        .evictionPolicy(EvictionPolicy.LRU)
                        .enableMetrics(true)
                        .build();

        BaseClient lruClient;
        if (client instanceof GlideClient) {
            lruClient =
                    GlideClient.createClient(commonClientConfig().clientSideCache(lruCache).build()).get();
        } else {
            lruClient =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig().clientSideCache(lruCache).build())
                            .get();
        }

        try {
            // Use larger values to force eviction
            String value = new String(new char[250]).replace('\0', 'x'); // ~250 bytes

            // Set and cache 3 keys
            for (int i = 1; i <= 3; i++) {
                assertEquals(OK, lruClient.set("lru_key" + i, value).get());
                assertEquals(value, lruClient.get("lru_key" + i).get());
            }

            // Cache should have 3 entries now
            assertEquals(3L, lruClient.getCacheEntryCount().get(), "Expected 3 entries in cache");

            // Access key1 to make it recently used
            assertEquals(value, lruClient.get("lru_key1").get());

            // Add 2 more keys - should evict key2 and key3 (least recently used)
            for (int i = 4; i <= 5; i++) {
                assertEquals(OK, lruClient.set("lru_key" + i, value).get());
                assertEquals(value, lruClient.get("lru_key" + i).get());
            }

            // Verify 2 evictions occurred
            Long evictions = lruClient.getCacheEvictions().get();
            assertEquals(2L, evictions, "Expected 2 evictions");

            // Verify cache is working (hit rate > 0)
            Double hitRate = lruClient.getCacheHitRate().get();
            assertTrue(hitRate > 0, "Cache should have some hits");

            // Check that key1 is still cached
            assertEquals(value, lruClient.get("lru_key1").get());
            Double newHitRate = lruClient.getCacheHitRate().get();
            assertTrue(newHitRate > hitRate, "Key1 should still be in cache");

            // Check that key2 and key3 are evicted
            Double oldMissRate = lruClient.getCacheMissRate().get();
            assertEquals(value, lruClient.get("lru_key2").get());
            assertEquals(value, lruClient.get("lru_key3").get());
            Double newMissRate = lruClient.getCacheMissRate().get();
            assertTrue(newMissRate > oldMissRate, "Key2 and Key3 should be evicted from cache");
        } finally {
            lruClient.close();
        }
    }

    /** Test LFU (Least Frequently Used) eviction policy. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_eviction_policy_lfu(BaseClient client) {
        // Create cache with LFU eviction policy
        ClientSideCache lfuCache =
                ClientSideCache.builder()
                        .maxCacheKb(1L) // 1 KB - small cache to trigger evictions
                        .entryTtlMs(0L)
                        .evictionPolicy(EvictionPolicy.LFU)
                        .enableMetrics(true)
                        .build();

        BaseClient lfuClient;
        if (client instanceof GlideClient) {
            lfuClient =
                    GlideClient.createClient(commonClientConfig().clientSideCache(lfuCache).build()).get();
        } else {
            lfuClient =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig().clientSideCache(lfuCache).build())
                            .get();
        }

        try {
            String value = new String(new char[250]).replace('\0', 'x'); // ~250 bytes

            // Set key1 and access it multiple times (high frequency)
            assertEquals(OK, lfuClient.set("key1", value).get());
            for (int i = 0; i < 5; i++) {
                assertEquals(value, lfuClient.get("key1").get());
            }
            // key1 frequency: 5

            // Set key2 and access it a few times (medium frequency)
            assertEquals(OK, lfuClient.set("key2", value).get());
            for (int i = 0; i < 2; i++) {
                assertEquals(value, lfuClient.get("key2").get());
            }
            // key2 frequency: 2

            // Set key3 with minimal access (low frequency)
            assertEquals(OK, lfuClient.set("key3", value).get());
            assertEquals(value, lfuClient.get("key3").get());
            // key3 frequency: 1

            // Verify cache is working
            Double hitRate = lfuClient.getCacheHitRate().get();
            assertTrue(hitRate > 0, "Cache should have some hits");

            // Cache should have 3 entries now
            assertEquals(3L, lfuClient.getCacheEntryCount().get(), "Expected 3 entries in cache");

            // Set key4 - this should trigger eviction of key3 (lowest frequency)
            assertEquals(OK, lfuClient.set("key4", value).get());
            assertEquals(value, lfuClient.get("key4").get());
            // key4 frequency: 1

            // Check that cache entry count is still 3
            assertEquals(3L, lfuClient.getCacheEntryCount().get(), "Expected 3 entries in cache");

            // Verify 1 eviction occurred
            assertEquals(1L, lfuClient.getCacheEvictions().get(), "Expected 1 eviction");

            // Check that key1 (highest frequency) is still cached
            Double oldHitRate = lfuClient.getCacheHitRate().get();
            assertEquals(value, lfuClient.get("key1").get());
            Double newHitRate = lfuClient.getCacheHitRate().get();
            assertTrue(newHitRate > oldHitRate, "key1 (highest frequency) should still be cached");

            // Check that key3 (lowest frequency) was evicted
            Double oldMissRate = lfuClient.getCacheMissRate().get();
            assertEquals(value, lfuClient.get("key3").get()); // Should be a miss
            Double newMissRate = lfuClient.getCacheMissRate().get();
            assertTrue(newMissRate > oldMissRate, "key3 (lowest frequency) should have been evicted");

            // key2 (medium frequency) should still be cached
            oldHitRate = lfuClient.getCacheHitRate().get();
            assertEquals(value, lfuClient.get("key2").get());
            newHitRate = lfuClient.getCacheHitRate().get();
            assertTrue(newHitRate > oldHitRate, "key2 (medium frequency) should still be cached");
        } finally {
            lfuClient.close();
        }
    }

    /** Test that cache respects maximum memory limits. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_max_memory_limit(BaseClient client) {
        // Create cache with memory limit
        ClientSideCache memoryLimitCache =
                ClientSideCache.builder()
                        .maxCacheKb(1L) // 1 KB
                        .entryTtlMs(0L)
                        .enableMetrics(true)
                        .evictionPolicy(EvictionPolicy.LRU)
                        .build();

        BaseClient memoryClient;
        if (client instanceof GlideClient) {
            memoryClient =
                    GlideClient.createClient(commonClientConfig().clientSideCache(memoryLimitCache).build())
                            .get();
        } else {
            memoryClient =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig().clientSideCache(memoryLimitCache).build())
                            .get();
        }

        try {
            // Create values that are ~400 bytes each
            String largeValue = new String(new char[400]).replace('\0', 'x');

            // Add 10 keys to force eviction
            for (int i = 1; i <= 10; i++) {
                String key = "key" + i + "_" + getRandomString(5);
                assertEquals(OK, memoryClient.set(key, largeValue).get());
                assertEquals(largeValue, memoryClient.get(key).get());
                assertEquals(largeValue, memoryClient.get(key).get());
            }

            Double currentHitRate = memoryClient.getCacheHitRate().get();
            assertTrue(currentHitRate > 0, "Cache should have some hits");

            // Verify that evictions occurred
            Long evictions = memoryClient.getCacheEvictions().get();
            assertTrue(evictions > 0, "Expected evictions due to max memory limit");
        } finally {
            memoryClient.close();
        }
    }

    /** Test shared cache behavior between multiple clients. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_shared_cache(BaseClient client) {
        // Create shared cache instance
        ClientSideCache sharedCache =
                ClientSideCache.builder()
                        .maxCacheKb(1024L)
                        .entryTtlMs(60000L)
                        .evictionPolicy(null)
                        .enableMetrics(true)
                        .build();

        // Create two clients with the same cache
        BaseClient client1, client2;
        if (client instanceof GlideClient) {
            client1 =
                    GlideClient.createClient(commonClientConfig().clientSideCache(sharedCache).build()).get();
            client2 =
                    GlideClient.createClient(commonClientConfig().clientSideCache(sharedCache).build()).get();
        } else {
            client1 =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig().clientSideCache(sharedCache).build())
                            .get();
            client2 =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig().clientSideCache(sharedCache).build())
                            .get();
        }

        try {
            String key = "shared_key_" + getRandomString(10);
            String value = "value";

            assertEquals(OK, client1.set(key, value).get());
            assertEquals(value, client1.get(key).get());

            // Entry count should be 1
            Long entryCount = client2.getCacheEntryCount().get();
            assertEquals(1L, entryCount, "Expected 1 entry in shared cache");

            assertEquals(value, client2.get(key).get());

            assertEquals(0.5, client2.getCacheHitRate().get(), 0.001);
            assertEquals(0.5, client1.getCacheHitRate().get(), 0.001);

            // Total lookups should be 2
            Long totalLookups = client1.getCacheTotalLookups().get();
            assertEquals(2L, totalLookups, "Expected 2 total lookups on shared cache");
        } finally {
            client1.close();
            client2.close();
        }
    }

    /** Test that attempting to use wrong key types raises appropriate errors. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cache_wrong_key_type_raises_error(BaseClient client) {
        String key = "string-key_" + getRandomString(10);
        String value = "value";

        assertEquals(OK, client.set(key, value).get());
        assertEquals(value, client.get(key).get());

        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> client.hgetall(key).get()); // Wrong type

        assertTrue(exception.getCause() instanceof RequestException);
        assertTrue(exception.getCause().getMessage().contains("WRONGTYPE"));
    }

    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("glide.TestSources#serverAssistedCacheClients")
    @SneakyThrows
    public void clientSideCache_set_and_get(BaseClient client) {
        // Tests server-assisted client-side caching using the CLIENT TRACKING protocol.
        // With serverAssisted=true, the server sends invalidation messages when cached keys change.
        // The SET/GET pattern validates that: first GET is a cache miss, second GET is served
        // from the local cache (validated by non-zero hit rate).
        // See: https://valkey.io/commands/client-tracking/
        String key = UUID.randomUUID().toString();
        String value = "cachedValue";

        assertEquals(OK, client.set(key, value).get());

        // First GET: cache miss, populates cache
        assertEquals(value, client.get(key).get());

        // Poll until a cache hit is observed. With server-assisted caching on cluster
        // clients, CLIENT TRACKING may not be fully active on all connections immediately,
        // so the first GET(s) may be misses until tracking is established.
        waitFor(
                () -> {
                    assertEquals(value, client.get(key).get());
                    return client.getCacheHitRate().get() > 0;
                },
                "Expected cache hit rate > 0 after GET");
    }

    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("glide.TestSources#serverAssistedCacheClients")
    @SneakyThrows
    public void clientSideCache_serverAssisted_invalidation(BaseClient clientA) {
        String key = UUID.randomUUID().toString();

        // Client A caches the key
        assertEquals(OK, clientA.set(key, "v1").get());
        assertEquals("v1", clientA.get(key).get()); // miss, populates cache
        assertEquals("v1", clientA.get(key).get()); // hit

        // Client B modifies the key — triggers server invalidation to Client A
        BaseClient clientB =
                clientA instanceof GlideClusterClient
                        ? GlideClusterClient.createClient(commonClusterClientConfig().build()).get()
                        : GlideClient.createClient(commonClientConfig().build()).get();
        assertEquals(OK, clientB.set(key, "v2").get());
        clientB.close();

        // Poll until invalidation is processed and Client A sees the new value
        waitFor(
                () -> "v2".equals(clientA.get(key).get()),
                "Cache was not invalidated after key was modified by another client");
    }

    /** Test that only cacheable commands are actually cached. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getCacheEnabledClients")
    @SneakyThrows
    public void test_cacheable_commands(BaseClient client) {
        String keyPrefix = getRandomString(10);

        // SET command - not cacheable
        assertEquals(OK, client.set(keyPrefix + "_key", "value").get());

        // GET command - cacheable
        assertEquals("value", client.get(keyPrefix + "_key").get());

        // Check that now the cache entry count is 1
        Long entryCount = client.getCacheEntryCount().get();
        assertEquals(1L, entryCount, "Expected 1 entry in cache after GET");

        // HGETALL command - cacheable
        String hashKey = keyPrefix + "_hashkey";
        Map<String, String> hashMap = new HashMap<>();
        hashMap.put("field1", "val1");
        assertEquals(1L, client.hset(hashKey, hashMap).get());

        Map<String, String> result = client.hgetall(hashKey).get();
        assertEquals("val1", result.get("field1"));

        entryCount = client.getCacheEntryCount().get();
        assertEquals(2L, entryCount, "Expected 2 entries in cache after HGETALL");

        // SMEMBERS command - cacheable
        String setKey = keyPrefix + "_setkey";
        assertEquals(1L, client.sadd(setKey, new String[] {"member1"}).get());
        Set<String> members = client.smembers(setKey).get();
        assertTrue(members.contains("member1"));

        entryCount = client.getCacheEntryCount().get();
        assertEquals(3L, entryCount, "Expected 3 entries in cache after SMEMBERS");

        // Clean up
        if (client instanceof GlideClient) {
            ((GlideClient) client).flushall().get();
        } else {
            ((GlideClusterClient) client).flushall().get();
        }
    }

    /** A GET answered by the client-side cache completes on the calling thread. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getFastPathCacheClients")
    @SneakyThrows
    public void test_cache_hit_completes_without_dispatch(BaseClient client) {
        String key = "fast_path_key_" + getRandomString(10);
        GlideString binaryKey = gs("fast_path_binary_key_" + getRandomString(10));
        byte[] binaryValue = {(byte) 0xC3, 0x28, 0x00, (byte) 0xFF}; // not valid UTF-8
        assertEquals(OK, client.set(key, "value").get());
        assertEquals(OK, client.set(binaryKey, gs(binaryValue)).get());

        // Misses: fill the cache.
        assertEquals("value", client.get(key).get());
        assertArrayEquals(binaryValue, client.get(binaryKey).get().getBytes());

        CompletableFuture<String> hit = client.get(key);
        if (fastPathOn()) {
            assertTrue(hit.isDone(), "A cache hit should complete without a dispatch");
        }
        assertEquals("value", hit.get());
        CompletableFuture<GlideString> binaryHit = client.get(binaryKey);
        if (fastPathOn()) {
            assertTrue(binaryHit.isDone(), "A binary cache hit should complete without a dispatch");
        }
        assertArrayEquals(binaryValue, binaryHit.get().getBytes());
    }

    /** A hit served on the calling thread is counted once, as on the regular path. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getFastPathCacheClients")
    @SneakyThrows
    public void test_cache_fast_path_hit_counted_once(BaseClient client) {
        String key = "fast_path_count_key_" + getRandomString(10);
        assertEquals(OK, client.set(key, "value").get());
        assertEquals("value", client.get(key).get()); // miss, fills the cache
        assertEquals("value", client.get(key).get()); // hit

        assertEquals(2L, client.getCacheTotalLookups().get());
        assertEquals(0.5, client.getCacheHitRate().get(), 0.001);
    }

    /** A String GET of a cached value that is not valid UTF-8 behaves as it does uncached. */
    @ParameterizedTest(autoCloseArguments = true)
    @MethodSource("getFastPathCacheClients")
    @SneakyThrows
    public void test_cache_non_utf8_value_string_get_matches_uncached(BaseClient client) {
        String key = "non_utf8_key_" + getRandomString(10);
        byte[] value = {(byte) 0xC3, 0x28};
        assertEquals(OK, client.set(gs(key), gs(value)).get());
        assertArrayEquals(value, client.get(gs(key)).get().getBytes()); // miss, fills the cache

        BaseClient uncached =
                client instanceof GlideClusterClient
                        ? GlideClusterClient.createClient(commonClusterClientConfig().build()).get()
                        : GlideClient.createClient(commonClientConfig().build()).get();
        try {
            assertEquals(
                    outcomeOf(() -> uncached.get(key).get()), outcomeOf(() -> client.get(key).get()));
        } finally {
            uncached.close();
        }
        // The String GET found the value, declined it, and was counted once by the regular path.
        assertEquals(2L, client.getCacheTotalLookups().get());
        assertEquals(0.5, client.getCacheHitRate().get(), 0.001);
    }

    /** A cache hit takes no in-flight slot, so it is served while the limit is reached. */
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    @SneakyThrows
    public void test_cache_hit_served_at_inflight_limit(boolean clusterMode) {
        ClientSideCache cache =
                ClientSideCache.builder().maxCacheKb(1024L).entryTtlMs(60000L).fastPath(true).build();
        assertCachedGetAtInflightLimit(clusterMode, cache, fastPathOn());
    }

    /** The fast path is off by default, so a cached GET is refused at the in-flight limit. */
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    @SneakyThrows
    public void test_cache_hit_refused_at_inflight_limit_by_default(boolean clusterMode) {
        ClientSideCache cache = ClientSideCache.builder().maxCacheKb(1024L).entryTtlMs(60000L).build();
        assertCachedGetAtInflightLimit(clusterMode, cache, false);
    }

    /**
     * A server-assisted cache never answers on the calling thread, even with the fast path enabled
     * (an invalidation push could race the read), so its hits are refused at the in-flight limit.
     */
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    @SneakyThrows
    public void test_server_assisted_cache_hit_refused_at_inflight_limit(boolean clusterMode) {
        ClientSideCache cache =
                ClientSideCache.builder()
                        .maxCacheKb(1024L)
                        .entryTtlMs(60000L)
                        .enableMetrics(true)
                        .serverAssisted(true)
                        .fastPath(true)
                        .build();
        assertCachedGetAtInflightLimit(clusterMode, cache, false);
    }

    /**
     * Fills {@code cache} through one client, then GETs the key from a second client on the same
     * cache whose only in-flight slot is taken: the hit is served if {@code expectServed}, refused
     * otherwise.
     */
    @SneakyThrows
    private static void assertCachedGetAtInflightLimit(
            boolean clusterMode, ClientSideCache cache, boolean expectServed) {
        // Server-assisted caching needs RESP3, the default.
        // A reply completes before its in-flight slot is released, so the limited client sends
        // only the BLPOP. A second client on the same cache fills it.
        BaseClient filler =
                clusterMode
                        ? GlideClusterClient.createClient(
                                        commonClusterClientConfig().clientSideCache(cache).build())
                                .get()
                        : GlideClient.createClient(commonClientConfig().clientSideCache(cache).build()).get();
        try {
            BaseClient client =
                    clusterMode
                            ? GlideClusterClient.createClient(
                                            commonClusterClientConfig()
                                                    .clientSideCache(cache)
                                                    .inflightRequestsLimit(1)
                                                    .build())
                                    .get()
                            : GlideClient.createClient(
                                            commonClientConfig().clientSideCache(cache).inflightRequestsLimit(1).build())
                                    .get();
            try {
                String key = "inflight_key_" + getRandomString(10);
                assertEquals(OK, filler.set(key, "value").get());
                assertEquals("value", filler.get(key).get()); // miss, fills the shared cache
                if (cache.isServerAssisted()) {
                    // Tracking may not be active on every connection at once; polling needs metrics.
                    assertTrue(cache.isEnableMetrics(), "a server-assisted cache here needs metrics");
                    waitFor(
                            () -> {
                                assertEquals("value", filler.get(key).get());
                                return filler.getCacheHitRate().get() > 0;
                            },
                            "Expected the key to be cached");
                }

                // Hold the only in-flight slot.
                CompletableFuture<String[]> blocked = client.blpop(new String[] {key + ":list"}, 1);
                assertRefusedAtInflightLimit(() -> client.get(key + ":uncached").get());
                if (expectServed) {
                    assertEquals("value", client.get(key).get());
                } else {
                    assertRefusedAtInflightLimit(() -> client.get(key).get());
                }
                assertNull(blocked.get());
            } finally {
                client.close();
            }
        } finally {
            filler.close();
        }
    }

    private static void assertRefusedAtInflightLimit(Executable get) {
        ExecutionException rejected = assertThrows(ExecutionException.class, get);
        assertInstanceOf(RequestException.class, rejected.getCause());
        assertTrue(rejected.getCause().getMessage().contains("maximum inflight requests"));
    }

    /** The cache holds compressed bytes, so a cached GET must still return the original value. */
    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    @SneakyThrows
    public void test_cache_with_compression_returns_original_value(boolean clusterMode) {
        ClientSideCache cache =
                ClientSideCache.builder()
                        .maxCacheKb(1024L)
                        .entryTtlMs(60000L)
                        .enableMetrics(true)
                        .fastPath(true)
                        .build();
        CompressionConfiguration compression = CompressionConfiguration.builder().enabled(true).build();
        BaseClient client =
                clusterMode
                        ? GlideClusterClient.createClient(
                                        commonClusterClientConfig()
                                                .clientSideCache(cache)
                                                .compressionConfiguration(compression)
                                                .build())
                                .get()
                        : GlideClient.createClient(
                                        commonClientConfig()
                                                .clientSideCache(cache)
                                                .compressionConfiguration(compression)
                                                .build())
                                .get();
        try {
            String key = "compressed_key_" + getRandomString(10);
            StringBuilder value = new StringBuilder();
            for (int i = 0; i < 200; i++) {
                value.append("compressible-");
            }
            assertEquals(OK, client.set(key, value.toString()).get());

            assertEquals(value.toString(), client.get(key).get()); // miss
            assertEquals(value.toString(), client.get(key).get()); // hit
            // A binary GET skips the UTF-8 check, so only the compression decline keeps it
            // from returning the compressed bytes.
            assertArrayEquals(
                    gs(value.toString()).getBytes(), client.get(gs(key)).get().getBytes()); // hit
            assertEquals(2.0 / 3, client.getCacheHitRate().get(), 0.001);
        } finally {
            client.close();
        }
    }

    /**
     * Whether a cache with {@code fastPath(true)} can serve hits in this JVM: OpenTelemetry, once
     * another test class has initialized it, keeps every GET on the regular path.
     */
    private static boolean fastPathOn() {
        return !OpenTelemetry.isInitialized();
    }

    /** The value a call returns, or the class of the exception it fails with. */
    private static Object outcomeOf(Callable<?> call) {
        try {
            return call.call();
        } catch (ExecutionException e) {
            return e.getCause().getClass();
        } catch (Exception e) {
            return e.getClass();
        }
    }
}
