/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide;

import static glide.TestConfiguration.SERVER_VERSION;
import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static glide.api.BaseClient.OK;
import static glide.api.models.GlideString.gs;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import glide.api.models.GlideString;
import glide.api.models.commands.DelexOptions;
import glide.api.models.commands.GetExOptions;
import glide.api.models.commands.SetOptions;
import glide.api.models.configuration.CompressionBackend;
import glide.api.models.configuration.CompressionConfiguration;
import glide.api.models.exceptions.ConfigurationError;
import glide.api.models.exceptions.RequestException;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Random;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.function.Function;
import java.util.stream.Stream;
import lombok.SneakyThrows;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.Arguments;
import org.junit.jupiter.params.provider.MethodSource;
import org.junit.jupiter.params.provider.ValueSource;

@Timeout(35)
public class CompressionTests {

    // --- Data generation helpers ---

    private static final String COMPRESSIBLE_PATTERN;

    static {
        StringBuilder sb = new StringBuilder(30);
        for (int i = 0; i < 10; i++) sb.append('A');
        for (int i = 0; i < 10; i++) sb.append('B');
        for (int i = 0; i < 10; i++) sb.append('C');
        COMPRESSIBLE_PATTERN = sb.toString();
    }

    private static String generateCompressibleText(int sizeBytes) {
        int repeats = (sizeBytes / COMPRESSIBLE_PATTERN.length()) + 1;
        StringBuilder sb = new StringBuilder(COMPRESSIBLE_PATTERN.length() * repeats);
        for (int i = 0; i < repeats; i++) sb.append(COMPRESSIBLE_PATTERN);
        return sb.substring(0, sizeBytes);
    }

    private static String generateBase64Data(int sizeBytes) {
        byte[] raw = new byte[sizeBytes / 2];
        new Random().nextBytes(raw);
        String encoded = Base64.getEncoder().encodeToString(raw);
        return encoded.length() > sizeBytes ? encoded.substring(0, sizeBytes) : encoded;
    }

    private static String randomKey(String prefix) {
        return prefix + "_" + UUID.randomUUID().toString().substring(0, 8);
    }

    // --- Stats helper ---

    private static long getStat(BaseClient client, String key) {
        return Long.parseLong(client.getStatistics().get(key));
    }

    // --- Client creation helpers ---

    @SneakyThrows
    private static GlideClient compressionClient() {
        return GlideClient.createClient(
                        commonClientConfig()
                                .compressionConfiguration(CompressionConfiguration.builder().enabled(true).build())
                                .build())
                .get();
    }

    @SneakyThrows
    private static GlideClusterClient compressionClusterClient() {
        return GlideClusterClient.createClient(
                        commonClusterClientConfig()
                                .compressionConfiguration(CompressionConfiguration.builder().enabled(true).build())
                                .build())
                .get();
    }

    @SneakyThrows
    private static GlideClient compressionClientWithBackend(CompressionBackend backend) {
        return GlideClient.createClient(
                        commonClientConfig()
                                .compressionConfiguration(
                                        CompressionConfiguration.builder().enabled(true).backend(backend).build())
                                .build())
                .get();
    }

    // --- Common assertion: set value, verify get, verify compression stat increased ---

    @SneakyThrows
    private void assertCompressedSetGet(BaseClient client, String prefix, String value) {
        String key = randomKey(prefix);
        long before = getStat(client, "total_values_compressed");

        assertEquals(OK, client.set(key, value).get());
        assertEquals(value, client.get(key).get());

        assertTrue(
                getStat(client, "total_values_compressed") > before,
                "Compression should be applied for " + prefix);

        client.del(new String[] {key}).get();
    }

    // --- Provider methods ---

    static Stream<Arguments> getCompressionClients() {
        return Stream.of(Arguments.of(compressionClient()), Arguments.of(compressionClusterClient()));
    }

    // ============================================================================
    // Basic Compression Tests
    // ============================================================================

    @SneakyThrows
    @ParameterizedTest
    @MethodSource("getCompressionClients")
    public void compression_basic_set_get(BaseClient client) {
        try {
            for (int size : new int[] {512, 1024, 10240}) {
                assertCompressedSetGet(client, "test_compression_" + size, generateCompressibleText(size));
            }
        } finally {
            client.close();
        }
    }

    // ============================================================================
    // Min Size Threshold Tests
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_min_size_threshold() {
        try (GlideClient client = compressionClient()) {
            long initialSkipped = getStat(client, "compression_skipped_count");
            long initialCompressed = getStat(client, "total_values_compressed");

            // Values below default threshold (64 bytes) should be skipped
            for (int size : new int[] {32, 48, 63}) {
                String key = randomKey("below_threshold_" + size);
                assertEquals(OK, client.set(key, generateCompressibleText(size)).get());

                assertTrue(
                        getStat(client, "compression_skipped_count") > initialSkipped,
                        "Size " + size + ": should be skipped");
                assertEquals(
                        initialCompressed,
                        getStat(client, "total_values_compressed"),
                        "Size " + size + ": should not be compressed");

                initialSkipped = getStat(client, "compression_skipped_count");
                client.del(new String[] {key}).get();
            }

            // Values at/above threshold should be compressed
            for (int size : new int[] {64, 128, 256}) {
                String key = randomKey("above_threshold_" + size);
                assertEquals(OK, client.set(key, generateCompressibleText(size)).get());

                assertTrue(
                        getStat(client, "total_values_compressed") > initialCompressed,
                        "Size " + size + ": should be compressed");

                initialCompressed = getStat(client, "total_values_compressed");
                client.del(new String[] {key}).get();
            }
        }
    }

    // ============================================================================
    // Disabled By Default Test
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_disabled_by_default() {
        try (GlideClient client = GlideClient.createClient(commonClientConfig().build()).get()) {
            long initialCompressed = getStat(client, "total_values_compressed");
            long initialSkipped = getStat(client, "compression_skipped_count");

            for (int size : new int[] {64, 1024, 10240}) {
                String key = randomKey("no_compression_" + size);
                assertEquals(OK, client.set(key, generateCompressibleText(size)).get());

                assertEquals(
                        initialCompressed,
                        getStat(client, "total_values_compressed"),
                        "No compression when disabled. Size: " + size);
                assertEquals(
                        initialSkipped,
                        getStat(client, "compression_skipped_count"),
                        "Compression not attempted when disabled. Size: " + size);

                client.del(new String[] {key}).get();
            }
        }
    }

    // ============================================================================
    // Backend Tests
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_zstd_backend() {
        try (GlideClient client = compressionClientWithBackend(CompressionBackend.ZSTD)) {
            assertCompressedSetGet(client, "zstd_test", generateCompressibleText(1024));
        }
    }

    @SneakyThrows
    @Test
    public void compression_lz4_backend() {
        try (GlideClient client = compressionClientWithBackend(CompressionBackend.LZ4)) {
            assertCompressedSetGet(client, "lz4_test", generateCompressibleText(1024));
        }
    }

    // ============================================================================
    // Data Type Tests
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_data_types() {
        try (GlideClient client = compressionClient()) {
            assertCompressedSetGet(client, "compressible", generateCompressibleText(1024));
            assertCompressedSetGet(client, "base64", generateBase64Data(1024));
        }
    }

    // ============================================================================
    // Cross-Client Compatibility Tests
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_cross_client_read() {
        try (GlideClient compressedClient = compressionClient();
                GlideClient plainClient = GlideClient.createClient(commonClientConfig().build()).get()) {

            String key = randomKey("cross_client");
            String value = generateCompressibleText(1024);

            // Write with plain client, read with compressed client
            assertEquals(OK, plainClient.set(key, value).get());
            assertEquals(value, compressedClient.get(key).get());

            plainClient.del(new String[] {key}).get();
        }
    }

    // ============================================================================
    // Statistics Tests
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_statistics() {
        try (GlideClient client = compressionClient()) {
            long originalBytesBefore = getStat(client, "total_original_bytes");
            long compressedBytesBefore = getStat(client, "total_bytes_compressed");

            String key = randomKey("stats_test");
            assertEquals(OK, client.set(key, generateCompressibleText(1024)).get());

            long originalBytes = getStat(client, "total_original_bytes") - originalBytesBefore;
            long compressedBytes = getStat(client, "total_bytes_compressed") - compressedBytesBefore;

            assertTrue(compressedBytes > 0, "Should have compressed bytes");
            assertTrue(compressedBytes < originalBytes, "Compressed should be < original");

            client.del(new String[] {key}).get();
        }
    }

    // ============================================================================
    // Configuration Validation Tests
    // ============================================================================

    @Test
    public void compression_config_invalid_min_size() {
        assertThrows(
                ConfigurationError.class,
                () -> CompressionConfiguration.builder().minCompressionSize(3).build());
    }

    @Test
    public void compression_config_defaults() {
        CompressionConfiguration config = CompressionConfiguration.builder().build();
        assertTrue(config.isEnabled());
        assertEquals(CompressionBackend.ZSTD, config.getBackend());
        assertEquals(64, config.getMinCompressionSize());
    }

    @Test
    public void compression_config_custom_values() {
        CompressionConfiguration config =
                CompressionConfiguration.builder()
                        .enabled(true)
                        .backend(CompressionBackend.LZ4)
                        .compressionLevel(5)
                        .minCompressionSize(128)
                        .build();
        assertTrue(config.isEnabled());
        assertEquals(CompressionBackend.LZ4, config.getBackend());
        assertEquals(5, (int) config.getCompressionLevel());
        assertEquals(128, config.getMinCompressionSize());
    }

    // ============================================================================
    // Supported Commands Tests
    // ============================================================================

    @SneakyThrows
    @ParameterizedTest
    @MethodSource("getCompressionClients")
    public void compression_mset_mget(BaseClient client) {
        try {
            String key1 = randomKey("{mset_test}_1");
            String key2 = randomKey("{mset_test}_2");
            String key3 = randomKey("{mset_test}_3");
            String value = generateCompressibleText(1024);

            long before = getStat(client, "total_values_compressed");

            // MSET should compress values
            Map<String, String> keyValueMap = new LinkedHashMap<>();
            keyValueMap.put(key1, value);
            keyValueMap.put(key2, value);
            keyValueMap.put(key3, value);
            assertEquals(OK, client.mset(keyValueMap).get());

            assertTrue(
                    getStat(client, "total_values_compressed") >= before + 3,
                    "MSET should compress all values");

            // MGET should decompress values
            String[] retrieved = client.mget(new String[] {key1, key2, key3}).get();
            assertEquals(3, retrieved.length);
            assertEquals(value, retrieved[0]);
            assertEquals(value, retrieved[1]);
            assertEquals(value, retrieved[2]);

            client.del(new String[] {key1, key2, key3}).get();
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @MethodSource("getCompressionClients")
    public void compression_msetnx(BaseClient client) {
        try {
            String key1 = randomKey("{msetnx_test}_1");
            String key2 = randomKey("{msetnx_test}_2");
            String value = generateCompressibleText(1024);

            long before = getStat(client, "total_values_compressed");

            // MSETNX should compress values
            Map<String, String> keyValueMap = new LinkedHashMap<>();
            keyValueMap.put(key1, value);
            keyValueMap.put(key2, value);
            assertTrue(client.msetnx(keyValueMap).get(), "MSETNX should succeed for new keys");

            assertTrue(
                    getStat(client, "total_values_compressed") >= before + 2,
                    "MSETNX should compress all values");

            // Verify values can be retrieved and decompressed
            assertEquals(value, client.get(key1).get());
            assertEquals(value, client.get(key2).get());

            client.del(new String[] {key1, key2}).get();
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @MethodSource("getCompressionClients")
    public void compression_getex(BaseClient client) {
        try {
            String key = randomKey("getex_test");
            String value = generateCompressibleText(1024);

            // Set value (should be compressed)
            long compressBefore = getStat(client, "total_values_compressed");
            assertEquals(OK, client.set(key, value).get());
            assertTrue(
                    getStat(client, "total_values_compressed") > compressBefore, "SET should compress value");

            // GETEX should decompress value
            long decompressBefore = getStat(client, "total_values_decompressed");
            String retrieved = client.getex(key, GetExOptions.Seconds(10L)).get();
            assertEquals(value, retrieved);
            assertTrue(
                    getStat(client, "total_values_decompressed") > decompressBefore,
                    "GETEX should decompress value");

            // Verify TTL was set
            long ttl = client.ttl(key).get();
            assertTrue(ttl > 0 && ttl <= 10, "TTL should be set");

            client.del(new String[] {key}).get();
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @MethodSource("getCompressionClients")
    public void compression_getdel(BaseClient client) {
        try {
            String key = randomKey("getdel_test");
            String value = generateCompressibleText(1024);

            // Set value (should be compressed)
            long compressBefore = getStat(client, "total_values_compressed");
            assertEquals(OK, client.set(key, value).get());
            assertTrue(
                    getStat(client, "total_values_compressed") > compressBefore, "SET should compress value");

            // GETDEL should decompress value and delete key
            long decompressBefore = getStat(client, "total_values_decompressed");
            String retrieved = client.getdel(key).get();
            assertEquals(value, retrieved);
            assertTrue(
                    getStat(client, "total_values_decompressed") > decompressBefore,
                    "GETDEL should decompress value");

            // Verify key was deleted
            assertEquals(null, client.get(key).get());
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @Test
    public void compression_setex_via_custom_command() {
        try (GlideClient client = compressionClient()) {
            String key = randomKey("setex_test");
            String value = generateCompressibleText(1024);

            long before = getStat(client, "total_values_compressed");

            // SETEX via custom command should compress value
            assertEquals(OK, client.customCommand(new String[] {"SETEX", key, "10", value}).get());

            assertTrue(
                    getStat(client, "total_values_compressed") > before, "SETEX should compress value");

            // Verify value can be retrieved and decompressed
            assertEquals(value, client.get(key).get());

            // Verify TTL was set
            long ttl = client.ttl(key).get();
            assertTrue(ttl > 0 && ttl <= 10, "TTL should be set");

            client.del(new String[] {key}).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_psetex_via_custom_command() {
        try (GlideClient client = compressionClient()) {
            String key = randomKey("psetex_test");
            String value = generateCompressibleText(1024);

            long before = getStat(client, "total_values_compressed");

            // PSETEX via custom command should compress value
            assertEquals(OK, client.customCommand(new String[] {"PSETEX", key, "10000", value}).get());

            assertTrue(
                    getStat(client, "total_values_compressed") > before, "PSETEX should compress value");

            // Verify value can be retrieved and decompressed
            assertEquals(value, client.get(key).get());

            client.del(new String[] {key}).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_setnx_via_custom_command() {
        try (GlideClient client = compressionClient()) {
            String key = randomKey("setnx_test");
            String value = generateCompressibleText(1024);

            // Ensure key doesn't exist
            client.del(new String[] {key}).get();

            long before = getStat(client, "total_values_compressed");

            // SETNX via custom command should compress value
            assertEquals(1L, client.customCommand(new String[] {"SETNX", key, value}).get());

            assertTrue(
                    getStat(client, "total_values_compressed") > before, "SETNX should compress value");

            // Verify value can be retrieved and decompressed
            assertEquals(value, client.get(key).get());

            client.del(new String[] {key}).get();
        }
    }

    // ============================================================================
    // Incompatible Commands Tests
    // ============================================================================

    /**
     * Commands that are incompatible with compression, called on a key that does not need to exist.
     */
    static Stream<Arguments> getIncompatibleCommands() {
        DelexOptions delexIfEqualTo = DelexOptions.onlyIfEqualTo("10");
        SetOptions setIfEqualTo = SetOptions.builder().conditionalSetOnlyIfEqualTo("10").build();
        SetOptions setIfNotEqualTo = SetOptions.builder().conditionalSetOnlyIfNotEqualTo("20").build();

        return Stream.of(
                        incompatible("append", c -> c.append("key", "0")),
                        incompatible("bitcount", c -> c.bitcount("key")),
                        incompatible("bitpos", c -> c.bitpos("key", 1)),
                        incompatible("decr", c -> c.decr("key")),
                        incompatible("decrby", c -> c.decrBy("key", 5)),
                        incompatible("delex", c -> c.delex("key", delexIfEqualTo)),
                        incompatible("delifeq", c -> c.delifeq("key", "10")),
                        incompatible("getbit", c -> c.getbit("key", 0)),
                        incompatible("getrange", c -> c.getrange("key", 0, 0)),
                        incompatible("incr", c -> c.incr("key")),
                        incompatible("incrby", c -> c.incrBy("key", 5)),
                        incompatible("incrbyfloat", c -> c.incrByFloat("key", 0.5)),
                        incompatible("set_ifeq", c -> c.set("key", "20", setIfEqualTo)),
                        incompatible("set_ifne", c -> c.set("key", "20", setIfNotEqualTo)),
                        incompatible("setbit", c -> c.setbit("key", 0, 1)),
                        incompatible("setrange", c -> c.setrange("key", 1, "5")),
                        incompatible("strlen", c -> c.strlen("key")))
                .flatMap(
                        command ->
                                Stream.of(false, true)
                                        .map(clusterMode -> Arguments.of(clusterMode, command[0], command[1])));
    }

    private static Object[] incompatible(
            String name, Function<BaseClient, CompletableFuture<?>> command) {
        return new Object[] {name, command};
    }

    @SneakyThrows
    @ParameterizedTest(name = "{1} clusterMode={0}")
    @MethodSource("getIncompatibleCommands")
    public void compression_incompatible_command(
            boolean clusterMode, String name, Function<BaseClient, CompletableFuture<?>> command) {
        try (BaseClient client = clusterMode ? compressionClusterClient() : compressionClient()) {
            Throwable cause =
                    assertThrows(ExecutionException.class, () -> command.apply(client).get()).getCause();
            assertTrue(cause instanceof RequestException, "Should throw RequestException");
            assertTrue(
                    cause.getMessage().toLowerCase().contains("incompatible with compression"),
                    "Error should mention incompatibility with compression");
        }
    }

    private static CompletableFuture<?> customCommand(BaseClient client, String[] args) {
        return client instanceof GlideClusterClient
                ? ((GlideClusterClient) client).customCommand(args)
                : ((GlideClient) client).customCommand(args);
    }

    @SneakyThrows
    @ParameterizedTest(name = "clusterMode={0}")
    @ValueSource(booleans = {false, true})
    public void compression_increx_custom_command_rejected(boolean clusterMode) {
        // INCREX has no typed wrapper yet (#7060), so it is sent as a custom command.
        String[] args = {"INCREX", "key"};
        try (BaseClient client = clusterMode ? compressionClusterClient() : compressionClient()) {
            Throwable cause =
                    assertThrows(ExecutionException.class, () -> customCommand(client, args).get())
                            .getCause();
            assertTrue(cause instanceof RequestException, "Should throw RequestException");
            assertTrue(
                    cause.getMessage().toLowerCase().contains("incompatible with compression"),
                    "Error should mention incompatibility with compression");
            assertTrue(cause.getMessage().contains("INCREX"), "Error should name the command");
        }
    }

    @SneakyThrows
    @Test
    public void compression_incompatible_commands_work_without_compression() {
        try (GlideClient client = GlideClient.createClient(commonClientConfig().build()).get()) {
            String key = randomKey("no_compression_test");

            // All these commands should work without compression.
            // Each command runs against the key set to "10".

            // APPEND
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(3L, client.append(key, "0").get());

            // BITCOUNT
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(5L, client.bitcount(key).get());

            // BITPOS
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(2L, client.bitpos(key, 1).get());

            // DECR
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(9L, client.decr(key).get());

            // DECRBY
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(5L, client.decrBy(key, 5).get());

            // GETBIT
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(0L, client.getbit(key, 0).get());

            // GETRANGE
            assertEquals(OK, client.set(key, "10").get());
            assertEquals("1", client.getrange(key, 0, 0).get());

            // INCR
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(11L, client.incr(key).get());

            // INCRBY
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(15L, client.incrBy(key, 5).get());

            // INCRBYFLOAT
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(10.5, client.incrByFloat(key, 0.5).get());

            // SETBIT
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(0L, client.setbit(key, 0, 1).get());

            // SETRANGE
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(2L, client.setrange(key, 1, "5").get());

            // STRLEN
            assertEquals(OK, client.set(key, "10").get());
            assertEquals(2L, client.strlen(key).get());

            if (SERVER_VERSION.isGreaterThanOrEqualTo("8.1.0")) {
                // SET with IFEQ
                assertEquals(OK, client.set(key, "10").get());
                SetOptions options = SetOptions.builder().conditionalSetOnlyIfEqualTo("10").build();
                assertEquals(OK, client.set(key, "20", options).get());
            }

            if (SERVER_VERSION.isGreaterThanOrEqualTo("9.0.0")) {
                // DELIFEQ
                assertEquals(OK, client.set(key, "10").get());
                assertTrue(client.delifeq(key, "10").get());
            }

            if (SERVER_VERSION.isGreaterThanOrEqualTo("9.2.0")) {
                // DELEX
                assertEquals(OK, client.set(key, "10").get());
                assertTrue(client.delex(key, DelexOptions.onlyIfEqualTo("10")).get());

                // SET with IFNE
                assertEquals(OK, client.set(key, "10").get());
                SetOptions options = SetOptions.builder().conditionalSetOnlyIfNotEqualTo("20").build();
                assertEquals(OK, client.set(key, "20", options).get());
            }

            client.del(new String[] {key}).get();
        }
    }

    // ============================================================================
    // Batch/Pipeline Compression Tests
    // ============================================================================

    @SneakyThrows
    @Test
    public void compression_batch_set_get() {
        try (GlideClient client = compressionClient()) {
            int numKeys = 100;
            String keyPrefix = randomKey("batch_test");
            String value = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build batch with SET commands (non-atomic pipeline)
            glide.api.models.Batch batch = new glide.api.models.Batch(false);
            String[] keys = new String[numKeys];
            for (int i = 0; i < numKeys; i++) {
                keys[i] = keyPrefix + "_" + i;
                batch.set(keys[i], value);
            }

            // Execute batch
            Object[] results = client.exec(batch, true).get();
            assertEquals(numKeys, results.length);
            for (Object result : results) {
                assertEquals(OK, result);
            }

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= numKeys,
                    "All " + numKeys + " values should be compressed in batch, got " + compressedCount);

            // Build batch with GET commands
            glide.api.models.Batch getBatch = new glide.api.models.Batch(false);
            for (String key : keys) {
                getBatch.get(key);
            }

            // Execute GET batch
            Object[] getResults = client.exec(getBatch, true).get();
            assertEquals(numKeys, getResults.length);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= numKeys,
                    "All " + numKeys + " values should be decompressed in batch, got " + decompressedCount);

            // Verify all values are correct
            for (Object result : getResults) {
                assertEquals(value, result);
            }

            // Cleanup
            client.del(keys).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_batch_mixed_commands() {
        try (GlideClient client = compressionClient()) {
            String key1 = randomKey("batch_mixed_1");
            String key2 = randomKey("batch_mixed_2");
            String key3 = randomKey("batch_mixed_3");
            String value = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build batch with mixed SET and GET commands (non-atomic pipeline)
            glide.api.models.Batch batch = new glide.api.models.Batch(false);
            batch.set(key1, value);
            batch.set(key2, value);
            batch.set(key3, value);
            batch.get(key1);
            batch.get(key2);
            batch.get(key3);

            // Execute batch
            Object[] results = client.exec(batch, true).get();
            assertEquals(6, results.length);

            // Verify SET results
            assertEquals(OK, results[0]);
            assertEquals(OK, results[1]);
            assertEquals(OK, results[2]);

            // Verify GET results (decompressed)
            assertEquals(value, results[3]);
            assertEquals(value, results[4]);
            assertEquals(value, results[5]);

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= 3, "All 3 SET values should be compressed, got " + compressedCount);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= 3,
                    "All 3 GET values should be decompressed, got " + decompressedCount);

            // Cleanup
            client.del(new String[] {key1, key2, key3}).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_cluster_batch_set_get() {
        try (GlideClusterClient client = compressionClusterClient()) {
            int numKeys = 50;
            String keyPrefix = randomKey("{cluster_batch_test}");
            String value = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build batch with SET commands (non-atomic pipeline, using hash tag for same slot)
            glide.api.models.ClusterBatch batch = new glide.api.models.ClusterBatch(false);
            String[] keys = new String[numKeys];
            for (int i = 0; i < numKeys; i++) {
                keys[i] = keyPrefix + "_" + i;
                batch.set(keys[i], value);
            }

            // Execute batch
            Object[] results = client.exec(batch, true).get();
            assertEquals(numKeys, results.length);
            for (Object result : results) {
                assertEquals(OK, result);
            }

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= numKeys,
                    "Cluster: All "
                            + numKeys
                            + " values should be compressed in batch, got "
                            + compressedCount);

            // Build batch with GET commands
            glide.api.models.ClusterBatch getBatch = new glide.api.models.ClusterBatch(false);
            for (String key : keys) {
                getBatch.get(key);
            }

            // Execute GET batch
            Object[] getResults = client.exec(getBatch, true).get();
            assertEquals(numKeys, getResults.length);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= numKeys,
                    "Cluster: All "
                            + numKeys
                            + " values should be decompressed in batch, got "
                            + decompressedCount);

            // Verify all values are correct
            for (Object result : getResults) {
                assertEquals(value, result);
            }

            // Cleanup
            client.del(keys).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_transaction_set_get() {
        try (GlideClient client = compressionClient()) {
            String key1 = randomKey("tx_test_1");
            String key2 = randomKey("tx_test_2");
            String key3 = randomKey("tx_test_3");
            String value = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build atomic batch (transaction) with SET commands
            glide.api.models.Batch tx = new glide.api.models.Batch(true);
            tx.set(key1, value);
            tx.set(key2, value);
            tx.set(key3, value);
            tx.get(key1);
            tx.get(key2);
            tx.get(key3);

            // Execute transaction
            Object[] results = client.exec(tx, true).get();
            assertEquals(6, results.length);

            // Verify SET results
            assertEquals(OK, results[0]);
            assertEquals(OK, results[1]);
            assertEquals(OK, results[2]);

            // Verify GET results (decompressed)
            assertEquals(value, results[3]);
            assertEquals(value, results[4]);
            assertEquals(value, results[5]);

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= 3,
                    "Transaction: All 3 SET values should be compressed, got " + compressedCount);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= 3,
                    "Transaction: All 3 GET values should be decompressed, got " + decompressedCount);

            // Cleanup
            client.del(new String[] {key1, key2, key3}).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_batch_mset_mget() {
        try (GlideClient client = compressionClient()) {
            String keyPrefix = randomKey("{batch_mset_mget}");
            String key1 = keyPrefix + "_1";
            String key2 = keyPrefix + "_2";
            String key3 = keyPrefix + "_3";
            String value1 = generateCompressibleText(1024);
            String value2 = generateCompressibleText(1024);
            String value3 = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build batch with MSET and MGET commands
            glide.api.models.Batch batch = new glide.api.models.Batch(false);
            Map<String, String> keyValueMap = new LinkedHashMap<>();
            keyValueMap.put(key1, value1);
            keyValueMap.put(key2, value2);
            keyValueMap.put(key3, value3);
            batch.mset(keyValueMap);
            batch.mget(new String[] {key1, key2, key3});

            // Execute batch
            Object[] results = client.exec(batch, true).get();
            assertEquals(2, results.length);

            // Verify MSET result
            assertEquals(OK, results[0]);

            // Verify MGET results (decompressed)
            Object[] mgetResults = (Object[]) results[1];
            assertEquals(3, mgetResults.length);
            assertEquals(value1, mgetResults[0]);
            assertEquals(value2, mgetResults[1]);
            assertEquals(value3, mgetResults[2]);

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= 3, "Batch MSET should compress all 3 values, got " + compressedCount);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= 3,
                    "Batch MGET should decompress all 3 values, got " + decompressedCount);

            // Cleanup
            client.del(new String[] {key1, key2, key3}).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_cluster_batch_mset_mget() {
        try (GlideClusterClient client = compressionClusterClient()) {
            String keyPrefix = randomKey("{cluster_batch_mset_mget}");
            String key1 = keyPrefix + "_1";
            String key2 = keyPrefix + "_2";
            String key3 = keyPrefix + "_3";
            String value1 = generateCompressibleText(1024);
            String value2 = generateCompressibleText(1024);
            String value3 = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build cluster batch with MSET and MGET commands (using hash tag for same slot)
            glide.api.models.ClusterBatch batch = new glide.api.models.ClusterBatch(false);
            Map<String, String> keyValueMap = new LinkedHashMap<>();
            keyValueMap.put(key1, value1);
            keyValueMap.put(key2, value2);
            keyValueMap.put(key3, value3);
            batch.mset(keyValueMap);
            batch.mget(new String[] {key1, key2, key3});

            // Execute batch
            Object[] results = client.exec(batch, true).get();
            assertEquals(2, results.length);

            // Verify MSET result
            assertEquals(OK, results[0]);

            // Verify MGET results (decompressed)
            Object[] mgetResults = (Object[]) results[1];
            assertEquals(3, mgetResults.length);
            assertEquals(value1, mgetResults[0]);
            assertEquals(value2, mgetResults[1]);
            assertEquals(value3, mgetResults[2]);

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= 3,
                    "Cluster batch MSET should compress all 3 values, got " + compressedCount);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= 3,
                    "Cluster batch MGET should decompress all 3 values, got " + decompressedCount);

            // Cleanup
            client.del(new String[] {key1, key2, key3}).get();
        }
    }

    @SneakyThrows
    @Test
    public void compression_transaction_mset_mget() {
        try (GlideClient client = compressionClient()) {
            String keyPrefix = randomKey("{tx_mset_mget}");
            String key1 = keyPrefix + "_1";
            String key2 = keyPrefix + "_2";
            String key3 = keyPrefix + "_3";
            String value1 = generateCompressibleText(1024);
            String value2 = generateCompressibleText(1024);
            String value3 = generateCompressibleText(1024);

            long initialCompressed = getStat(client, "total_values_compressed");
            long initialDecompressed = getStat(client, "total_values_decompressed");

            // Build atomic batch (transaction) with MSET and MGET commands
            glide.api.models.Batch tx = new glide.api.models.Batch(true);
            Map<String, String> keyValueMap = new LinkedHashMap<>();
            keyValueMap.put(key1, value1);
            keyValueMap.put(key2, value2);
            keyValueMap.put(key3, value3);
            tx.mset(keyValueMap);
            tx.mget(new String[] {key1, key2, key3});

            // Execute transaction
            Object[] results = client.exec(tx, true).get();
            assertEquals(2, results.length);

            // Verify MSET result
            assertEquals(OK, results[0]);

            // Verify MGET results (decompressed)
            Object[] mgetResults = (Object[]) results[1];
            assertEquals(3, mgetResults.length);
            assertEquals(value1, mgetResults[0]);
            assertEquals(value2, mgetResults[1]);
            assertEquals(value3, mgetResults[2]);

            // Verify compression happened
            long compressedCount = getStat(client, "total_values_compressed") - initialCompressed;
            assertTrue(
                    compressedCount >= 3,
                    "Transaction MSET should compress all 3 values, got " + compressedCount);

            // Verify decompression happened
            long decompressedCount = getStat(client, "total_values_decompressed") - initialDecompressed;
            assertTrue(
                    decompressedCount >= 3,
                    "Transaction MGET should decompress all 3 values, got " + decompressedCount);

            // Cleanup
            client.del(new String[] {key1, key2, key3}).get();
        }
    }

    // ============================================================================
    // Batch Decompression Per Element Tests
    // ============================================================================

    private static Stream<Arguments> batchModes() {
        return Stream.of(false, true)
                .flatMap(
                        clusterMode -> Stream.of(false, true).map(atomic -> Arguments.of(clusterMode, atomic)));
    }

    @SneakyThrows
    private static BaseClient clientWithCompression(
            boolean clusterMode, CompressionConfiguration compression) {
        return clusterMode
                ? GlideClusterClient.createClient(
                                commonClusterClientConfig().compressionConfiguration(compression).build())
                        .get()
                : GlideClient.createClient(
                                commonClientConfig().compressionConfiguration(compression).build())
                        .get();
    }

    @SneakyThrows
    private static BaseClient plainClient(boolean clusterMode) {
        return clusterMode
                ? GlideClusterClient.createClient(commonClusterClientConfig().build()).get()
                : GlideClient.createClient(commonClientConfig().build()).get();
    }

    @SneakyThrows
    private static Object[] execGets(BaseClient client, boolean atomic, GlideString... keys) {
        if (client instanceof GlideClusterClient) {
            glide.api.models.ClusterBatch batch =
                    new glide.api.models.ClusterBatch(atomic).withBinaryOutput();
            for (GlideString key : keys) batch.get(key);
            return ((GlideClusterClient) client).exec(batch, true).get();
        }
        glide.api.models.Batch batch = new glide.api.models.Batch(atomic).withBinaryOutput();
        for (GlideString key : keys) batch.get(key);
        return ((GlideClient) client).exec(batch, true).get();
    }

    /** Names a real backend so the decoder runs, on a payload it rejects. */
    private static final byte[] HEADER_SHAPED_PLAIN = {
        0x00, 0x01, 0x02, 0x00, 0x01, 'z', 'z', 'z', 'z'
    };

    @SneakyThrows
    @ParameterizedTest(name = "clusterMode={0} atomic={1}")
    @MethodSource("batchModes")
    public void compression_batch_surfaces_size_limit(boolean clusterMode, boolean atomic) {
        CompressionConfiguration unlimited = CompressionConfiguration.builder().enabled(true).build();
        CompressionConfiguration limited =
                CompressionConfiguration.builder().enabled(true).maxDecompressedSize(100L).build();
        try (BaseClient writer = clientWithCompression(clusterMode, unlimited);
                BaseClient reader = clientWithCompression(clusterMode, limited)) {
            String key = randomKey("{batch_limit}");
            assertEquals(OK, writer.set(key, generateCompressibleText(10_000)).get());

            Throwable cause =
                    assertThrows(ExecutionException.class, () -> execGets(reader, atomic, gs(key)))
                            .getCause();
            assertTrue(cause instanceof RequestException, "Should throw RequestException, got " + cause);
            assertTrue(
                    cause.getMessage().toLowerCase().contains("size limit exceeded"),
                    "Error should name the size limit: " + cause.getMessage());

            writer.del(new String[] {key}).get();
        }
    }

    private static void assertSizeLimitException(Object result) {
        assertTrue(
                result instanceof RequestException,
                "Expected the size-limit error in place, got " + result);
        String message = ((RequestException) result).getMessage();
        assertTrue(
                message.toLowerCase().contains("size limit exceeded"),
                "Error should name the size limit: " + message);
    }

    @SneakyThrows
    @ParameterizedTest(name = "clusterMode={0} atomic={1}")
    @MethodSource("batchModes")
    public void compression_batch_without_raise_on_error_returns_size_limit_in_place(
            boolean clusterMode, boolean atomic) {
        CompressionConfiguration unlimited = CompressionConfiguration.builder().enabled(true).build();
        CompressionConfiguration limited =
                CompressionConfiguration.builder().enabled(true).maxDecompressedSize(100L).build();
        try (BaseClient writer = clientWithCompression(clusterMode, unlimited);
                BaseClient reader = clientWithCompression(clusterMode, limited)) {
            String tag = randomKey("{batch_no_raise") + "}";
            String bigKey = tag + "big";
            String markerKey = tag + "marker";
            assertEquals(OK, writer.set(bigKey, generateCompressibleText(10_000)).get());

            Object[] results;
            if (clusterMode) {
                glide.api.models.ClusterBatch batch = new glide.api.models.ClusterBatch(atomic);
                batch.set(markerKey, "written");
                batch.get(bigKey);
                batch.get(markerKey);
                batch.mget(new String[] {markerKey, bigKey});
                results = ((GlideClusterClient) reader).exec(batch, false).get();
            } else {
                glide.api.models.Batch batch = new glide.api.models.Batch(atomic);
                batch.set(markerKey, "written");
                batch.get(bigKey);
                batch.get(markerKey);
                batch.mget(new String[] {markerKey, bigKey});
                results = ((GlideClient) reader).exec(batch, false).get();
            }

            assertEquals(4, results.length);
            assertEquals(OK, results[0]);
            assertSizeLimitException(results[1]);
            assertEquals("written", results[2]);
            // An MGET reply fails as a whole, as the same MGET does outside a batch.
            assertSizeLimitException(results[3]);

            writer.del(new String[] {bigKey, markerKey}).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(name = "clusterMode={0} atomic={1}")
    @MethodSource("batchModes")
    public void compression_batch_keeps_header_shaped_neighbour(boolean clusterMode, boolean atomic) {
        CompressionConfiguration enabled = CompressionConfiguration.builder().enabled(true).build();
        try (BaseClient compressed = clientWithCompression(clusterMode, enabled);
                BaseClient plain = plainClient(clusterMode)) {
            String compressedKey = randomKey("{batch_collision}_compressed");
            String plainKey = randomKey("{batch_collision}_plain");
            String value = generateCompressibleText(1024);
            assertEquals(OK, compressed.set(compressedKey, value).get());
            assertEquals(OK, plain.set(gs(plainKey), gs(HEADER_SHAPED_PLAIN)).get());

            Object[] results = execGets(compressed, atomic, gs(compressedKey), gs(plainKey));
            assertEquals(gs(value), results[0]);
            assertEquals(gs(HEADER_SHAPED_PLAIN), results[1]);

            plain.del(new String[] {compressedKey, plainKey}).get();
        }
    }

    // --- Max Decompressed Size Tests ---

    @Test
    public void test_compression_config_default_max_decompressed_size() {
        CompressionConfiguration config = CompressionConfiguration.builder().build();
        // Default is null (use Rust default of 512MB)
        assertNull(config.getMaxDecompressedSize());
    }

    @Test
    public void test_compression_config_custom_max_decompressed_size() {
        long customSize = 100L * 1024 * 1024; // 100MB
        CompressionConfiguration config =
                CompressionConfiguration.builder().maxDecompressedSize(customSize).build();
        assertEquals(customSize, config.getMaxDecompressedSize());
    }

    @Test
    public void test_compression_config_null_max_decompressed_size_uses_rust_default() {
        CompressionConfiguration config =
                CompressionConfiguration.builder().maxDecompressedSize(null).build();
        assertNull(config.getMaxDecompressedSize());
    }

    @Test
    public void test_compression_config_max_decompressed_size_zero_throws() {
        assertThrows(
                ConfigurationError.class,
                () -> CompressionConfiguration.builder().maxDecompressedSize(0L).build());
    }

    @Test
    public void test_compression_config_max_decompressed_size_negative_throws() {
        assertThrows(
                ConfigurationError.class,
                () -> CompressionConfiguration.builder().maxDecompressedSize(-1L).build());
    }

    @SneakyThrows
    @Test
    public void test_client_with_custom_max_decompressed_size() {
        // Test that client can be created with custom max_decompressed_size
        try (GlideClient client =
                GlideClient.createClient(
                                commonClientConfig()
                                        .compressionConfiguration(
                                                CompressionConfiguration.builder()
                                                        .enabled(true)
                                                        .maxDecompressedSize(100L * 1024 * 1024) // 100MB
                                                        .build())
                                        .build())
                        .get()) {
            String key = randomKey("max_decomp_test");
            String value = generateCompressibleText(200);

            // Basic set/get should work
            assertEquals(OK, client.set(key, value).get());
            assertEquals(value, client.get(key).get());

            // Cleanup
            client.del(new String[] {key}).get();
        }
    }
}
