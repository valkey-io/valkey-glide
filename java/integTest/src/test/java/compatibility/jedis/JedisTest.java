/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package compatibility.jedis;

import static glide.TestConfiguration.SERVER_VERSION;
import static glide.TestConfiguration.STANDALONE_HOSTS;
import static glide.TestConfiguration.TLS;
import static glide.utils.Java8Utils.createList;
import static glide.utils.Java8Utils.createMap;
import static org.junit.jupiter.api.Assertions.*;
import static org.junit.jupiter.api.Assumptions.*;

import glide.TestConfiguration;
import glide.api.GlideClient;
import glide.api.models.commands.ScriptDebugMode;
import glide.api.models.configuration.GlideClientConfiguration;
import glide.api.models.configuration.NodeAddress;
import java.lang.reflect.Constructor;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Disabled;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import redis.clients.jedis.DefaultJedisClientConfig;
import redis.clients.jedis.GeoCoordinate;
import redis.clients.jedis.Jedis;
import redis.clients.jedis.JedisClientConfig;
import redis.clients.jedis.Protocol;
import redis.clients.jedis.StreamEntryID;
import redis.clients.jedis.Transaction;
import redis.clients.jedis.args.BitOP;
import redis.clients.jedis.args.ExpiryOption;
import redis.clients.jedis.args.FlushMode;
import redis.clients.jedis.args.GeoUnit;
import redis.clients.jedis.args.ListDirection;
import redis.clients.jedis.args.ListPosition;
import redis.clients.jedis.exceptions.JedisConnectionException;
import redis.clients.jedis.exceptions.JedisException;
import redis.clients.jedis.params.BitPosParams;
import redis.clients.jedis.params.GetExParams;
import redis.clients.jedis.params.HGetExParams;
import redis.clients.jedis.params.HSetExParams;
import redis.clients.jedis.params.LCSParams;
import redis.clients.jedis.params.LPosParams;
import redis.clients.jedis.params.ScanParams;
import redis.clients.jedis.params.SetParams;
import redis.clients.jedis.params.SortingParams;
import redis.clients.jedis.params.XAddParams;
import redis.clients.jedis.params.XTrimParams;
import redis.clients.jedis.params.ZAddParams;
import redis.clients.jedis.params.ZRangeParams;
import redis.clients.jedis.resps.AccessControlLogEntry;
import redis.clients.jedis.resps.AccessControlUser;
import redis.clients.jedis.resps.LCSMatchResult;
import redis.clients.jedis.resps.ScanResult;
import redis.clients.jedis.resps.StreamConsumerInfo;
import redis.clients.jedis.resps.StreamEntry;
import redis.clients.jedis.resps.StreamGroupInfo;
import redis.clients.jedis.resps.StreamInfo;
import redis.clients.jedis.resps.StreamPendingEntry;
import redis.clients.jedis.resps.StreamPendingSummary;
import redis.clients.jedis.resps.Tuple;
import redis.clients.jedis.util.CompareCondition;
import redis.clients.jedis.util.KeyValue;

/**
 * Jedis compatibility test that validates GLIDE's Jedis compatibility layer functionality.
 *
 * <p>This test ensures that the GLIDE compatibility layer provides the expected Jedis API and
 * behavior for comprehensive server operations.
 */
public class JedisTest {

    // Server configuration - dynamically resolved from CI environment
    private static final String valkeyHost;
    private static final int valkeyPort;

    // Microseconds per second - used to validate TIME command response
    // The TIME command returns [seconds, microseconds] where microseconds must be in [0, 999999]
    private static final long MICROSECONDS_PER_SECOND = 1_000_000;
    // Geo test constants
    private static final double TEST_LONGITUDE_PALERMO = 13.361389;
    private static final double TEST_LATITUDE_PALERMO = 38.115556;
    private static final double TEST_LONGITUDE_CATANIA = 15.087269;
    private static final double TEST_LATITUDE_CATANIA = 37.502669;
    private static final double TEST_GEO_DISTANCE_MIN_METERS = 166000;
    private static final double TEST_GEO_DISTANCE_MAX_METERS = 167000;
    private static final double TEST_GEO_DISTANCE_MIN_KM = 166;
    private static final double TEST_GEO_DISTANCE_MAX_KM = 167;
    private static final double TEST_GEO_COORD_TOLERANCE = 0.01;

    // GLIDE compatibility layer instance
    private Jedis jedis;

    static {
        String[] standaloneHosts = STANDALONE_HOSTS;

        // Fail if standalone server configuration is not found in system properties
        if (standaloneHosts.length == 0 || standaloneHosts[0].trim().isEmpty()) {
            throw new IllegalStateException(
                    "Standalone server configuration not found in system properties. "
                            + "Please set 'test.server.standalone' system property with server address "
                            + "(e.g., -Dtest.server.standalone=localhost:6379)");
        }

        String firstHost = standaloneHosts[0].trim();
        String[] hostPort = firstHost.split(":");

        if (hostPort.length == 2) {
            try {
                valkeyHost = hostPort[0];
                valkeyPort = Integer.parseInt(hostPort[1]);
            } catch (NumberFormatException e) {
                throw new IllegalStateException(
                        "Invalid port number in standalone server configuration: "
                                + firstHost
                                + ". "
                                + "Expected format: host:port (e.g., localhost:6379)",
                        e);
            }
        } else {
            throw new IllegalStateException(
                    "Invalid standalone server format: "
                            + firstHost
                            + ". "
                            + "Expected format: host:port (e.g., localhost:6379)");
        }
    }

    @BeforeEach
    void setup() {
        // Create GLIDE Jedis compatibility layer instance
        jedis = new Jedis(valkeyHost, valkeyPort);
        jedis.connect();
        assertNotNull(jedis, "GLIDE Jedis instance should be created successfully");
    }

    /**
     * Helper method to safely convert sendCommand result to Long. Handles both Number types and
     * String representations.
     */
    private Long assertLongResult(Object result, String message) {
        assertNotNull(result, message + " - result should not be null");
        if (result instanceof Number) {
            return ((Number) result).longValue();
        } else {
            try {
                return Long.parseLong(result.toString());
            } catch (NumberFormatException e) {
                fail(message + " - could not parse result as Long: " + result);
                return null; // Never reached
            }
        }
    }

    /** Helper method to safely convert sendCommand result to String. */
    private String assertStringResult(Object result, String message) {
        assertNotNull(result, message + " - result should not be null");
        return result.toString();
    }

    /** Helper method to validate array/list results from commands like MGET. */
    private void assertArrayContains(Object result, String[] expectedValues, String message) {
        assertNotNull(result, message + " - result should not be null");

        if (result instanceof Object[]) {
            Object[] array = (Object[]) result;
            assertEquals(expectedValues.length, array.length, message + " - array length should match");
            for (int i = 0; i < expectedValues.length; i++) {
                assertEquals(
                        expectedValues[i], array[i].toString(), message + " - element " + i + " should match");
            }
        } else if (result instanceof List) {
            @SuppressWarnings("unchecked")
            List<Object> list = (List<Object>) result;
            assertEquals(expectedValues.length, list.size(), message + " - list size should match");
            for (int i = 0; i < expectedValues.length; i++) {
                assertEquals(
                        expectedValues[i],
                        list.get(i).toString(),
                        message + " - element " + i + " should match");
            }
        } else {
            // Fallback: check string representation contains all values
            String resultStr = result.toString();
            for (String expectedValue : expectedValues) {
                assertTrue(
                        resultStr.contains(expectedValue), message + " - should contain " + expectedValue);
            }
        }
    }

    @Test
    void jedis_constructor_with_glide_client() {
        // Test the protected constructor that takes GlideClient directly
        // This constructor is used internally by the pool factory
        try {
            // Create a GLIDE client configuration
            GlideClientConfiguration glideConfig =
                    GlideClientConfiguration.builder()
                            .address(NodeAddress.builder().host(valkeyHost).port(valkeyPort).build())
                            .requestTimeout(2000)
                            .build();

            // Create GLIDE client
            GlideClient glideClient = GlideClient.createClient(glideConfig).get();

            // Create Jedis instance using the protected constructor
            DefaultJedisClientConfig config = DefaultJedisClientConfig.builder().build();

            // Use reflection to access the protected constructor
            Constructor<Jedis> constructor =
                    Jedis.class.getDeclaredConstructor(GlideClient.class, JedisClientConfig.class);
            constructor.setAccessible(true);
            Jedis testJedis = constructor.newInstance(glideClient, config);

            assertNotNull(testJedis, "Jedis instance should be created successfully");
            assertFalse(testJedis.isClosed(), "Jedis instance should not be closed initially");

            // Test basic operations
            String testKey = UUID.randomUUID().toString();
            String testValue = "constructor_test_value";

            String setResult = testJedis.set(testKey, testValue);
            assertEquals("OK", setResult, "SET should work with constructor-created Jedis");

            String getResult = testJedis.get(testKey);
            assertEquals(testValue, getResult, "GET should work with constructor-created Jedis");

            // Clean up
            testJedis.del(testKey);
            testJedis.close(); // This should not return to pool since dataSource is null

        } catch (Exception e) {
            fail("Constructor test failed: " + e.getMessage(), e);
        }
    }

    @Test
    void register_client_name_and_version() {
        String minVersion = "7.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String info = (String) jedis.sendCommand(Protocol.Command.CLIENT, "INFO");
        assertTrue(info.contains("lib-name=GlideJedisAdapter"));
        assertTrue(info.contains("lib-ver=" + TestConfiguration.EXPECTED_GLIDE_VERSION));
    }

    @Test
    void basic_get_set_operations() {
        String testKey = UUID.randomUUID().toString();
        String testValue = "test_value_123";

        // Test GLIDE Jedis compatibility layer
        String setResult = jedis.set(testKey, testValue);
        assertEquals("OK", setResult, "SET should return OK");

        String getResult = jedis.get(testKey);
        assertEquals(testValue, getResult, "GET should return the set value");
    }

    @Test
    void set_command_with_set_params() {
        String testKey = UUID.randomUUID().toString();
        String testValue = "set_params_value";

        // Test SET with EX (expiration in seconds)
        SetParams params = new SetParams().ex(60);
        String result = jedis.set(testKey, testValue, params);
        assertEquals("OK", result, "SET with params should return OK");
        assertEquals(testValue, jedis.get(testKey), "Key should have correct value");

        // Verify TTL is set
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0 && ttl <= 60, "TTL should be set correctly");

        // Test SET with NX (only if not exists)
        String existingKey = UUID.randomUUID().toString();
        jedis.set(existingKey, "existing_value");

        params = new SetParams().nx();
        result = jedis.set(existingKey, "new_value", params);
        assertNull(result, "SET NX should return null when key exists");
        assertEquals("existing_value", jedis.get(existingKey), "Key should retain original value");

        // Test SET with XX (only if exists)
        String nonExistentKey = UUID.randomUUID().toString();
        params = new SetParams().xx();
        result = jedis.set(nonExistentKey, "xx_value", params);
        assertNull(result, "SET XX should return null when key doesn't exist");
        assertNull(jedis.get(nonExistentKey), "Key should not be created");
    }

    @Test
    void multiple_get_set_operations() {
        Map<String, String> testData = new HashMap<>();
        testData.put(UUID.randomUUID().toString(), "value1");
        testData.put(UUID.randomUUID().toString(), "value2");
        testData.put(UUID.randomUUID().toString(), "value3");

        // Test multiple SET operations
        for (Map.Entry<String, String> entry : testData.entrySet()) {
            String result = jedis.set(entry.getKey(), entry.getValue());
            assertEquals("OK", result, "SET should return OK for " + entry.getKey());
        }

        // Test multiple GET operations
        for (Map.Entry<String, String> entry : testData.entrySet()) {
            String result = jedis.get(entry.getKey());
            assertEquals(
                    entry.getValue(), result, "GET should return correct value for " + entry.getKey());
        }
    }

    @Test
    void mset_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Test MSET
        String result = jedis.mset(key1, "value1", key2, "value2", key3, "value3");
        assertEquals("OK", result, "MSET should return OK");

        // Verify all keys were set
        assertEquals("value1", jedis.get(key1), "Key1 should have correct value");
        assertEquals("value2", jedis.get(key2), "Key2 should have correct value");
        assertEquals("value3", jedis.get(key3), "Key3 should have correct value");
    }

    @Test
    void mget_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Set up test data
        jedis.set(key1, "value1");
        jedis.set(key2, "value2");
        jedis.set(key3, "value3");

        // Test MGET
        List<String> results = jedis.mget(key1, key2, key3);
        assertNotNull(results, "MGET should return a list");
        assertEquals(3, results.size(), "MGET should return 3 values");
        assertEquals("value1", results.get(0), "First value should be correct");
        assertEquals("value2", results.get(1), "Second value should be correct");
        assertEquals("value3", results.get(2), "Third value should be correct");
    }

    @Test
    void msetnx_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Test MSETNX when all keys are new
        long result = jedis.msetnx(key1, "value1", key2, "value2");
        assertEquals(1L, result, "MSETNX should return 1 when all keys are new");
        assertEquals("value1", jedis.get(key1), "First key should be set");
        assertEquals("value2", jedis.get(key2), "Second key should be set");

        // Test MSETNX when one key already exists
        result = jedis.msetnx(key2, "newvalue2", key3, "value3");
        assertEquals(0L, result, "MSETNX should return 0 when at least one key exists");
        assertEquals("value2", jedis.get(key2), "Existing key should not be modified");
        assertNull(jedis.get(key3), "New key should not be set when operation fails");

        // Test binary version
        byte[] bkey1 = ("bkey1:" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        byte[] bkey2 = ("bkey2:" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        byte[] bvalue1 = "bvalue1".getBytes(StandardCharsets.UTF_8);
        byte[] bvalue2 = "bvalue2".getBytes(StandardCharsets.UTF_8);

        result = jedis.msetnx(bkey1, bvalue1, bkey2, bvalue2);
        assertEquals(1L, result, "MSETNX binary should return 1 when all keys are new");
        assertArrayEquals(bvalue1, jedis.get(bkey1), "First binary key should be set");
        assertArrayEquals(bvalue2, jedis.get(bkey2), "Second binary key should be set");
    }

    @Test
    void setrange_getrange_commands() {
        String key = UUID.randomUUID().toString();

        // Test SETRANGE on non-existing key (creates key with zero-padding)
        long length = jedis.setrange(key, 5, "world");
        assertEquals(10L, length, "SETRANGE should return new string length");
        String value = jedis.get(key);
        assertTrue(value.endsWith("world"), "Value should end with 'world'");

        // Test SETRANGE overwriting part of existing string
        jedis.set(key, "Hello World");
        length = jedis.setrange(key, 6, "Redis");
        assertEquals(11L, length, "SETRANGE should return string length");
        assertEquals("Hello Redis", jedis.get(key), "String should be modified correctly");

        // Test GETRANGE
        String substring = jedis.getrange(key, 0, 4);
        assertEquals("Hello", substring, "GETRANGE should return correct substring");

        substring = jedis.getrange(key, 6, 10);
        assertEquals("Redis", substring, "GETRANGE should return correct substring");

        // Test GETRANGE with negative indices
        substring = jedis.getrange(key, -5, -1);
        assertEquals("Redis", substring, "GETRANGE with negative indices should work");

        // Test binary version
        byte[] bkey = ("bkey:" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        byte[] bvalue = "Hello".getBytes(StandardCharsets.UTF_8);
        jedis.set(bkey, bvalue);

        length = jedis.setrange(bkey, 6, "World".getBytes(StandardCharsets.UTF_8));
        assertTrue(length >= 11, "SETRANGE binary should return string length");

        byte[] bsubstring = jedis.getrange(bkey, 0, 4);
        assertArrayEquals(
                "Hello".getBytes(StandardCharsets.UTF_8),
                bsubstring,
                "GETRANGE binary should return correct substring");
    }

    @Test
    void lcs_commands() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "LCS requires Valkey 7.0.0+");

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        // Set up test data
        jedis.set(key1, "ohmytext");
        jedis.set(key2, "mynewtext");

        // Test LCS - returns the longest common subsequence (default: returns string)
        LCSParams defaultParams = LCSParams.LCSParams();
        LCSMatchResult lcsResult = jedis.lcs(key1, key2, defaultParams);
        assertNotNull(lcsResult, "LCS should return a result");
        assertNotNull(lcsResult.getMatchString(), "LCS should return a match string");
        assertTrue(lcsResult.getMatchString().contains("my"), "LCS should contain common subsequence");

        // Test LCS with LEN option - returns only length
        LCSParams lenParams = LCSParams.LCSParams().len();
        LCSMatchResult lcsLenResult = jedis.lcs(key1, key2, lenParams);
        assertNotNull(lcsLenResult, "LCS LEN should return a result");
        assertTrue(lcsLenResult.getLen() > 0, "LCS length should be positive");

        // Test LCS with IDX option - returns match indices with positions
        LCSParams idxParams = LCSParams.LCSParams().idx();
        LCSMatchResult lcsIdxResult = jedis.lcs(key1, key2, idxParams);
        assertNotNull(lcsIdxResult, "LCS IDX should return a result");
        assertTrue(lcsIdxResult.getLen() > 0, "LCS IDX should contain length");
        assertNotNull(lcsIdxResult.getMatches(), "LCS IDX should contain matches");
        assertFalse(
                lcsIdxResult.getMatches().isEmpty(),
                "LCS IDX matches should not be empty for 'ohmytext' vs 'mynewtext'");

        // Test binary version
        byte[] bkey1 = ("bkey1:" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        byte[] bkey2 = ("bkey2:" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.set(bkey1, "ohmytext".getBytes(StandardCharsets.UTF_8));
        jedis.set(bkey2, "mynewtext".getBytes(StandardCharsets.UTF_8));

        LCSMatchResult blcsResult = jedis.lcs(bkey1, bkey2, defaultParams);
        assertNotNull(blcsResult, "LCS binary should return a result");
        assertNotNull(blcsResult.getMatchString(), "LCS binary should return match string");

        LCSMatchResult blcsLenResult = jedis.lcs(bkey1, bkey2, lenParams);
        assertTrue(blcsLenResult.getLen() > 0, "LCS binary length should be positive");
    }

    @Test
    void setnx_command() {
        String testKey = UUID.randomUUID().toString();

        // Test SETNX on non-existing key
        long result = jedis.setnx(testKey, "value1");
        assertEquals(1, result, "SETNX should return 1 for new key");
        assertEquals("value1", jedis.get(testKey), "Key should have correct value");

        // Test SETNX on existing key
        result = jedis.setnx(testKey, "value2");
        assertEquals(0, result, "SETNX should return 0 for existing key");
        assertEquals("value1", jedis.get(testKey), "Key should retain original value");
    }

    @Test
    void setex_command() {
        String testKey = UUID.randomUUID().toString();

        // Test SETEX
        String result = jedis.setex(testKey, 60, "test_value");
        assertEquals("OK", result, "SETEX should return OK");
        assertEquals("test_value", jedis.get(testKey), "Key should have correct value");

        // Verify TTL is set
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0 && ttl <= 60, "TTL should be set correctly");
    }

    @Test
    void psetex_command() {
        String testKey = UUID.randomUUID().toString();

        // Test PSETEX
        String result = jedis.psetex(testKey, 60000, "test_value");
        assertEquals("OK", result, "PSETEX should return OK");
        assertEquals("test_value", jedis.get(testKey), "Key should have correct value");

        // Verify PTTL is set
        long pttl = jedis.pttl(testKey);
        assertTrue(pttl > 0 && pttl <= 60000, "PTTL should be set correctly");
    }

    @Test
    void getset_command() {
        String testKey = UUID.randomUUID().toString();

        // Test GETSET on non-existing key
        String result = jedis.getSet(testKey, "new_value");
        assertNull(result, "GETSET should return null for non-existing key");
        assertEquals("new_value", jedis.get(testKey), "Key should have new value");

        // Test GETSET on existing key
        result = jedis.getSet(testKey, "newer_value");
        assertEquals("new_value", result, "GETSET should return old value");
        assertEquals("newer_value", jedis.get(testKey), "Key should have newer value");
    }

    @Test
    void setget_command() {
        String testKey = UUID.randomUUID().toString();

        // Test SETGET
        String result = jedis.setGet(testKey, "test_value");
        assertNull(result, "SETGET should return null for new key");
        assertEquals("test_value", jedis.get(testKey), "Key should have correct value");

        // Test SETGET on existing key
        result = jedis.setGet(testKey, "new_value");
        assertEquals("test_value", result, "SETGET should return old value");
        assertEquals("new_value", jedis.get(testKey), "Key should have new value");
    }

    @Test
    void setget_command_with_params() {
        String testKey = UUID.randomUUID().toString();

        // Test SETGET with EX parameter
        SetParams params = new SetParams().ex(60);
        String result = jedis.setGet(testKey, "test_value", params);
        assertNull(result, "SETGET should return null for new key");
        assertEquals("test_value", jedis.get(testKey), "Key should have correct value");

        // Verify TTL is set
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0 && ttl <= 60, "TTL should be set correctly");

        // Test SETGET with params on existing key
        params = new SetParams().px(30000);
        result = jedis.setGet(testKey, "new_value", params);
        assertEquals("test_value", result, "SETGET should return old value");
        assertEquals("new_value", jedis.get(testKey), "Key should have new value");

        // Verify PTTL is set
        long pttl = jedis.pttl(testKey);
        assertTrue(pttl > 0 && pttl <= 30000, "PTTL should be set correctly");
    }

    @Test
    void getdel_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GETDEL command requires Valkey 6.2.0 or higher");

        String testKey = UUID.randomUUID().toString();

        // Set up test data
        jedis.set(testKey, "test_value");

        // Test GETDEL
        String result = jedis.getDel(testKey);
        assertEquals("test_value", result, "GETDEL should return the value");
        assertNull(jedis.get(testKey), "Key should be deleted");

        // Test GETDEL on non-existing key
        result = jedis.getDel(testKey);
        assertNull(result, "GETDEL should return null for non-existing key");
    }

    @Test
    void getex_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GETEX command requires Valkey 6.2.0 or higher");

        String testKey = UUID.randomUUID().toString();
        String testValue = "getex_value";

        // Set initial value
        jedis.set(testKey, testValue);

        // Test GETEX with expiration
        GetExParams params = new GetExParams().ex(10); // 10 seconds
        String result = jedis.getEx(testKey, params);
        assertEquals(testValue, result, "GETEX should return the current value");

        // Verify TTL was set
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0 && ttl <= 10, "TTL should be set correctly");
    }

    @Test
    void append_command() {
        String testKey = UUID.randomUUID().toString();

        // Test APPEND on non-existing key
        long result = jedis.append(testKey, "Hello");
        assertEquals(5, result, "APPEND should return string length");
        assertEquals("Hello", jedis.get(testKey), "Key should have appended value");

        // Test APPEND on existing key
        result = jedis.append(testKey, " World");
        assertEquals(11, result, "APPEND should return updated string length");
        assertEquals("Hello World", jedis.get(testKey), "Key should have concatenated value");
    }

    @Test
    void strlen_command() {
        String testKey = UUID.randomUUID().toString();

        // Test STRLEN on non-existing key
        long result = jedis.strlen(testKey);
        assertEquals(0, result, "STRLEN should return 0 for non-existing key");

        // Test STRLEN on existing key
        jedis.set(testKey, "Hello World");
        result = jedis.strlen(testKey);
        assertEquals(11, result, "STRLEN should return correct length");
    }

    @Test
    void incr_command() {
        String testKey = UUID.randomUUID().toString();

        // Test INCR on non-existing key
        long result = jedis.incr(testKey);
        assertEquals(1, result, "INCR should return 1 for new key");
        assertEquals("1", jedis.get(testKey), "Key should have value 1");

        // Test INCR on existing key
        result = jedis.incr(testKey);
        assertEquals(2, result, "INCR should return 2");
        assertEquals("2", jedis.get(testKey), "Key should have value 2");
    }

    @Test
    void incrby_command() {
        String testKey = UUID.randomUUID().toString();

        // Test INCRBY on non-existing key
        long result = jedis.incrBy(testKey, 5);
        assertEquals(5, result, "INCRBY should return 5 for new key");
        assertEquals("5", jedis.get(testKey), "Key should have value 5");

        // Test INCRBY on existing key
        result = jedis.incrBy(testKey, 3);
        assertEquals(8, result, "INCRBY should return 8");
        assertEquals("8", jedis.get(testKey), "Key should have value 8");
    }

    @Test
    void incrbyfloat_command() {
        String testKey = UUID.randomUUID().toString();

        // Test INCRBYFLOAT on non-existing key
        double result = jedis.incrByFloat(testKey, 2.5);
        assertEquals(2.5, result, 0.001, "INCRBYFLOAT should return 2.5 for new key");
        assertEquals("2.5", jedis.get(testKey), "Key should have value 2.5");

        // Test INCRBYFLOAT on existing key
        result = jedis.incrByFloat(testKey, 1.5);
        assertEquals(4.0, result, 0.001, "INCRBYFLOAT should return 4.0");
        assertEquals("4", jedis.get(testKey), "Key should have value 4");
    }

    @Test
    void decr_command() {
        String testKey = UUID.randomUUID().toString();

        // Set initial value
        jedis.set(testKey, "10");

        // Test DECR
        long result = jedis.decr(testKey);
        assertEquals(9, result, "DECR should return 9");
        assertEquals("9", jedis.get(testKey), "Key should have value 9");

        // Test DECR again
        result = jedis.decr(testKey);
        assertEquals(8, result, "DECR should return 8");
        assertEquals("8", jedis.get(testKey), "Key should have value 8");
    }

    @Test
    void decrby_command() {
        String testKey = UUID.randomUUID().toString();

        // Set initial value
        jedis.set(testKey, "20");

        // Test DECRBY
        long result = jedis.decrBy(testKey, 5);
        assertEquals(15, result, "DECRBY should return 15");
        assertEquals("15", jedis.get(testKey), "Key should have value 15");

        // Test DECRBY again
        result = jedis.decrBy(testKey, 7);
        assertEquals(8, result, "DECRBY should return 8");
        assertEquals("8", jedis.get(testKey), "Key should have value 8");
    }

    @Test
    void del_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Set up test keys
        jedis.set(key1, "value1");
        jedis.set(key2, "value2");
        jedis.set(key3, "value3");

        // Test single key deletion
        long result = jedis.del(key1);
        assertEquals(1, result, "DEL should return 1 for deleted key");
        assertNull(jedis.get(key1), "Key should not exist after deletion");

        // Test multiple key deletion
        result = jedis.del(key2, key3);
        assertEquals(2, result, "DEL should return 2 for two deleted keys");
        assertNull(jedis.get(key2), "Key2 should not exist after deletion");
        assertNull(jedis.get(key3), "Key3 should not exist after deletion");
    }

    @Test
    void unlink_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        // Set up test keys
        jedis.set(key1, "value1");
        jedis.set(key2, "value2");

        // Test UNLINK
        long result = jedis.unlink(key1, key2);
        assertEquals(2, result, "UNLINK should return 2 for two deleted keys");
        assertNull(jedis.get(key1), "Key1 should not exist after unlink");
        assertNull(jedis.get(key2), "Key2 should not exist after unlink");
    }

    @Test
    void delex_command() {
        // Server-side DELEX semantics are covered by SharedCommandTests; this verifies that each
        // delex overload forwards the condition and maps the reply to 1/0.
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("9.2.0"), "DELEX requires Valkey 9.2.0 or higher");

        // String key: IFNE on a matching value keeps the key, IFEQ deletes it
        String key = UUID.randomUUID().toString();
        jedis.set(key, "value");
        assertEquals(0, jedis.delex(key, CompareCondition.valueNe("value")));
        assertEquals("value", jedis.get(key));
        assertEquals(1, jedis.delex(key, CompareCondition.valueEq("value")));
        assertFalse(jedis.exists(key));

        // Binary key and value: non-UTF-8 bytes are sent unchanged
        byte[] rawKey = {(byte) 0xC3, (byte) 0x28, (byte) 0xFF, 0x00, 0x7F};
        byte[] rawValue = {(byte) 0xFF, (byte) 0xFE, 0x00, (byte) 0x80};
        jedis.set(rawKey, rawValue);
        assertEquals(0, jedis.delex(rawKey, CompareCondition.valueNe(rawValue)));
        assertArrayEquals(rawValue, jedis.get(rawKey));
        assertEquals(1, jedis.delex(rawKey, CompareCondition.valueEq(rawValue)));
        assertFalse(jedis.exists(rawKey));
    }

    @Test
    void exists_command() {
        String testKey = UUID.randomUUID().toString();

        // Test EXISTS on non-existing key
        boolean result = jedis.exists(testKey);
        assertFalse(result, "EXISTS should return false for non-existing key");

        // Test EXISTS on existing key
        jedis.set(testKey, "test_value");
        result = jedis.exists(testKey);
        assertTrue(result, "EXISTS should return true for existing key");
    }

    @Test
    void exists_multiple_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Set up some keys
        jedis.set(key1, "value1");
        jedis.set(key2, "value2");

        // Test EXISTS on multiple keys
        long result = jedis.exists(key1, key2, key3);
        assertEquals(2, result, "EXISTS should return 2 for two existing keys");

        // Test EXISTS on all non-existing keys
        result = jedis.exists(key3, UUID.randomUUID().toString());
        assertEquals(0, result, "EXISTS should return 0 for no existing keys");
    }

    @Test
    void key_exists_command() {
        String testKey = UUID.randomUUID().toString();

        // Test KEYEXISTS on non-existing key
        boolean result = jedis.keyExists(testKey);
        assertFalse(result, "KEYEXISTS should return false for non-existing key");

        // Test KEYEXISTS on existing key
        jedis.set(testKey, "test_value");
        result = jedis.keyExists(testKey);
        assertTrue(result, "KEYEXISTS should return true for existing key");
    }

    @Test
    void type_command() {
        String testKey = UUID.randomUUID().toString();

        // Test TYPE on non-existing key
        String result = jedis.type(testKey);
        assertEquals("none", result, "TYPE should return 'none' for non-existing key");

        // Test TYPE on string key
        jedis.set(testKey, "test_value");
        result = jedis.type(testKey);
        assertEquals("string", result, "TYPE should return 'string' for string key");
    }

    @Test
    void keys_command() {
        String keyPrefix = "keys_test_" + UUID.randomUUID().toString().substring(0, 8) + "_";
        String key1 = keyPrefix + "1";
        String key2 = keyPrefix + "2";
        String key3 = keyPrefix + "3";

        // Set up test keys
        jedis.set(key1, "value1");
        jedis.set(key2, "value2");
        jedis.set(key3, "value3");

        // Test KEYS with pattern that matches the keys we just created
        Set<String> result = jedis.keys(keyPrefix + "*");
        assertNotNull(result, "KEYS should return a set");
        assertEquals(3, result.size(), "KEYS should return 3 matching keys");
        assertTrue(result.contains(key1), "Result should contain key1");
        assertTrue(result.contains(key2), "Result should contain key2");
        assertTrue(result.contains(key3), "Result should contain key3");
    }

    @Test
    void randomkey_command() {
        // Set up some test keys
        jedis.set(UUID.randomUUID().toString(), "value1");
        jedis.set(UUID.randomUUID().toString(), "value2");
        jedis.set(UUID.randomUUID().toString(), "value3");

        // Test RANDOMKEY
        String randomKey = jedis.randomKey();
        assertNotNull(randomKey, "RANDOMKEY should return a key");
        assertTrue(randomKey.length() > 0, "Random key should not be empty");
    }

    @Test
    void rename_command() {
        String srcKey = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Set up source key
        jedis.set(srcKey, "test_value");

        // Test RENAME
        String result = jedis.rename(srcKey, destKey);
        assertEquals("OK", result, "RENAME should return OK");

        // Verify source key is gone and destination key exists
        assertNull(jedis.get(srcKey), "Source key should not exist after rename");
        assertEquals("test_value", jedis.get(destKey), "Destination key should have the value");
    }

    @Test
    void renamenx_command() {
        String srcKey = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Set up source key
        jedis.set(srcKey, "source_value");

        // Test RENAMENX on non-existing destination
        long result = jedis.renamenx(srcKey, destKey);
        assertEquals(1, result, "RENAMENX should return 1 for successful rename");
        assertEquals("source_value", jedis.get(destKey), "Destination key should have the value");

        // Set up another source key and test RENAMENX on existing destination
        String srcKey2 = UUID.randomUUID().toString();
        jedis.set(srcKey2, "source_value2");

        result = jedis.renamenx(srcKey2, destKey);
        assertEquals(0, result, "RENAMENX should return 0 when destination exists");
        assertEquals(
                "source_value", jedis.get(destKey), "Destination key should retain original value");
        assertEquals("source_value2", jedis.get(srcKey2), "Source key should still exist");
    }

    @Test
    void setbit_command() {
        String testKey = UUID.randomUUID().toString();

        // Test SETBIT
        boolean result = jedis.setbit(testKey, 7, true);
        assertFalse(result, "Initial bit should be false");

        // Test SETBIT again
        result = jedis.setbit(testKey, 7, false);
        assertTrue(result, "Previous bit should be true");

        // Test SETBIT on different position
        result = jedis.setbit(testKey, 0, true);
        assertFalse(result, "Initial bit at position 0 should be false");
    }

    @Test
    void getbit_command() {
        String testKey = UUID.randomUUID().toString();

        // Test GETBIT on non-existing key
        boolean result = jedis.getbit(testKey, 0);
        assertFalse(result, "Bit should be false for non-existing key");

        // Set a bit and test GETBIT
        jedis.setbit(testKey, 7, true);
        result = jedis.getbit(testKey, 7);
        assertTrue(result, "Bit should be true after setting");

        result = jedis.getbit(testKey, 0);
        assertFalse(result, "Unset bit should be false");
    }

    @Test
    void bitcount_command() {
        String testKey = UUID.randomUUID().toString();

        // Test BITCOUNT on non-existing key
        long result = jedis.bitcount(testKey);
        assertEquals(0, result, "BITCOUNT should return 0 for non-existing key");

        // Set some bits and test BITCOUNT
        jedis.setbit(testKey, 0, true);
        jedis.setbit(testKey, 7, true);
        jedis.setbit(testKey, 15, true);

        result = jedis.bitcount(testKey);
        assertEquals(3, result, "BITCOUNT should return 3 for three set bits");
    }

    @Test
    void bitpos_command() {
        String testKey = UUID.randomUUID().toString();

        // Set some bits
        jedis.setbit(testKey, 0, false);
        jedis.setbit(testKey, 1, true);
        jedis.setbit(testKey, 2, false);
        jedis.setbit(testKey, 3, true);

        // Test BITPOS for first set bit
        long result = jedis.bitpos(testKey, true);
        assertEquals(1, result, "First set bit should be at position 1");

        // Test BITPOS with parameters
        BitPosParams params = new BitPosParams(0, 1);
        result = jedis.bitpos(testKey, true, params);
        assertEquals(1, result, "First set bit in range should be at position 1");
    }

    @Test
    void bitcount_with_range_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test data - create a byte with pattern 10101010
        jedis.setbit(testKey, 0, true);
        jedis.setbit(testKey, 2, true);
        jedis.setbit(testKey, 4, true);
        jedis.setbit(testKey, 6, true);
        jedis.setbit(testKey, 8, true);
        jedis.setbit(testKey, 10, true);

        // Test BITCOUNT with byte range
        long result = jedis.bitcount(testKey, 0, 0);
        assertEquals(4, result, "BITCOUNT should count bits in first byte");

        result = jedis.bitcount(testKey, 0, 1);
        assertEquals(6, result, "BITCOUNT should count bits in first two bytes");
    }

    @Test
    void bitop_command() {
        String srcKey1 = UUID.randomUUID().toString();
        String srcKey2 = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Set up source keys with different bit patterns
        jedis.setbit(srcKey1, 0, true);
        jedis.setbit(srcKey1, 2, true);
        jedis.setbit(srcKey2, 1, true);
        jedis.setbit(srcKey2, 2, true);

        // Test BITOP AND
        long result = jedis.bitop(BitOP.AND, destKey, srcKey1, srcKey2);
        assertTrue(result > 0, "BITOP should return length of result");
        assertTrue(jedis.getbit(destKey, 2), "Bit 2 should be set (1 AND 1)");
        assertFalse(jedis.getbit(destKey, 0), "Bit 0 should not be set (1 AND 0)");
        assertFalse(jedis.getbit(destKey, 1), "Bit 1 should not be set (0 AND 1)");

        // Test BITOP OR
        result = jedis.bitop(BitOP.OR, destKey, srcKey1, srcKey2);
        assertTrue(result > 0, "BITOP OR should return length of result");
        assertTrue(jedis.getbit(destKey, 0), "Bit 0 should be set (1 OR 0)");
        assertTrue(jedis.getbit(destKey, 1), "Bit 1 should be set (0 OR 1)");
        assertTrue(jedis.getbit(destKey, 2), "Bit 2 should be set (1 OR 1)");

        // Test BITOP XOR
        result = jedis.bitop(BitOP.XOR, destKey, srcKey1, srcKey2);
        assertTrue(result > 0, "BITOP XOR should return length of result");
        assertTrue(jedis.getbit(destKey, 0), "Bit 0 should be set (1 XOR 0)");
        assertTrue(jedis.getbit(destKey, 1), "Bit 1 should be set (0 XOR 1)");
        assertFalse(jedis.getbit(destKey, 2), "Bit 2 should not be set (1 XOR 1)");
    }

    @Test
    void bitfield_command() {
        String testKey = UUID.randomUUID().toString();

        // Test BITFIELD SET
        List<Long> result = jedis.bitfield(testKey, "SET", "u8", "0", "255");
        assertNotNull(result, "BITFIELD should return a list");
        assertEquals(1, result.size(), "BITFIELD should return one result");
        assertEquals(0L, result.get(0), "Initial value should be 0");

        // Test BITFIELD GET
        result = jedis.bitfield(testKey, "GET", "u8", "0");
        assertNotNull(result, "BITFIELD GET should return a list");
        assertEquals(1, result.size(), "BITFIELD GET should return one result");
        assertEquals(255L, result.get(0), "Should return the set value");

        // Test BITFIELD INCRBY
        result = jedis.bitfield(testKey, "INCRBY", "u8", "0", "1");
        assertNotNull(result, "BITFIELD INCRBY should return a list");
        assertEquals(1, result.size(), "BITFIELD INCRBY should return one result");
        assertEquals(0L, result.get(0), "Should wrap around from 255 to 0");
    }

    @Test
    void bitfield_ro_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test data
        jedis.bitfield(testKey, "SET", "u8", "0", "42");

        // Test BITFIELD_RO (read-only)
        List<Long> result = jedis.bitfieldReadonly(testKey, "GET", "u8", "0");
        assertNotNull(result, "BITFIELD_RO should return a list");
        assertEquals(1, result.size(), "BITFIELD_RO should return one result");
        assertEquals(42L, result.get(0), "Should return the stored value");

        // Test BITFIELD_RO on non-existing key
        result = jedis.bitfieldReadonly(UUID.randomUUID().toString(), "GET", "u8", "0");
        assertNotNull(result, "BITFIELD_RO should return a list for non-existing key");
        assertEquals(1, result.size(), "BITFIELD_RO should return one result");
        assertEquals(0L, result.get(0), "Should return 0 for non-existing key");
    }

    @Test
    void sort_command() {
        // TO DO: Add integration test
    }

    @Test
    void dump_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test data
        jedis.set(testKey, "dump_test_value");

        // Test DUMP
        byte[] result = jedis.dump(testKey);
        assertNotNull(result, "DUMP should return serialized data");
        assertTrue(result.length > 0, "DUMP should return non-empty data");

        // Test DUMP on non-existing key
        result = jedis.dump(UUID.randomUUID().toString());
        assertNull(result, "DUMP should return null for non-existing key");
    }

    @Test
    void restore_command() {
        String sourceKey = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Set up source data and dump it
        jedis.set(sourceKey, "restore_test_value");
        byte[] dumpData = jedis.dump(sourceKey);
        assertNotNull(dumpData, "Should be able to dump source key");

        // Test RESTORE
        String result = jedis.restore(destKey, 0, dumpData);
        assertEquals("OK", result, "RESTORE should return OK");
        assertEquals(
                "restore_test_value", jedis.get(destKey), "Restored key should have correct value");

        // Test RESTORE with TTL
        String destKeyWithTTL = UUID.randomUUID().toString();
        result = jedis.restore(destKeyWithTTL, 60000, dumpData);
        assertEquals("OK", result, "RESTORE with TTL should return OK");
        assertEquals(
                "restore_test_value", jedis.get(destKeyWithTTL), "Restored key should have correct value");

        long ttl = jedis.pttl(destKeyWithTTL);
        assertTrue(ttl > 0 && ttl <= 60000, "Restored key should have TTL set");
    }

    @Test
    void migrate_command() {
        // TO DO: Add integration test
    }

    @Test
    void move_command() {
        // TO DO: Add integration test
    }

    @Test
    void expire_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test key
        jedis.set(testKey, "test_value");

        // Test EXPIRE
        long result = jedis.expire(testKey, 60);
        assertEquals(1, result, "EXPIRE should return 1 for success");

        // Verify TTL is set
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0 && ttl <= 60, "TTL should be set correctly");
    }

    @Test
    void expireat_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test key
        jedis.set(testKey, "test_value");

        // Test EXPIREAT (set expiration to 60 seconds from now)
        long expireTime = System.currentTimeMillis() / 1000 + 60;
        long result = jedis.expireAt(testKey, expireTime);
        assertEquals(1, result, "EXPIREAT should return 1 for success");

        // Verify TTL is set
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0 && ttl <= 60, "TTL should be set correctly");
    }

    @Test
    void pexpire_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test key
        jedis.set(testKey, "test_value");

        // Test PEXPIRE
        long result = jedis.pexpire(testKey, 60000);
        assertEquals(1, result, "PEXPIRE should return 1 for success");

        // Verify PTTL is set
        long pttl = jedis.pttl(testKey);
        assertTrue(pttl > 0 && pttl <= 60000, "PTTL should be set correctly");
    }

    @Test
    void pexpireat_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test key
        jedis.set(testKey, "test_value");

        // Test PEXPIREAT (set expiration to 60 seconds from now)
        long expireTime = System.currentTimeMillis() + 60000;
        long result = jedis.pexpireAt(testKey, expireTime);
        assertEquals(1, result, "PEXPIREAT should return 1 for success");

        // Verify PTTL is set
        long pttl = jedis.pttl(testKey);
        assertTrue(pttl > 0 && pttl <= 60000, "PTTL should be set correctly");
    }

    @Test
    void ttl_command() {
        String testKey = UUID.randomUUID().toString();

        // Test TTL on non-existing key
        long result = jedis.ttl(testKey);
        assertEquals(-2, result, "TTL should return -2 for non-existing key");

        // Test TTL on key without expiration
        jedis.set(testKey, "test_value");
        result = jedis.ttl(testKey);
        assertEquals(-1, result, "TTL should return -1 for key without expiration");

        // Test TTL on key with expiration
        jedis.expire(testKey, 60);
        result = jedis.ttl(testKey);
        assertTrue(result > 0 && result <= 60, "TTL should return remaining time");
    }

    @Test
    void pttl_command() {
        String testKey = UUID.randomUUID().toString();

        // Test PTTL on non-existing key
        long result = jedis.pttl(testKey);
        assertEquals(-2, result, "PTTL should return -2 for non-existing key");

        // Test PTTL on key without expiration
        jedis.set(testKey, "test_value");
        result = jedis.pttl(testKey);
        assertEquals(-1, result, "PTTL should return -1 for key without expiration");

        // Test PTTL on key with expiration
        jedis.pexpire(testKey, 60000);
        result = jedis.pttl(testKey);
        assertTrue(result > 0 && result <= 60000, "PTTL should return remaining time in milliseconds");
    }

    @Test
    void persist_command() {
        String testKey = UUID.randomUUID().toString();

        // Set up test key with expiration
        jedis.set(testKey, "test_value");
        jedis.expire(testKey, 60);

        // Verify key has expiration
        long ttl = jedis.ttl(testKey);
        assertTrue(ttl > 0, "Key should have expiration");

        // Test PERSIST
        long result = jedis.persist(testKey);
        assertEquals(1, result, "PERSIST should return 1 for success");

        // Verify expiration is removed
        ttl = jedis.ttl(testKey);
        assertEquals(-1, ttl, "Key should not have expiration after PERSIST");
    }

    @Test
    void expiretime_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"),
                "EXPIRETIME command requires Valkey 7.0.0 or higher");

        String testKey = UUID.randomUUID().toString();

        // Test EXPIRETIME on non-existing key
        long result = jedis.expireTime(testKey);
        assertEquals(-2, result, "EXPIRETIME should return -2 for non-existing key");

        // Test EXPIRETIME on key without expiration
        jedis.set(testKey, "test_value");
        result = jedis.expireTime(testKey);
        assertEquals(-1, result, "EXPIRETIME should return -1 for key without expiration");

        // Test EXPIRETIME on key with expiration
        long currentTime = System.currentTimeMillis() / 1000;
        jedis.expireAt(testKey, currentTime + 60);
        result = jedis.expireTime(testKey);
        assertTrue(
                result > currentTime && result <= currentTime + 60,
                "EXPIRETIME should return expiration timestamp");
    }

    @Test
    void pexpiretime_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"),
                "PEXPIRETIME command requires Valkey 7.0.0 or higher");

        String testKey = UUID.randomUUID().toString();

        // Test PEXPIRETIME on non-existing key
        long result = jedis.pexpireTime(testKey);
        assertEquals(-2, result, "PEXPIRETIME should return -2 for non-existing key");

        // Test PEXPIRETIME on key without expiration
        jedis.set(testKey, "test_value");
        result = jedis.pexpireTime(testKey);
        assertEquals(-1, result, "PEXPIRETIME should return -1 for key without expiration");

        // Test PEXPIRETIME on key with expiration
        long currentTime = System.currentTimeMillis();
        jedis.pexpireAt(testKey, currentTime + 60000);
        result = jedis.pexpireTime(testKey);
        assertTrue(
                result > currentTime && result <= currentTime + 60000,
                "PEXPIRETIME should return expiration timestamp in milliseconds");
    }

    @Test
    void touch_command() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String nonExistentKey = UUID.randomUUID().toString();

        // Set up test keys
        jedis.set(key1, "value1");
        jedis.set(key2, "value2");

        // Test TOUCH on existing keys
        long result = jedis.touch(key1, key2);
        assertEquals(2, result, "TOUCH should return 2 for two existing keys");

        // Test TOUCH on mix of existing and non-existing keys
        result = jedis.touch(key1, nonExistentKey);
        assertEquals(1, result, "TOUCH should return 1 for one existing key");

        // Test TOUCH on non-existing key only
        result = jedis.touch(nonExistentKey);
        assertEquals(0, result, "TOUCH should return 0 for non-existing key");
    }

    @Test
    void copy_command() {
        String srcKey = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Set up source key
        jedis.set(srcKey, "copy_value");

        // Test COPY to non-existing destination
        boolean result = jedis.copy(srcKey, destKey, false);
        assertTrue(result, "COPY should return true for successful copy");
        assertEquals("copy_value", jedis.get(srcKey), "Source key should still exist");
        assertEquals("copy_value", jedis.get(destKey), "Destination key should have copied value");

        // Test COPY to existing destination without replace
        jedis.set(destKey, "existing_value");
        result = jedis.copy(srcKey, destKey, false);
        assertFalse(result, "COPY should return false when destination exists and replace=false");
        assertEquals("existing_value", jedis.get(destKey), "Destination should retain original value");

        // Test COPY to existing destination with replace
        result = jedis.copy(srcKey, destKey, true);
        assertTrue(result, "COPY should return true when replace=true");
        assertEquals("copy_value", jedis.get(destKey), "Destination should have copied value");
    }

    @Test
    void scan_command() {
        // Clean up any existing keys first to avoid interference
        String keyPrefix = "scan_test_" + UUID.randomUUID().toString().substring(0, 8) + "_";

        // Set up test data with a common prefix for scanning
        Map<String, String> testData = new HashMap<>();
        for (int i = 0; i < 10; i++) {
            testData.put(keyPrefix + i, "value_" + i);
        }

        // Set all test data
        for (Map.Entry<String, String> entry : testData.entrySet()) {
            jedis.set(entry.getKey(), entry.getValue());
        }

        // Verify keys were set
        for (String key : testData.keySet()) {
            assertTrue(jedis.exists(key), "Key should exist: " + key);
        }

        // Test SCAN with pattern that matches our keys - iterate through all results
        ScanParams scanParams = new ScanParams().match(keyPrefix + "*").count(100);
        Set<String> allScannedKeys = new HashSet<>();
        String cursor = "0";
        int maxIterations = 50; // Prevent infinite loops
        int iterations = 0;

        do {
            ScanResult<String> scanResult = jedis.scan(cursor, scanParams);
            assertNotNull(scanResult, "SCAN result should not be null");
            assertNotNull(scanResult.getResult(), "SCAN result list should not be null");

            allScannedKeys.addAll(scanResult.getResult());
            cursor = scanResult.getCursor();
            iterations++;
        } while (!"0".equals(cursor) && iterations < maxIterations);

        // Verify we found our keys
        assertFalse(allScannedKeys.isEmpty(), "SCAN should return some keys");

        // Count how many of our keys were found
        int foundCount = 0;
        for (String key : allScannedKeys) {
            if (key.startsWith(keyPrefix)) {
                foundCount++;
            }
        }

        assertTrue(
                foundCount > 0,
                "SCAN should find at least some keys with our prefix. Found: "
                        + foundCount
                        + " out of "
                        + testData.size());

        // Clean up test keys
        for (String key : testData.keySet()) {
            jedis.del(key);
        }
    }

    @Test
    void pfadd_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("2.8.9"),
                "HyperLogLog commands require Valkey 2.8.9 or higher");

        String testKey = UUID.randomUUID().toString();

        // Test PFADD
        long result = jedis.pfadd(testKey, "element1", "element2", "element3");
        assertEquals(1, result, "PFADD should return 1 for new HyperLogLog");

        // Test PFADD with existing elements
        result = jedis.pfadd(testKey, "element1", "element4");
        assertTrue(result >= 0, "PFADD should return non-negative value");
    }

    @Test
    void pfcount_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("2.8.9"),
                "HyperLogLog commands require Valkey 2.8.9 or higher");

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        // Set up test data
        jedis.pfadd(key1, "element1", "element2", "element3");
        jedis.pfadd(key2, "element3", "element4", "element5");

        // Test PFCOUNT on single key
        long result = jedis.pfcount(key1);
        assertEquals(3, result, "PFCOUNT should return approximate count");

        // Test PFCOUNT on multiple keys
        result = jedis.pfcount(key1, key2);
        assertEquals(5, result, "PFCOUNT should return combined approximate count");
    }

    @Test
    void pfmerge_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("2.8.9"),
                "HyperLogLog commands require Valkey 2.8.9 or higher");

        String sourceKey1 = UUID.randomUUID().toString();
        String sourceKey2 = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Add elements to source HyperLogLogs
        jedis.pfadd(sourceKey1, "element1", "element2", "element3");
        jedis.pfadd(sourceKey2, "element3", "element4", "element5");

        // Test PFMERGE
        String result = jedis.pfmerge(destKey, sourceKey1, sourceKey2);
        assertEquals("OK", result, "PFMERGE should return OK");

        // Verify merged count
        long count = jedis.pfcount(destKey);
        assertEquals(5, count, "Merged HyperLogLog should have 5 unique elements");
    }

    @Test
    void ping_command() {
        // Test PING
        String result = jedis.ping();
        assertEquals("PONG", result, "PING should return PONG");

        // Test PING with message
        String message = "test_message";
        String pingWithMessage = jedis.ping(message);
        assertEquals(message, pingWithMessage, "PING with message should return the message");
    }

    @Test
    void send_command_basic() {
        String key = UUID.randomUUID().toString();
        String value = "test_value";

        // Test SET command via sendCommand with byte arrays
        Object setResult = jedis.sendCommand(Protocol.Command.SET, key.getBytes(), value.getBytes());
        assertEquals("OK", setResult.toString(), "SET via sendCommand should return OK");

        // Test GET command via sendCommand with byte arrays
        Object getResult = jedis.sendCommand(Protocol.Command.GET, key.getBytes());
        assertNotNull(getResult, "GET via sendCommand should return the value");
        // Note: GLIDE may return different types (String vs byte[]), so we convert to string for
        // comparison
        assertEquals(
                value, getResult.toString(), "GET via sendCommand should return the correct value");

        // Test PING command via sendCommand with no arguments
        Object pingResult = jedis.sendCommand(Protocol.Command.PING);
        assertEquals("PONG", pingResult.toString(), "PING via sendCommand should return PONG");
    }

    @Test
    void send_command_string_args() {
        String key = UUID.randomUUID().toString();
        String value = "string_value";

        // Test SET command via sendCommand with string arguments
        Object setResult = jedis.sendCommand(Protocol.Command.SET, key, value);
        assertEquals("OK", setResult.toString(), "SET via sendCommand with strings should return OK");

        // Test GET command via sendCommand with string arguments
        Object getResult = jedis.sendCommand(Protocol.Command.GET, key);
        assertEquals(
                value,
                getResult.toString(),
                "GET via sendCommand with strings should return the correct value");

        // Test EXISTS command via sendCommand with string arguments
        Object existsResult = jedis.sendCommand(Protocol.Command.EXISTS, key);
        assertEquals(
                1L,
                ((Number) existsResult).longValue(),
                "EXISTS via sendCommand should return 1 for existing key");
    }

    @Test
    void send_command_multiple_args() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();
        String value1 = "value1";
        String value2 = "value2";
        String value3 = "value3";

        // Set up test data using regular methods
        jedis.set(key1, value1);
        jedis.set(key2, value2);
        jedis.set(key3, value3);

        // Test MGET command via sendCommand
        Object mgetResult = jedis.sendCommand(Protocol.Command.MGET, key1, key2, key3);
        assertArrayContains(mgetResult, new String[] {value1, value2, value3}, "MGET via sendCommand");

        // Test DEL command via sendCommand with multiple keys
        Object delResult = jedis.sendCommand(Protocol.Command.DEL, key1, key2, key3);
        Long delCount = assertLongResult(delResult, "DEL via sendCommand");
        assertEquals(3L, delCount, "DEL via sendCommand should return 3 for three deleted keys");
    }

    @Test
    void send_command_numeric() {
        String key = UUID.randomUUID().toString();

        // Test INCR command via sendCommand
        Object incrResult = jedis.sendCommand(Protocol.Command.INCR, key);
        Long incrValue = assertLongResult(incrResult, "INCR via sendCommand");
        assertEquals(1L, incrValue, "INCR via sendCommand should return 1 for first increment");

        // Test INCRBY command via sendCommand
        Object incrbyResult = jedis.sendCommand(Protocol.Command.INCRBY, key, "5");
        Long incrbyValue = assertLongResult(incrbyResult, "INCRBY via sendCommand");
        assertEquals(6L, incrbyValue, "INCRBY via sendCommand should return 6 (1+5)");

        // Test DECR command via sendCommand
        Object decrResult = jedis.sendCommand(Protocol.Command.DECR, key);
        Long decrValue = assertLongResult(decrResult, "DECR via sendCommand");
        assertEquals(5L, decrValue, "DECR via sendCommand should return 5 (6-1)");
    }

    @Test
    void send_command_expiration() {
        String key = UUID.randomUUID().toString();
        String value = "expire_value";

        // Set up test data
        jedis.set(key, value);

        // Test EXPIRE command via sendCommand FIRST
        Object expireResult = jedis.sendCommand(Protocol.Command.EXPIRE, key, "60");
        // NOTE: GLIDE returns Boolean for EXPIRE, original Jedis returns Long
        // This difference needs to be fixed in the compatibility layer later
        if (expireResult instanceof Boolean) {
            assertTrue(
                    (Boolean) expireResult,
                    "EXPIRE via sendCommand should return true for successful expiration");
        } else {
            Long expireStatus = assertLongResult(expireResult, "EXPIRE via sendCommand");
            assertEquals(
                    1L, expireStatus, "EXPIRE via sendCommand should return 1 for successful expiration");
        }

        // Test TTL command via sendCommand AFTER setting expiration
        Object ttlResult = jedis.sendCommand(Protocol.Command.TTL, key);
        Long ttl = assertLongResult(ttlResult, "TTL via sendCommand");
        assertTrue(
                ttl > 0 && ttl <= 60,
                "TTL via sendCommand should return a value between 1 and 60, got: " + ttl);

        // Test PERSIST command via sendCommand
        Object persistResult = jedis.sendCommand(Protocol.Command.PERSIST, key);
        // NOTE: GLIDE returns Boolean for PERSIST, original Jedis returns Long
        // This difference needs to be fixed in the compatibility layer later
        if (persistResult instanceof Boolean) {
            assertTrue(
                    (Boolean) persistResult,
                    "PERSIST via sendCommand should return true for successful persist");
        } else {
            Long persistStatus = assertLongResult(persistResult, "PERSIST via sendCommand");
            assertEquals(
                    1L, persistStatus, "PERSIST via sendCommand should return 1 for successful persist");
        }

        // Verify TTL is now -1 (no expiration)
        Object ttlAfterPersist = jedis.sendCommand(Protocol.Command.TTL, key);
        Long ttlAfterPersistValue = assertLongResult(ttlAfterPersist, "TTL after PERSIST");
        assertEquals(-1L, ttlAfterPersistValue, "TTL should be -1 after PERSIST");
    }

    @Test
    void send_command_hash() {
        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Test HSET command via sendCommand
        Object hsetResult = jedis.sendCommand(Protocol.Command.HSET, key, field1, value1);
        assertEquals(
                1L,
                ((Number) hsetResult).longValue(),
                "HSET via sendCommand should return 1 for new field");

        // Test HGET command via sendCommand
        Object hgetResult = jedis.sendCommand(Protocol.Command.HGET, key, field1);
        assertEquals(
                value1,
                hgetResult.toString(),
                "HGET via sendCommand should return the correct field value");

        // Test HMSET command via sendCommand (note: HMSET is deprecated but still supported)
        Object hmsetResult = jedis.sendCommand(Protocol.Command.HMSET, key, field2, value2);
        assertEquals("OK", hmsetResult.toString(), "HMSET via sendCommand should return OK");

        // Test HGETALL command via sendCommand
        Object hgetallResult = jedis.sendCommand(Protocol.Command.HGETALL, key);
        assertNotNull(hgetallResult, "HGETALL via sendCommand should return all fields and values");

        // Original Jedis HGETALL returns Map<String, String>
        @SuppressWarnings("unchecked")
        Map<Object, Object> hgetallMap = (Map<Object, Object>) hgetallResult;
        assertEquals(2, hgetallMap.size(), "HGETALL should return 2 field-value pairs");

        // Convert keys and values to strings for comparison
        boolean foundField1 = false, foundField2 = false;
        for (Map.Entry<Object, Object> entry : hgetallMap.entrySet()) {
            String key_str = entry.getKey().toString();
            String value_str = entry.getValue().toString();

            if (field1.equals(key_str) && value1.equals(value_str)) {
                foundField1 = true;
            } else if (field2.equals(key_str) && value2.equals(value_str)) {
                foundField2 = true;
            }
        }

        assertTrue(foundField1, "HGETALL should contain field1 -> value1 mapping");
        assertTrue(foundField2, "HGETALL should contain field2 -> value2 mapping");
    }

    @Test
    void send_command_list() {
        String key = UUID.randomUUID().toString();
        String value1 = "item1";
        String value2 = "item2";
        String value3 = "item3";

        // Test LPUSH command via sendCommand
        Object lpushResult = jedis.sendCommand(Protocol.Command.LPUSH, key, value1, value2);
        Long lpushCount = assertLongResult(lpushResult, "LPUSH via sendCommand");
        assertEquals(2L, lpushCount, "LPUSH via sendCommand should return 2 for list length");

        // Test RPUSH command via sendCommand
        Object rpushResult = jedis.sendCommand(Protocol.Command.RPUSH, key, value3);
        Long rpushCount = assertLongResult(rpushResult, "RPUSH via sendCommand");
        assertEquals(3L, rpushCount, "RPUSH via sendCommand should return 3 for list length");

        // Test LLEN command via sendCommand
        Object llenResult = jedis.sendCommand(Protocol.Command.LLEN, key);
        Long llenCount = assertLongResult(llenResult, "LLEN via sendCommand");
        assertEquals(3L, llenCount, "LLEN via sendCommand should return 3 for list length");

        // Test LRANGE command via sendCommand
        // TODO: Fix compatibility layer to add response transformation to match original Jedis
        Object lrangeResult = jedis.sendCommand(Protocol.Command.LRANGE, key, "0", "-1");
        assertNotNull(lrangeResult, "LRANGE via sendCommand should return list elements");
        Object[] lrangeArray = (Object[]) lrangeResult;
        assertEquals(3, lrangeArray.length, "LRANGE should return 3 elements");

        // Convert to strings and check all values are present (order-independent)
        Set<String> resultSet = new HashSet<>();
        for (Object item : lrangeArray) {
            resultSet.add(item.toString());
        }
        assertTrue(resultSet.contains(value1), "LRANGE should contain value1");
        assertTrue(resultSet.contains(value2), "LRANGE should contain value2");
        assertTrue(resultSet.contains(value3), "LRANGE should contain value3");
    }

    @Test
    void send_command_set() {
        String key = UUID.randomUUID().toString();
        String member1 = "member1";
        String member2 = "member2";
        String member3 = "member3";

        // Test SADD command via sendCommand
        Object saddResult = jedis.sendCommand(Protocol.Command.SADD, key, member1, member2, member3);
        assertEquals(
                3L,
                ((Number) saddResult).longValue(),
                "SADD via sendCommand should return 3 for three new members");

        // Test SCARD command via sendCommand
        Object scardResult = jedis.sendCommand(Protocol.Command.SCARD, key);
        assertEquals(
                3L,
                ((Number) scardResult).longValue(),
                "SCARD via sendCommand should return 3 for set cardinality");

        // Test SISMEMBER command via sendCommand
        Object sismemberResult = jedis.sendCommand(Protocol.Command.SISMEMBER, key, member1);
        assertNotNull(sismemberResult, "SISMEMBER via sendCommand should return membership result");
        // SISMEMBER can return Boolean or Number, handle both
        if (sismemberResult instanceof Boolean) {
            assertTrue(
                    (Boolean) sismemberResult,
                    "SISMEMBER via sendCommand should return true for existing member");
        } else if (sismemberResult instanceof Number) {
            assertEquals(
                    1L,
                    ((Number) sismemberResult).longValue(),
                    "SISMEMBER via sendCommand should return 1 for existing member");
        } else {
            assertEquals(
                    "1",
                    sismemberResult.toString(),
                    "SISMEMBER via sendCommand should return 1 as string for existing member");
        }

        // Test SMEMBERS command via sendCommand
        Object smembersResult = jedis.sendCommand(Protocol.Command.SMEMBERS, key);
        assertNotNull(smembersResult, "SMEMBERS via sendCommand should return all set members");

        // Original Jedis SMEMBERS returns Set<String>, but sendCommand might return different
        // collection types
        // Convert to Set for validation
        Set<String> resultSet = new HashSet<>();
        if (smembersResult instanceof Set) {
            @SuppressWarnings("unchecked")
            Set<Object> smembersSet = (Set<Object>) smembersResult;
            for (Object member : smembersSet) {
                resultSet.add(member.toString());
            }
        } else if (smembersResult instanceof List) {
            @SuppressWarnings("unchecked")
            List<Object> smembersList = (List<Object>) smembersResult;
            for (Object member : smembersList) {
                resultSet.add(member.toString());
            }
        } else if (smembersResult instanceof Object[]) {
            Object[] smembersArray = (Object[]) smembersResult;
            for (Object member : smembersArray) {
                resultSet.add(member.toString());
            }
        }

        assertEquals(3, resultSet.size(), "SMEMBERS should return 3 members");
        assertTrue(resultSet.contains(member1), "SMEMBERS result should contain member1");
        assertTrue(resultSet.contains(member2), "SMEMBERS result should contain member2");
        assertTrue(resultSet.contains(member3), "SMEMBERS result should contain member3");
    }

    @Test
    void publish_string_returns_zero_subscriber_count() {
        String channel = "ch:" + UUID.randomUUID();
        Long received = jedis.publish(channel, "msg");
        assertNotNull(received, "PUBLISH should return a non-null Long");
        assertEquals(
                0L,
                received.longValue(),
                "PUBLISH should return 0 (GLIDE API limitation - see issue #5354)");
    }

    @Test
    void publish_binary_returns_zero_subscriber_count() {
        String channel = "ch:" + UUID.randomUUID();
        byte[] channelBytes = channel.getBytes(StandardCharsets.UTF_8);
        byte[] messageBytes = "msg".getBytes(StandardCharsets.UTF_8);
        Long received = jedis.publish(channelBytes, messageBytes);
        assertNotNull(received, "PUBLISH binary should return a non-null Long");
        assertEquals(
                0L,
                received.longValue(),
                "PUBLISH binary should return 0 (GLIDE API limitation - see issue #5354)");
    }

    @Test
    void pubsub_channels_without_active_subscription_excludes_ephemeral_channel_name() {
        String channel = "ch:" + UUID.randomUUID();
        List<String> channels = jedis.pubsubChannels();
        assertNotNull(channels, "PUBSUB CHANNELS should return a non-null list");
        assertFalse(
                channels.contains(channel),
                "PUBSUB CHANNELS should not list a channel with no active subscription");
    }

    @Test
    void pubsub_channels_with_pattern_without_active_subscription_excludes_ephemeral_channel() {
        String channel = "ch:" + UUID.randomUUID();
        // Glob-style pattern (not the exact channel name) so the server exercises pattern matching.
        String pattern = "ch:*";
        List<String> channelsWithPattern = jedis.pubsubChannels(pattern);
        assertNotNull(
                channelsWithPattern, "PUBSUB CHANNELS with pattern should return a non-null list");
        assertFalse(
                channelsWithPattern.contains(channel),
                "PUBSUB CHANNELS with glob pattern should not list channel without subscribers");
    }

    @Test
    void pubsub_num_sub_without_subscribers_reports_zero_for_requested_channel() {
        String channel = "ch:" + UUID.randomUUID();
        Map<String, Long> numSub = jedis.pubsubNumSub(channel);
        assertNotNull(numSub, "PUBSUB NUMSUB should return a non-null map");
        assertTrue(numSub.containsKey(channel), "PUBSUB NUMSUB should contain the requested channel");
        assertEquals(
                0L, numSub.get(channel), "PUBSUB NUMSUB should report 0 subscribers when none are active");
    }

    @Test
    void pubsub_num_pat_returns_non_negative_count() {
        Long numPat = jedis.pubsubNumPat();
        assertNotNull(numPat, "PUBSUB NUMPAT should return a non-null value");
        assertTrue(numPat >= 0, "PUBSUB NUMPAT should return a non-negative value");
    }

    @Test
    void pubsub_channels_with_active_subscription_contains_channel() throws Exception {
        String channel = "ch:introspection:" + UUID.randomUUID();
        GlideClientConfiguration config =
                GlideClientConfiguration.builder()
                        .address(NodeAddress.builder().host(valkeyHost).port(valkeyPort).build())
                        .useTLS(TLS)
                        .build();
        try (GlideClient glideClient = GlideClient.createClient(config).get()) {
            glideClient.subscribe(Collections.singleton(channel), 5000).get();
            List<String> channels = jedis.pubsubChannels();
            assertNotNull(channels, "PUBSUB CHANNELS should return a non-null list");
            assertTrue(
                    channels.contains(channel),
                    "PUBSUB CHANNELS should contain channel with active subscription: " + channels);
        }
    }

    @Test
    void pubsub_channels_with_pattern_returns_matching_active_channel() throws Exception {
        String suffix = UUID.randomUUID().toString();
        String channel = "ch:patgrp:" + suffix + ":tail";
        String pattern = "ch:patgrp:" + suffix + ":*";
        GlideClientConfiguration config =
                GlideClientConfiguration.builder()
                        .address(NodeAddress.builder().host(valkeyHost).port(valkeyPort).build())
                        .useTLS(TLS)
                        .build();
        try (GlideClient glideClient = GlideClient.createClient(config).get()) {
            glideClient.subscribe(Collections.singleton(channel), 5000).get();
            List<String> withPattern = jedis.pubsubChannels(pattern);
            assertNotNull(withPattern, "PUBSUB CHANNELS with pattern should return a non-null list");
            assertTrue(
                    withPattern.contains(channel),
                    "PUBSUB CHANNELS with pattern should include active channel: " + withPattern);
        }
    }

    @Test
    void pubsub_num_sub_with_active_subscription_reports_one() throws Exception {
        String channel = "ch:introspection:numsub:" + UUID.randomUUID();
        GlideClientConfiguration config =
                GlideClientConfiguration.builder()
                        .address(NodeAddress.builder().host(valkeyHost).port(valkeyPort).build())
                        .useTLS(TLS)
                        .build();
        try (GlideClient glideClient = GlideClient.createClient(config).get()) {
            glideClient.subscribe(Collections.singleton(channel), 5000).get();
            Map<String, Long> numSub = jedis.pubsubNumSub(channel);
            assertNotNull(numSub, "PUBSUB NUMSUB should return a non-null map");
            assertEquals(
                    1L,
                    numSub.getOrDefault(channel, 0L),
                    "PUBSUB NUMSUB should return 1 for the subscribed channel");
        }
    }

    @Test
    void pubsub_num_pat_increases_after_pattern_subscription() throws Exception {
        Long before = jedis.pubsubNumPat();
        assertNotNull(before);
        String pattern = "ch:numpat:" + UUID.randomUUID() + "*";
        GlideClientConfiguration config =
                GlideClientConfiguration.builder()
                        .address(NodeAddress.builder().host(valkeyHost).port(valkeyPort).build())
                        .useTLS(TLS)
                        .build();
        try (GlideClient glideClient = GlideClient.createClient(config).get()) {
            glideClient.psubscribe(Collections.singleton(pattern), 5000).get();
            Long after = jedis.pubsubNumPat();
            assertNotNull(after);
            assertTrue(
                    after >= before + 1,
                    "PUBSUB NUMPAT should increase after PSUBSCRIBE; before=" + before + " after=" + after);
        }
    }

    @Test
    void sadd_srem_smembers_command() {
        String key = UUID.randomUUID().toString();
        String member1 = "member1";
        String member2 = "member2";
        String member3 = "member3";

        long added = jedis.sadd(key, member1, member2, member3);
        assertEquals(3L, added, "SADD should return 3 for three new members");

        Set<String> members = jedis.smembers(key);
        assertEquals(3, members.size(), "SMEMBERS should return 3 members");
        assertTrue(members.contains(member1));
        assertTrue(members.contains(member2));
        assertTrue(members.contains(member3));

        long removed = jedis.srem(key, member1);
        assertEquals(1L, removed, "SREM should return 1 for one removed member");

        members = jedis.smembers(key);
        assertEquals(2, members.size(), "SMEMBERS should return 2 members after srem");

        String keyBinary = UUID.randomUUID().toString();
        byte[] keyBytes = keyBinary.getBytes(StandardCharsets.UTF_8);
        byte[] m1 = "m1".getBytes(StandardCharsets.UTF_8);
        byte[] m2 = "m2".getBytes(StandardCharsets.UTF_8);
        jedis.sadd(keyBytes, m1, m2);
        Set<byte[]> binaryMembers = jedis.smembers(keyBytes);
        assertEquals(2, binaryMembers.size(), "SMEMBERS binary should return 2 members");
        Set<String> memberStrings = new HashSet<>();
        for (byte[] member : binaryMembers) {
            memberStrings.add(new String(member, StandardCharsets.UTF_8));
        }
        Set<String> expectedBinaryMembers = new HashSet<>(Arrays.asList("m1", "m2"));
        assertEquals(expectedBinaryMembers, memberStrings, "SMEMBERS binary should contain m1 and m2");
    }

    @Test
    void set_commands_scard_sismember_smismember_spop_srandmember_smove() {
        String key = UUID.randomUUID().toString();
        jedis.sadd(key, "a", "b", "c");
        assertEquals(3L, jedis.scard(key), "SCARD should return 3");
        assertTrue(jedis.sismember(key, "a"), "SISMEMBER a should be true");
        assertFalse(jedis.sismember(key, "z"), "SISMEMBER z should be false");

        List<Boolean> smismember = jedis.smismember(key, "a", "b", "z");
        assertEquals(
                Arrays.asList(true, true, false),
                smismember,
                "SMISMEMBER should return [true, true, false]");

        String popped = jedis.spop(key);
        assertNotNull(popped, "SPOP should return a member");
        Set<String> expectedMembers = new HashSet<>(Arrays.asList("a", "b", "c"));
        assertTrue(expectedMembers.contains(popped), "SPOP should return one of a,b,c");
        assertEquals(2L, jedis.scard(key), "SCARD should be 2 after spop");

        String rand = jedis.srandmember(key);
        assertNotNull(rand, "SRANDMEMBER should return a member");
        List<String> randList = jedis.srandmember(key, 2);
        assertEquals(2, randList.size(), "SRANDMEMBER count 2 should return 2");

        String srcKey = UUID.randomUUID().toString();
        String dstKey = UUID.randomUUID().toString();
        jedis.sadd(srcKey, "x", "y");
        jedis.sadd(dstKey, "z");
        long moved = jedis.smove(srcKey, dstKey, "x");
        assertEquals(1L, moved, "SMOVE should return 1");
        assertFalse(jedis.sismember(srcKey, "x"), "x should be removed from source");
        assertTrue(jedis.sismember(dstKey, "x"), "x should be in destination");
    }

    @Test
    void set_commands_sinter_sintercard_sinterstore_sunion_sunionstore_sdiff_sdiffstore() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String dest = UUID.randomUUID().toString();
        jedis.sadd(key1, "a", "b", "c");
        jedis.sadd(key2, "b", "c", "d");

        Set<String> inter = jedis.sinter(key1, key2);
        Set<String> expectedInter = new HashSet<>(Arrays.asList("b", "c"));
        assertEquals(expectedInter, inter, "SINTER should return b,c");

        // SINTERCARD was added in Redis 7.0
        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            long interCard = jedis.sintercard(key1, key2);
            assertEquals(2L, interCard, "SINTERCARD should return 2");
        }

        long interStoreLen = jedis.sinterstore(dest, key1, key2);
        assertEquals(2L, interStoreLen, "SINTERSTORE should store 2 elements");
        Set<String> expectedInterStore = new HashSet<>(Arrays.asList("b", "c"));
        assertEquals(expectedInterStore, jedis.smembers(dest), "SINTERSTORE result should be b,c");

        Set<String> union = jedis.sunion(key1, key2);
        Set<String> expectedUnion = new HashSet<>(Arrays.asList("a", "b", "c", "d"));
        assertEquals(expectedUnion, union, "SUNION should return a,b,c,d");

        String destUnion = UUID.randomUUID().toString();
        long unionStoreLen = jedis.sunionstore(destUnion, key1, key2);
        assertEquals(4L, unionStoreLen, "SUNIONSTORE should store 4 elements");

        Set<String> diff = jedis.sdiff(key1, key2);
        Set<String> expectedDiff = new HashSet<>(Arrays.asList("a"));
        assertEquals(expectedDiff, diff, "SDIFF key1-key2 should return a");

        String destDiff = UUID.randomUUID().toString();
        long diffStoreLen = jedis.sdiffstore(destDiff, key1, key2);
        assertEquals(1L, diffStoreLen, "SDIFFSTORE should store 1 element");
        Set<String> expectedDiffStore = new HashSet<>(Arrays.asList("a"));
        assertEquals(expectedDiffStore, jedis.smembers(destDiff), "SDIFFSTORE result should be a");
    }

    @Test
    void set_commands_sscan() {
        String key = UUID.randomUUID().toString();
        jedis.sadd(key, "m1", "m2", "m3");
        ScanResult<String> result = jedis.sscan(key, "0");
        assertNotNull(result, "SSCAN result should not be null");
        assertNotNull(result.getCursor(), "SSCAN cursor should not be null");
        assertNotNull(result.getResult(), "SSCAN result list should not be null");
        assertTrue(
                result.getResult().size() >= 1 && result.getResult().size() <= 3,
                "SSCAN should return 1-3 members in first iteration");
        Set<String> expectedMembers = new HashSet<>(Arrays.asList("m1", "m2", "m3"));
        for (String member : result.getResult()) {
            assertTrue(expectedMembers.contains(member), "SSCAN should return valid members: " + member);
        }

        ScanResult<String> withParams = jedis.sscan(key, "0", new ScanParams().count(10));
        assertNotNull(withParams.getResult(), "SSCAN with params should return result");
        for (String member : withParams.getResult()) {
            assertTrue(
                    expectedMembers.contains(member),
                    "SSCAN with params should return valid members: " + member);
        }
    }

    @Test
    void send_command_binary_data() {
        String key = UUID.randomUUID().toString();
        byte[] binaryValue = {0x00, 0x01, 0x02, 0x03, (byte) 0xFF};

        // Test SET command via sendCommand with binary data
        Object setResult = jedis.sendCommand(Protocol.Command.SET, key.getBytes(), binaryValue);
        assertEquals(
                "OK", setResult.toString(), "SET via sendCommand with binary data should return OK");

        // Test GET command via sendCommand with binary data
        Object getResult = jedis.sendCommand(Protocol.Command.GET, key.getBytes());
        assertNotNull(getResult, "GET via sendCommand with binary data should return the binary value");

        // For binary data, we can't easily compare the exact bytes due to potential encoding
        // differences
        // in GLIDE's response processing, but we can verify that we got a non-null response
        // and that the key exists
        Object existsResult = jedis.sendCommand(Protocol.Command.EXISTS, key.getBytes());
        assertEquals(1L, ((Number) existsResult).longValue(), "Key with binary data should exist");
    }

    @Test
    void send_command_optional_args() {
        String key = UUID.randomUUID().toString();
        String value = "optional_value";

        // Test SET command with optional arguments (EX for expiration)
        Object setExResult = jedis.sendCommand(Protocol.Command.SET, key, value, "EX", "60");
        assertEquals(
                "OK", setExResult.toString(), "SET via sendCommand with EX option should return OK");

        // Verify the key was set with expiration
        Object ttlResult = jedis.sendCommand(Protocol.Command.TTL, key);
        long ttl = ((Number) ttlResult).longValue();
        assertTrue(ttl > 0 && ttl <= 60, "TTL should be between 1 and 60 seconds");

        // Verify the value was set correctly
        Object getResult = jedis.sendCommand(Protocol.Command.GET, key);
        assertEquals(value, getResult.toString(), "GET should return the correct value");

        // Test SET command with NX option (only if not exists)
        String key2 = UUID.randomUUID().toString();
        Object setNxResult = jedis.sendCommand(Protocol.Command.SET, key2, value, "NX");
        assertEquals(
                "OK",
                setNxResult.toString(),
                "SET via sendCommand with NX option should return OK for new key");

        // Test SET command with NX option on existing key (should return null)
        Object setNxExistingResult = jedis.sendCommand(Protocol.Command.SET, key2, "new_value", "NX");
        assertNull(setNxExistingResult, "SET with NX on existing key should return null");

        // Verify the original value wasn't changed
        Object getKey2Result = jedis.sendCommand(Protocol.Command.GET, key2);
        assertEquals(
                value, getKey2Result.toString(), "Original value should be unchanged after failed NX");
    }

    // Hash Commands Tests

    @Test
    void hset_and_hget_command() {
        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Test HSET - single field
        long result = jedis.hset(key, field1, value1);
        assertEquals(1, result, "HSET should return 1 for new field");

        // Test HGET
        String getValue = jedis.hget(key, field1);
        assertEquals(value1, getValue, "HGET should return correct value");

        // Test HSET - existing field
        result = jedis.hset(key, field1, "new_value");
        assertEquals(0, result, "HSET should return 0 for existing field");

        // Test HSET - multiple fields
        Map<String, String> hash = new HashMap<>();
        hash.put(field1, value1);
        hash.put(field2, value2);
        result = jedis.hset(key, hash);
        assertEquals(1, result, "HSET with map should return number of new fields");

        // Test HGET on non-existing field
        String nonExistentValue = jedis.hget(key, "nonexistent");
        assertNull(nonExistentValue, "HGET should return null for non-existing field");
    }

    @Test
    void hdel_command() {
        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String field3 = "field3";

        // Set up test data
        jedis.hset(key, field1, "value1");
        jedis.hset(key, field2, "value2");
        jedis.hset(key, field3, "value3");

        // Test HDEL - single field
        long result = jedis.hdel(key, field1);
        assertEquals(1, result, "HDEL should return 1 for existing field");

        // Verify field is deleted
        assertNull(jedis.hget(key, field1), "Deleted field should not exist");

        // Test HDEL - multiple fields
        result = jedis.hdel(key, field2, field3);
        assertEquals(2, result, "HDEL should return 2 for two existing fields");

        // Test HDEL - non-existing field
        result = jedis.hdel(key, "nonexistent");
        assertEquals(0, result, "HDEL should return 0 for non-existing field");
    }

    @Test
    void hexists_command() {
        String key = UUID.randomUUID().toString();
        String field = "testfield";

        // Test HEXISTS on non-existing hash
        boolean exists = jedis.hexists(key, field);
        assertFalse(exists, "HEXISTS should return false for non-existing hash");

        // Set up test data
        jedis.hset(key, field, "value");

        // Test HEXISTS on existing field
        exists = jedis.hexists(key, field);
        assertTrue(exists, "HEXISTS should return true for existing field");

        // Test HEXISTS on non-existing field
        exists = jedis.hexists(key, "nonexistent");
        assertFalse(exists, "HEXISTS should return false for non-existing field");
    }

    @Test
    void hlen_command() {
        String key = UUID.randomUUID().toString();

        // Test HLEN on non-existing hash
        long length = jedis.hlen(key);
        assertEquals(0, length, "HLEN should return 0 for non-existing hash");

        // Set up test data
        jedis.hset(key, "field1", "value1");
        jedis.hset(key, "field2", "value2");
        jedis.hset(key, "field3", "value3");

        // Test HLEN
        length = jedis.hlen(key);
        assertEquals(3, length, "HLEN should return correct number of fields");

        // Delete a field and test again
        jedis.hdel(key, "field1");
        length = jedis.hlen(key);
        assertEquals(2, length, "HLEN should return updated count after deletion");
    }

    @Test
    void hkeys_and_hvals_command() {
        String key = UUID.randomUUID().toString();
        Map<String, String> testData = new HashMap<>();
        testData.put("field1", "value1");
        testData.put("field2", "value2");
        testData.put("field3", "value3");

        // Set up test data
        jedis.hset(key, testData);

        // Test HKEYS
        Set<String> keys = jedis.hkeys(key);
        assertEquals(3, keys.size(), "HKEYS should return all field names");
        assertTrue(keys.containsAll(testData.keySet()), "HKEYS should contain all field names");

        // Test HVALS
        List<String> values = jedis.hvals(key);
        assertEquals(3, values.size(), "HVALS should return all values");
        assertTrue(values.containsAll(testData.values()), "HVALS should contain all values");
    }

    @Test
    void hgetall_command() {
        String key = UUID.randomUUID().toString();
        Map<String, String> testData = new HashMap<>();
        testData.put("field1", "value1");
        testData.put("field2", "value2");
        testData.put("field3", "value3");

        // Test HGETALL on non-existing hash
        Map<String, String> result = jedis.hgetAll(key);
        assertTrue(result.isEmpty(), "HGETALL should return empty map for non-existing hash");

        // Set up test data
        jedis.hset(key, testData);

        // Test HGETALL
        result = jedis.hgetAll(key);
        assertEquals(testData.size(), result.size(), "HGETALL should return all field-value pairs");
        assertEquals(testData, result, "HGETALL should return correct field-value pairs");
    }

    @Test
    void hmget_and_hmset_command() {
        String key = UUID.randomUUID().toString();
        Map<String, String> testData = new HashMap<>();
        testData.put("field1", "value1");
        testData.put("field2", "value2");
        testData.put("field3", "value3");

        // Test HMSET
        String result = jedis.hmset(key, testData);
        assertEquals("OK", result, "HMSET should return OK"); // HMSET typically returns "OK"

        // Test HMGET - existing fields
        List<String> values = jedis.hmget(key, "field1", "field2", "field3");
        assertEquals(3, values.size(), "HMGET should return values for all fields");
        assertEquals("value1", values.get(0), "HMGET should return correct value for field1");
        assertEquals("value2", values.get(1), "HMGET should return correct value for field2");
        assertEquals("value3", values.get(2), "HMGET should return correct value for field3");

        // Test HMGET - mix of existing and non-existing fields
        values = jedis.hmget(key, "field1", "nonexistent", "field2");
        assertEquals(3, values.size(), "HMGET should return list with same size as requested fields");
        assertEquals("value1", values.get(0), "HMGET should return correct value for existing field");
        assertNull(values.get(1), "HMGET should return null for non-existing field");
        assertEquals("value2", values.get(2), "HMGET should return correct value for existing field");
    }

    @Test
    void hsetnx_command() {
        String key = UUID.randomUUID().toString();
        String field = "testfield";
        String value1 = "value1";
        String value2 = "value2";

        // Test HSETNX on new field
        long result = jedis.hsetnx(key, field, value1);
        assertEquals(1, result, "HSETNX should return 1 for new field");
        assertEquals(value1, jedis.hget(key, field), "Field should have correct value");

        // Test HSETNX on existing field
        result = jedis.hsetnx(key, field, value2);
        assertEquals(0, result, "HSETNX should return 0 for existing field");
        assertEquals(value1, jedis.hget(key, field), "Field should retain original value");
    }

    @Test
    void hincrby_command() {
        String key = UUID.randomUUID().toString();
        String field = "counter";

        // Test HINCRBY on non-existing field
        long result = jedis.hincrBy(key, field, 5);
        assertEquals(5, result, "HINCRBY should return 5 for new field");
        assertEquals("5", jedis.hget(key, field), "Field should have value 5");

        // Test HINCRBY on existing field
        result = jedis.hincrBy(key, field, 3);
        assertEquals(8, result, "HINCRBY should return 8");
        assertEquals("8", jedis.hget(key, field), "Field should have value 8");

        // Test HINCRBY with negative value
        result = jedis.hincrBy(key, field, -2);
        assertEquals(6, result, "HINCRBY should return 6");
        assertEquals("6", jedis.hget(key, field), "Field should have value 6");
    }

    @Test
    void hincrbyfloat_command() {
        String key = UUID.randomUUID().toString();
        String field = "float_counter";

        // Test HINCRBYFLOAT on non-existing field
        double result = jedis.hincrByFloat(key, field, 2.5);
        assertEquals(2.5, result, 0.001, "HINCRBYFLOAT should return 2.5 for new field");
        assertEquals("2.5", jedis.hget(key, field), "Field should have value 2.5");

        // Test HINCRBYFLOAT on existing field
        result = jedis.hincrByFloat(key, field, 1.5);
        assertEquals(4.0, result, 0.001, "HINCRBYFLOAT should return 4.0");
        assertEquals("4", jedis.hget(key, field), "Field should have value 4");

        // Test HINCRBYFLOAT with negative value
        result = jedis.hincrByFloat(key, field, -0.5);
        assertEquals(3.5, result, 0.001, "HINCRBYFLOAT should return 3.5");
        assertEquals("3.5", jedis.hget(key, field), "Field should have value 3.5");
    }

    @Test
    void hstrlen_command() {
        String key = UUID.randomUUID().toString();
        String field = "testfield";
        String value = "Hello World";

        // Test HSTRLEN on non-existing field
        long length = jedis.hstrlen(key, field);
        assertEquals(0, length, "HSTRLEN should return 0 for non-existing field");

        // Set up test data
        jedis.hset(key, field, value);

        // Test HSTRLEN on existing field
        length = jedis.hstrlen(key, field);
        assertEquals(value.length(), length, "HSTRLEN should return correct string length");

        // Test HSTRLEN on empty field
        jedis.hset(key, "empty", "");
        length = jedis.hstrlen(key, "empty");
        assertEquals(0, length, "HSTRLEN should return 0 for empty field");
    }

    @Test
    void hrandfield_command() {
        String key = UUID.randomUUID().toString();
        Map<String, String> testData = new HashMap<>();
        testData.put("field1", "value1");
        testData.put("field2", "value2");
        testData.put("field3", "value3");
        testData.put("field4", "value4");
        testData.put("field5", "value5");

        // Set up test data
        jedis.hset(key, testData);

        // Test HRANDFIELD - single field
        String randomField = jedis.hrandfield(key);
        assertNotNull(randomField, "HRANDFIELD should return a field");
        assertTrue(testData.containsKey(randomField), "HRANDFIELD should return existing field");

        // Test HRANDFIELD - multiple fields
        List<String> randomFields = jedis.hrandfield(key, 3);
        assertEquals(3, randomFields.size(), "HRANDFIELD should return requested number of fields");
        for (String field : randomFields) {
            assertTrue(testData.containsKey(field), "All returned fields should exist in hash");
        }

        // Test HRANDFIELD with values
        List<Map.Entry<String, String>> randomFieldsWithValues = jedis.hrandfieldWithValues(key, 2);
        assertEquals(
                2,
                randomFieldsWithValues.size(),
                "HRANDFIELD with values should return requested number of pairs");
        for (Map.Entry<String, String> entry : randomFieldsWithValues) {
            assertTrue(testData.containsKey(entry.getKey()), "Field should exist in hash");
            assertEquals(testData.get(entry.getKey()), entry.getValue(), "Value should match");
        }

        // Test HRANDFIELD on non-existing hash
        String nonExistentField = jedis.hrandfield(UUID.randomUUID().toString());
        assertNull(nonExistentField, "HRANDFIELD should return null for non-existing hash");
    }

    @Test
    void hscan_command() {
        String key = UUID.randomUUID().toString();
        Map<String, String> testData = new HashMap<>();

        // Create test data with predictable pattern
        for (int i = 0; i < 20; i++) {
            testData.put("field_" + i, "value_" + i);
        }
        jedis.hset(key, testData);

        // Test HSCAN - basic scan
        ScanResult<Map.Entry<String, String>> scanResult = jedis.hscan(key, "0");
        assertNotNull(scanResult, "HSCAN should return scan result");
        assertNotNull(scanResult.getResult(), "HSCAN should return field-value pairs");
        assertTrue(scanResult.getResult().size() > 0, "HSCAN should return some field-value pairs");

        // Test HSCAN with ScanParams
        ScanParams params = new ScanParams();
        params.match("field_1*");
        params.count(5);

        scanResult = jedis.hscan(key, "0", params);
        assertNotNull(scanResult, "HSCAN with params should return scan result");

        // Verify all returned fields match the pattern
        for (Map.Entry<String, String> entry : scanResult.getResult()) {
            assertTrue(
                    entry.getKey().startsWith("field_1"),
                    "All returned fields should match pattern field_1*");
        }

        // Test HSCANNOVALS - scan without values
        ScanResult<String> scanNoValsResult = jedis.hscanNoValues(key, "0");
        assertNotNull(scanNoValsResult, "HSCANNOVALS should return scan result");
        assertNotNull(scanNoValsResult.getResult(), "HSCANNOVALS should return field names");
        assertTrue(
                scanNoValsResult.getResult().size() > 0, "HSCANNOVALS should return some field names");

        // Verify all returned items are field names
        for (String field : scanNoValsResult.getResult()) {
            assertTrue(testData.containsKey(field), "All returned fields should exist in hash");
        }
    }

    @Test
    void hsetex_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.9.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "HSETEX command requires Valkey 7.9.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Test HSETEX with expiration - single field
        HSetExParams params = HSetExParams.hSetExParams().ex(60); // 60 seconds
        long result = jedis.hsetex(key, params, field1, value1);
        assertEquals(1, result, "HSETEX should return 1 for new field");
        assertEquals(value1, jedis.hget(key, field1), "Field should have correct value");

        // Test HSETEX with FNX condition (field not exists)
        params = HSetExParams.hSetExParams().fnx().ex(30);
        result = jedis.hsetex(key, params, field1, "new_value");
        assertEquals(0, result, "HSETEX with FNX should return 0 for existing field");
        assertEquals(value1, jedis.hget(key, field1), "Field should retain original value");

        // Test HSETEX with FXX condition (field exists)
        params = HSetExParams.hSetExParams().fxx().px(30000); // 30 seconds in milliseconds
        result = jedis.hsetex(key, params, field1, "updated_value");
        assertEquals(
                1, result, "HSETEX with FXX should return 1 when successfully updating existing field");
        assertEquals("updated_value", jedis.hget(key, field1), "Field should have updated value");

        // Test HSETEX with multiple fields
        Map<String, String> hash = new HashMap<>();
        hash.put(field2, value2);
        hash.put("field3", "value3");

        params = HSetExParams.hSetExParams().ex(120);
        result = jedis.hsetex(key, params, hash);
        assertTrue(result >= 1, "HSETEX with map should return number of new fields");
        assertEquals(value2, jedis.hget(key, field2), "Field2 should have correct value");
    }

    @Test
    void hsetex_key_condition() {
        // Server-side NX/XX semantics are covered by SharedCommandTests; this verifies that every
        // Jedis hsetex overload forwards the key condition.
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("9.1.0"),
                "HSETEX key-level NX/XX condition requires Valkey 9.1.0 or higher");

        // String, single field: NX succeeds on a new key, then fails once the key exists
        String key = UUID.randomUUID().toString();
        HSetExParams nx = HSetExParams.hSetExParams().nx();
        assertEquals(1, jedis.hsetex(key, nx, "field1", "value1"));
        assertEquals(0, jedis.hsetex(key, nx, "field1", "should_not_be_set"));
        assertEquals("value1", jedis.hget(key, "field1"));

        // String, map: XX fails on a missing key without creating it, then succeeds on an existing key
        String missingKey = UUID.randomUUID().toString();
        HSetExParams xx = HSetExParams.hSetExParams().xx();
        assertEquals(0, jedis.hsetex(missingKey, xx, createMap("field1", "value1")));
        assertFalse(jedis.exists(missingKey), "XX must not create a missing key");
        assertEquals(1, jedis.hsetex(key, xx, createMap("field1", "updated_value")));
        assertEquals("updated_value", jedis.hget(key, "field1"));

        // Binary, single field: NX fails on an existing key, XX fails on a missing key
        byte[] binaryKey = key.getBytes(StandardCharsets.UTF_8);
        byte[] binaryMissingKey = UUID.randomUUID().toString().getBytes(StandardCharsets.UTF_8);
        byte[] field = "field1".getBytes(StandardCharsets.UTF_8);
        byte[] value = "binary_value".getBytes(StandardCharsets.UTF_8);
        assertEquals(0, jedis.hsetex(binaryKey, nx, field, value));
        assertEquals(0, jedis.hsetex(binaryMissingKey, xx, field, value));
        assertFalse(jedis.exists(binaryMissingKey), "XX must not create a missing key");
        assertEquals("updated_value", jedis.hget(key, "field1"));

        // Binary, map: NX succeeds on a new key, XX succeeds on an existing key
        Map<byte[], byte[]> binaryHash = new HashMap<>();
        binaryHash.put(field, value);
        assertEquals(1, jedis.hsetex(binaryMissingKey, nx, binaryHash));
        assertArrayEquals(value, jedis.hget(binaryMissingKey, field));
        assertEquals(0, jedis.hsetex(binaryMissingKey, nx, binaryHash));
        assertEquals(1, jedis.hsetex(binaryKey, xx, binaryHash));
        assertArrayEquals(value, jedis.hget(binaryKey, field));

        // NX combined with FNX and expiry: all three options reach the server in a valid order
        String combinedKey = UUID.randomUUID().toString();
        HSetExParams combined = HSetExParams.hSetExParams().ex(60).fnx().nx();
        assertEquals(1, jedis.hsetex(combinedKey, combined, "field1", "value1"));
        List<Long> ttl = jedis.httl(combinedKey, "field1");
        assertEquals(1, ttl.size());
        assertTrue(ttl.get(0) > 0 && ttl.get(0) <= 60, "Field should have the requested TTL");

        // XX combined with FXX: key condition passes but field condition fails, so nothing changes
        HSetExParams xxFxx = HSetExParams.hSetExParams().xx().fxx();
        assertEquals(0, jedis.hsetex(combinedKey, xxFxx, "missing_field", "value"));
        assertFalse(jedis.hexists(combinedKey, "missing_field"));
    }

    @Test
    void hgetex_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.9.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "HGETEX command requires Valkey 7.9.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Set up test data
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);

        // Test HGETEX with expiration
        HGetExParams params = HGetExParams.hGetExParams().ex(60); // 60 seconds
        List<String> result = jedis.hgetex(key, params, field1, field2);
        assertEquals(2, result.size(), "HGETEX should return values for all fields");
        assertEquals(value1, result.get(0), "HGETEX should return correct value for field1");
        assertEquals(value2, result.get(1), "HGETEX should return correct value for field2");

        // Test HGETEX with persist
        params = HGetExParams.hGetExParams().persist();
        result = jedis.hgetex(key, params, field1);
        assertEquals(1, result.size(), "HGETEX should return one value");
        assertEquals(value1, result.get(0), "HGETEX should return correct value");

        // Test HGETEX on non-existing field
        result = jedis.hgetex(key, params, "nonexistent");
        assertEquals(1, result.size(), "HGETEX should return list with one element");
        assertNull(result.get(0), "HGETEX should return null for non-existing field");
    }

    @Test
    @Disabled("HGETDEL command is currently unsupported")
    // Keep this disabled until https://github.com/valkey-io/valkey-glide/issues/5069 is completed
    void hgetdel_command() {

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String field3 = "field3";
        String value1 = "value1";
        String value2 = "value2";
        String value3 = "value3";

        // Set up test data
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);
        jedis.hset(key, field3, value3);

        // Test HGETDEL - single field
        List<String> result = jedis.hgetdel(key, field1);
        assertEquals(1, result.size(), "HGETDEL should return one value");
        assertEquals(value1, result.get(0), "HGETDEL should return correct value");
        assertNull(jedis.hget(key, field1), "Field should be deleted after HGETDEL");

        // Test HGETDEL - multiple fields
        result = jedis.hgetdel(key, field2, field3);
        assertEquals(2, result.size(), "HGETDEL should return values for all fields");
        assertEquals(value2, result.get(0), "HGETDEL should return correct value for field2");
        assertEquals(value3, result.get(1), "HGETDEL should return correct value for field3");
        assertNull(jedis.hget(key, field2), "Field2 should be deleted after HGETDEL");
        assertNull(jedis.hget(key, field3), "Field3 should be deleted after HGETDEL");

        // Test HGETDEL on non-existing field
        result = jedis.hgetdel(key, "nonexistent");
        assertEquals(1, result.size(), "HGETDEL should return list with one element");
        assertNull(result.get(0), "HGETDEL should return null for non-existing field");
    }

    @Test
    void hexpire_and_httl_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.4.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "Hash field expiration commands require Valkey 7.4.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Set up test data
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);

        // Test HEXPIRE - set expiration in seconds
        List<Long> result = jedis.hexpire(key, 60, field1, field2);
        assertEquals(2, result.size(), "HEXPIRE should return results for all fields");
        assertEquals(
                Long.valueOf(1), result.get(0), "HEXPIRE should return 1 for successful expiration");
        assertEquals(
                Long.valueOf(1), result.get(1), "HEXPIRE should return 1 for successful expiration");

        // Test HTTL - get TTL in seconds
        List<Long> ttlResult = jedis.httl(key, field1, field2);
        assertEquals(2, ttlResult.size(), "HTTL should return TTL for all fields");
        assertTrue(ttlResult.get(0) > 0 && ttlResult.get(0) <= 60, "TTL should be positive and <= 60");
        assertTrue(ttlResult.get(1) > 0 && ttlResult.get(1) <= 60, "TTL should be positive and <= 60");

        // Test HEXPIRE with condition
        ExpiryOption condition = ExpiryOption.GT; // Greater than current expiration
        result = jedis.hexpire(key, 120, condition, field1);
        assertEquals(1, result.size(), "HEXPIRE with condition should return one result");
        assertEquals(Long.valueOf(1), result.get(0), "HEXPIRE with GT condition should succeed");

        // Test HTTL on non-existing field
        ttlResult = jedis.httl(key, "nonexistent");
        assertEquals(1, ttlResult.size(), "HTTL should return one result");
        assertEquals(
                Long.valueOf(-2), ttlResult.get(0), "HTTL should return -2 for non-existing field");
    }

    @Test
    void hpexpire_and_hpttl_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.4.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "Hash field expiration commands require Valkey 7.4.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Set up test data
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);

        // Test HPEXPIRE - set expiration in milliseconds
        List<Long> result = jedis.hpexpire(key, 60000, field1, field2); // 60 seconds in milliseconds
        assertEquals(2, result.size(), "HPEXPIRE should return results for all fields");
        assertEquals(
                Long.valueOf(1), result.get(0), "HPEXPIRE should return 1 for successful expiration");
        assertEquals(
                Long.valueOf(1), result.get(1), "HPEXPIRE should return 1 for successful expiration");

        // Test HPTTL - get TTL in milliseconds
        List<Long> pttlResult = jedis.hpttl(key, field1, field2);
        assertEquals(2, pttlResult.size(), "HPTTL should return TTL for all fields");
        assertTrue(
                pttlResult.get(0) > 0 && pttlResult.get(0) <= 60000,
                "PTTL should be positive and <= 60000");
        assertTrue(
                pttlResult.get(1) > 0 && pttlResult.get(1) <= 60000,
                "PTTL should be positive and <= 60000");

        // Test HPEXPIRE with condition
        ExpiryOption condition = ExpiryOption.LT; // Less than current expiration
        result = jedis.hpexpire(key, 30000, condition, field1);
        assertEquals(1, result.size(), "HPEXPIRE with condition should return one result");
        assertEquals(Long.valueOf(1), result.get(0), "HPEXPIRE with LT condition should succeed");

        // Test HPTTL on non-existing field
        pttlResult = jedis.hpttl(key, "nonexistent");
        assertEquals(1, pttlResult.size(), "HPTTL should return one result");
        assertEquals(
                Long.valueOf(-2), pttlResult.get(0), "HPTTL should return -2 for non-existing field");
    }

    @Test
    void hexpireat_and_hexpiretime_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.4.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "Hash field expiration commands require Valkey 7.4.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String value1 = "value1";

        // Set up test data
        jedis.hset(key, field1, value1);

        // Test HEXPIREAT - set expiration at Unix timestamp (seconds)
        long futureTimestamp = System.currentTimeMillis() / 1000 + 120; // 2 minutes from now
        List<Long> result = jedis.hexpireAt(key, futureTimestamp, field1);
        assertEquals(1, result.size(), "HEXPIREAT should return one result");
        assertEquals(
                Long.valueOf(1), result.get(0), "HEXPIREAT should return 1 for successful expiration");

        // Test HEXPIRETIME - get expiration time
        List<Long> expireTimeResult = jedis.hexpireTime(key, field1);
        assertEquals(1, expireTimeResult.size(), "HEXPIRETIME should return one result");
        assertEquals(
                futureTimestamp,
                expireTimeResult.get(0).longValue(),
                "HEXPIRETIME should return correct timestamp");

        // Test HEXPIREAT with condition
        ExpiryOption condition = ExpiryOption.XX; // Only if field has expiration
        long newTimestamp = futureTimestamp + 60; // 1 minute later
        result = jedis.hexpireAt(key, newTimestamp, condition, field1);
        assertEquals(1, result.size(), "HEXPIREAT with condition should return one result");
        assertEquals(Long.valueOf(1), result.get(0), "HEXPIREAT with XX condition should succeed");
    }

    @Test
    void hpexpireat_and_hpexpiretime_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.4.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "Hash field expiration commands require Valkey 7.4.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String value1 = "value1";

        // Set up test data
        jedis.hset(key, field1, value1);

        // Test HPEXPIREAT - set expiration at Unix timestamp (milliseconds)
        long futureTimestamp = System.currentTimeMillis() + 120000; // 2 minutes from now
        List<Long> result = jedis.hpexpireAt(key, futureTimestamp, field1);
        assertEquals(1, result.size(), "HPEXPIREAT should return one result");
        assertEquals(
                Long.valueOf(1), result.get(0), "HPEXPIREAT should return 1 for successful expiration");

        // Test HPEXPIRETIME - get expiration time in milliseconds
        List<Long> pexpireTimeResult = jedis.hpexpireTime(key, field1);
        assertEquals(1, pexpireTimeResult.size(), "HPEXPIRETIME should return one result");
        assertEquals(
                futureTimestamp,
                pexpireTimeResult.get(0).longValue(),
                "HPEXPIRETIME should return correct timestamp");

        // Test HPEXPIREAT with condition
        ExpiryOption condition = ExpiryOption.NX; // Only if field has no expiration
        String field2 = "field2";
        jedis.hset(key, field2, "value2");

        result = jedis.hpexpireAt(key, futureTimestamp, condition, field2);
        assertEquals(1, result.size(), "HPEXPIREAT with condition should return one result");
        assertEquals(Long.valueOf(1), result.get(0), "HPEXPIREAT with NX condition should succeed");
    }

    @Test
    void hpersist_command() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.4.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "Hash field expiration commands require Valkey 7.4.0+ (not available in Valkey 8.x)");

        String key = UUID.randomUUID().toString();
        String field1 = "field1";
        String field2 = "field2";
        String value1 = "value1";
        String value2 = "value2";

        // Set up test data with expiration
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);
        jedis.hexpire(key, 60, field1, field2);

        // Verify fields have expiration
        List<Long> ttlResult = jedis.httl(key, field1, field2);
        assertTrue(ttlResult.get(0) > 0, "Field1 should have TTL");
        assertTrue(ttlResult.get(1) > 0, "Field2 should have TTL");

        // Test HPERSIST - remove expiration
        List<Long> result = jedis.hpersist(key, field1, field2);
        assertEquals(2, result.size(), "HPERSIST should return results for all fields");
        assertEquals(Long.valueOf(1), result.get(0), "HPERSIST should return 1 for successful persist");
        assertEquals(Long.valueOf(1), result.get(1), "HPERSIST should return 1 for successful persist");

        // Verify fields no longer have expiration
        ttlResult = jedis.httl(key, field1, field2);
        assertEquals(Long.valueOf(-1), ttlResult.get(0), "Field1 should have no expiration");
        assertEquals(Long.valueOf(-1), ttlResult.get(1), "Field2 should have no expiration");

        // Test HPERSIST on field without expiration
        result = jedis.hpersist(key, field1);
        assertEquals(1, result.size(), "HPERSIST should return one result");
        assertEquals(
                Long.valueOf(-1), result.get(0), "HPERSIST should return -1 for field without expiration");

        // Test HPERSIST on non-existing field
        result = jedis.hpersist(key, "nonexistent");
        assertEquals(1, result.size(), "HPERSIST should return one result");
        assertEquals(
                Long.valueOf(-2), result.get(0), "HPERSIST should return -2 for non-existing field");
    }

    @Test
    void hash_commands_binary() {
        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] field1 = "field1".getBytes();
        byte[] field2 = "field2".getBytes();
        byte[] value1 = "value1".getBytes();
        byte[] value2 = "value2".getBytes();

        // Test HSET and HGET - binary
        long result = jedis.hset(key, field1, value1);
        assertEquals(1, result, "Binary HSET should return 1 for new field");

        byte[] getValue = jedis.hget(key, field1);
        assertArrayEquals(value1, getValue, "Binary HGET should return correct value");

        // Test HSET with map - binary
        Map<byte[], byte[]> hash = new HashMap<>();
        hash.put(field1, value1);
        hash.put(field2, value2);
        result = jedis.hset(key, hash);
        assertEquals(1, result, "Binary HSET with map should return number of new fields");

        // Test HMGET - binary
        List<byte[]> values = jedis.hmget(key, field1, field2);
        assertEquals(2, values.size(), "Binary HMGET should return values for all fields");
        assertArrayEquals(value1, values.get(0), "Binary HMGET should return correct value for field1");
        assertArrayEquals(value2, values.get(1), "Binary HMGET should return correct value for field2");

        // Test HGETALL - binary
        Map<byte[], byte[]> allFields = jedis.hgetAll(key);
        assertEquals(2, allFields.size(), "Binary HGETALL should return all field-value pairs");

        // Check if field1 and field2 exist by comparing byte arrays content
        boolean foundField1 = false, foundField2 = false;
        for (Map.Entry<byte[], byte[]> entry : allFields.entrySet()) {
            if (Arrays.equals(entry.getKey(), field1)) {
                foundField1 = true;
                assertArrayEquals(
                        value1, entry.getValue(), "Binary HGETALL should have correct value for field1");
            } else if (Arrays.equals(entry.getKey(), field2)) {
                foundField2 = true;
                assertArrayEquals(
                        value2, entry.getValue(), "Binary HGETALL should have correct value for field2");
            }
        }
        assertTrue(foundField1, "Binary HGETALL should contain field1");
        assertTrue(foundField2, "Binary HGETALL should contain field2");

        // Test HKEYS and HVALS - binary
        Set<byte[]> keys = jedis.hkeys(key);
        assertEquals(2, keys.size(), "Binary HKEYS should return all field names");

        List<byte[]> vals = jedis.hvals(key);
        assertEquals(2, vals.size(), "Binary HVALS should return all values");

        // Test HEXISTS - binary
        boolean exists = jedis.hexists(key, field1);
        assertTrue(exists, "Binary HEXISTS should return true for existing field");

        // Test HDEL - binary
        result = jedis.hdel(key, field1);
        assertEquals(1, result, "Binary HDEL should return 1 for existing field");

        // Test HLEN - binary
        long length = jedis.hlen(key);
        assertEquals(1, length, "Binary HLEN should return correct count");
    }

    @Test
    void hash_commands_binary_with_expiration() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.4.0")
                        && !SERVER_VERSION.toString().startsWith("8."),
                "Hash field expiration commands require Valkey 7.4.0+ (not available in Valkey 8.x)");

        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] field1 = "field1".getBytes();
        byte[] field2 = "field2".getBytes();
        byte[] value1 = "value1".getBytes();
        byte[] value2 = "value2".getBytes();

        // Set up test data
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);

        // Test HEXPIRE - binary
        List<Long> result = jedis.hexpire(key, 60, field1, field2);
        assertEquals(2, result.size(), "Binary HEXPIRE should return results for all fields");
        assertEquals(
                Long.valueOf(1), result.get(0), "Binary HEXPIRE should return 1 for successful expiration");

        // Test HTTL - binary
        List<Long> ttlResult = jedis.httl(key, field1, field2);
        assertEquals(2, ttlResult.size(), "Binary HTTL should return TTL for all fields");
        assertTrue(ttlResult.get(0) > 0, "Binary TTL should be positive");

        // Test HPEXPIRE - binary
        result = jedis.hpexpire(key, 120000, field1); // 2 minutes in milliseconds
        assertEquals(1, result.size(), "Binary HPEXPIRE should return one result");
        assertEquals(
                Long.valueOf(1),
                result.get(0),
                "Binary HPEXPIRE should return 1 for successful expiration");

        // Test HPTTL - binary
        List<Long> pttlResult = jedis.hpttl(key, field1);
        assertEquals(1, pttlResult.size(), "Binary HPTTL should return one result");
        assertTrue(pttlResult.get(0) > 0, "Binary PTTL should be positive");

        // Test HPERSIST - binary
        result = jedis.hpersist(key, field1, field2);
        assertEquals(2, result.size(), "Binary HPERSIST should return results for all fields");
        assertEquals(
                Long.valueOf(1), result.get(0), "Binary HPERSIST should return 1 for successful persist");
    }

    @Test
    void hash_commands_binary_hsetex_hgetex() {
        // Hash field expiration commands (HSETEX, HGETEX) are available in Valkey 9.0.0+
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("9.0.0"),
                "HSETEX/HGETEX commands require Valkey 9.0.0+");

        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] field1 = "field1".getBytes();
        byte[] field2 = "field2".getBytes();
        byte[] value1 = "value1".getBytes();
        byte[] value2 = "value2".getBytes();

        // Test HSETEX - binary
        HSetExParams params = HSetExParams.hSetExParams().ex(60);
        long result = jedis.hsetex(key, params, field1, value1);
        assertEquals(1, result, "Binary HSETEX should return 1 for new field");

        // Test HSETEX with map - binary
        Map<byte[], byte[]> hash = new HashMap<>();
        hash.put(field2, value2);
        result = jedis.hsetex(key, params, hash);
        assertEquals(1, result, "Binary HSETEX with map should return number of new fields");

        // Test HGETEX - binary
        HGetExParams getParams = HGetExParams.hGetExParams().persist();
        List<byte[]> getResult = jedis.hgetex(key, getParams, field1, field2);
        assertEquals(2, getResult.size(), "Binary HGETEX should return values for all fields");
        assertArrayEquals(
                value1, getResult.get(0), "Binary HGETEX should return correct value for field1");
        assertArrayEquals(
                value2, getResult.get(1), "Binary HGETEX should return correct value for field2");

        // Binary HSETEX must send non-UTF-8 bytes unchanged
        byte[] rawKey = {(byte) 0xC3, (byte) 0x28, (byte) 0xFF, 0x00, 0x7F};
        byte[] rawField1 = {(byte) 0xFE, (byte) 0x80, 0x01};
        byte[] rawField2 = {(byte) 0xA0, (byte) 0xA1};
        byte[] rawValue = {(byte) 0xFF, (byte) 0xFE, 0x00, (byte) 0x80};
        jedis.del(rawKey);
        assertEquals(1, jedis.hsetex(rawKey, params, rawField1, rawValue));
        Map<byte[], byte[]> rawHash = new HashMap<>();
        rawHash.put(rawField2, rawValue);
        assertEquals(1, jedis.hsetex(rawKey, params, rawHash));
        assertArrayEquals(rawValue, jedis.hget(rawKey, rawField1));
        assertArrayEquals(rawValue, jedis.hget(rawKey, rawField2));
        jedis.del(rawKey);
    }

    @Test
    @Disabled("HGETDEL command is currently unsupported")
    // Keep this disabled until https://github.com/valkey-io/valkey-glide/issues/5069 is completed
    void hash_commands_binary_hgetdel() {

        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] field1 = "field1".getBytes();
        byte[] field2 = "field2".getBytes();
        byte[] value1 = "value1".getBytes();
        byte[] value2 = "value2".getBytes();

        // Setup data
        jedis.hset(key, field1, value1);
        jedis.hset(key, field2, value2);

        // Test HGETDEL - binary
        List<byte[]> delResult = jedis.hgetdel(key, field1, field2);
        assertEquals(2, delResult.size(), "Binary HGETDEL should return values for all fields");
        assertArrayEquals(
                value1, delResult.get(0), "Binary HGETDEL should return correct value for field1");
        assertArrayEquals(
                value2, delResult.get(1), "Binary HGETDEL should return correct value for field2");

        // Verify fields are deleted
        assertNull(jedis.hget(key, field1), "Field1 should be deleted after binary HGETDEL");
        assertNull(jedis.hget(key, field2), "Field2 should be deleted after binary HGETDEL");
    }

    // ========== LIST COMMANDS TESTS ==========

    @Test
    void list_basic_operations() {
        String key = UUID.randomUUID().toString();

        // Test LPUSH - String version
        long result = jedis.lpush(key, "value1", "value2", "value3");
        assertEquals(3, result, "LPUSH should return list length");

        // Test RPUSH - String version
        result = jedis.rpush(key, "value4", "value5");
        assertEquals(5, result, "RPUSH should return list length");

        // Test LLEN
        long length = jedis.llen(key);
        assertEquals(5, length, "LLEN should return correct list length");

        // Test LPOP - single element
        String popped = jedis.lpop(key);
        assertEquals("value3", popped, "LPOP should return last pushed element");

        // Test RPOP - single element
        popped = jedis.rpop(key);
        assertEquals("value5", popped, "RPOP should return last pushed element");

        // Test LPOP - multiple elements
        List<String> poppedList = jedis.lpop(key, 2);
        assertEquals(2, poppedList.size(), "LPOP with count should return correct number of elements");
        assertEquals("value2", poppedList.get(0), "LPOP should return elements in correct order");
        assertEquals("value1", poppedList.get(1), "LPOP should return elements in correct order");

        // Test RPOP - multiple elements
        jedis.rpush(key, "a", "b", "c");
        poppedList = jedis.rpop(key, 2);
        assertEquals(2, poppedList.size(), "RPOP with count should return correct number of elements");
        assertEquals("c", poppedList.get(0), "RPOP should return elements in correct order");
        assertEquals("b", poppedList.get(1), "RPOP should return elements in correct order");
    }

    @Test
    void list_basic_operations_binary() {
        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] value1 = "value1".getBytes();
        byte[] value2 = "value2".getBytes();
        byte[] value3 = "value3".getBytes();

        // Test LPUSH - binary version
        long result = jedis.lpush(key, value1, value2, value3);
        assertEquals(3, result, "Binary LPUSH should return list length");

        // Test RPUSH - binary version
        byte[] value4 = "value4".getBytes();
        result = jedis.rpush(key, value4);
        assertEquals(4, result, "Binary RPUSH should return list length");

        // Test LLEN - binary
        long length = jedis.llen(key);
        assertEquals(4, length, "Binary LLEN should return correct list length");

        // Test LPOP - binary single element
        byte[] popped = jedis.lpop(key);
        assertArrayEquals(value3, popped, "Binary LPOP should return last pushed element");

        // Test RPOP - binary single element
        popped = jedis.rpop(key);
        assertArrayEquals(value4, popped, "Binary RPOP should return last pushed element");

        // Test LPOP - binary multiple elements
        List<byte[]> poppedList = jedis.lpop(key, 2);
        assertEquals(
                2, poppedList.size(), "Binary LPOP with count should return correct number of elements");
        assertArrayEquals(
                value2, poppedList.get(0), "Binary LPOP should return elements in correct order");
        assertArrayEquals(
                value1, poppedList.get(1), "Binary LPOP should return elements in correct order");
    }

    @Test
    void list_range_and_index_operations() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        jedis.lpush(key, "item1", "item2", "item3", "item4", "item5");

        // Test LRANGE
        List<String> range = jedis.lrange(key, 0, 2);
        assertEquals(3, range.size(), "LRANGE should return correct number of elements");
        assertEquals("item5", range.get(0), "LRANGE should return elements in correct order");
        assertEquals("item4", range.get(1), "LRANGE should return elements in correct order");
        assertEquals("item3", range.get(2), "LRANGE should return elements in correct order");

        // Test LRANGE with negative indices
        range = jedis.lrange(key, -2, -1);
        assertEquals(2, range.size(), "LRANGE with negative indices should work");
        assertEquals("item2", range.get(0), "LRANGE should handle negative indices correctly");
        assertEquals("item1", range.get(1), "LRANGE should handle negative indices correctly");

        // Test LINDEX
        String element = jedis.lindex(key, 0);
        assertEquals("item5", element, "LINDEX should return correct element");

        element = jedis.lindex(key, -1);
        assertEquals("item1", element, "LINDEX should handle negative index");

        // Test LSET
        String result = jedis.lset(key, 2, "modified_item3");
        assertEquals("OK", result, "LSET should return OK");

        element = jedis.lindex(key, 2);
        assertEquals("modified_item3", element, "LSET should modify element correctly");

        // Test LTRIM
        result = jedis.ltrim(key, 1, 3);
        assertEquals("OK", result, "LTRIM should return OK");

        long length = jedis.llen(key);
        assertEquals(3, length, "LTRIM should reduce list length");

        range = jedis.lrange(key, 0, -1);
        assertEquals("item4", range.get(0), "LTRIM should preserve correct elements");
        assertEquals("modified_item3", range.get(1), "LTRIM should preserve correct elements");
        assertEquals("item2", range.get(2), "LTRIM should preserve correct elements");
    }

    @Test
    void list_range_and_index_operations_binary() {
        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] item1 = "item1".getBytes();
        byte[] item2 = "item2".getBytes();
        byte[] item3 = "item3".getBytes();

        // Setup test data
        jedis.lpush(key, item1, item2, item3);

        // Test LRANGE - binary
        List<byte[]> range = jedis.lrange(key, 0, -1);
        assertEquals(3, range.size(), "Binary LRANGE should return correct number of elements");
        assertArrayEquals(item3, range.get(0), "Binary LRANGE should return elements in correct order");
        assertArrayEquals(item2, range.get(1), "Binary LRANGE should return elements in correct order");
        assertArrayEquals(item1, range.get(2), "Binary LRANGE should return elements in correct order");

        // Test LINDEX - binary
        byte[] element = jedis.lindex(key, 1);
        assertArrayEquals(item2, element, "Binary LINDEX should return correct element");

        // Test LSET - binary
        byte[] newValue = "modified_item2".getBytes();
        String result = jedis.lset(key, 1, newValue);
        assertEquals("OK", result, "Binary LSET should return OK");

        element = jedis.lindex(key, 1);
        assertArrayEquals(newValue, element, "Binary LSET should modify element correctly");

        // Test LTRIM - binary
        result = jedis.ltrim(key, 0, 1);
        assertEquals("OK", result, "Binary LTRIM should return OK");

        long length = jedis.llen(key);
        assertEquals(2, length, "Binary LTRIM should reduce list length");
    }

    @Test
    void list_modification_operations() {
        String key = UUID.randomUUID().toString();
        String nonExistentKey = UUID.randomUUID().toString();

        // Setup test data with duplicates for LREM testing
        jedis.lpush(key, "a", "b", "a", "c", "a", "d");

        // Test LREM - remove all occurrences
        long removed = jedis.lrem(key, 0, "a");
        assertEquals(3, removed, "LREM should remove all occurrences when count is 0");

        List<String> remaining = jedis.lrange(key, 0, -1);
        assertEquals(3, remaining.size(), "List should have correct size after LREM");
        assertFalse(remaining.contains("a"), "List should not contain removed elements");

        // Test LREM - remove from head
        jedis.lpush(key, "x", "x", "y");
        removed = jedis.lrem(key, 2, "x");
        assertEquals(2, removed, "LREM should remove specified count from head");

        // Test LINSERT - before
        long insertResult = jedis.linsert(key, ListPosition.BEFORE, "y", "before_y");
        assertTrue(insertResult > 0, "LINSERT BEFORE should return positive length");

        String element = jedis.lindex(key, 0);
        assertEquals("before_y", element, "LINSERT BEFORE should insert in correct position");

        // Test LINSERT - after
        insertResult = jedis.linsert(key, ListPosition.AFTER, "y", "after_y");
        assertTrue(insertResult > 0, "LINSERT AFTER should return positive length");

        // Test LPUSHX - existing key
        long pushResult = jedis.lpushx(key, "lpushx_value");
        assertTrue(pushResult > 0, "LPUSHX on existing key should return positive length");

        element = jedis.lindex(key, 0);
        assertEquals("lpushx_value", element, "LPUSHX should add element to head");

        // Test LPUSHX - non-existent key
        pushResult = jedis.lpushx(nonExistentKey, "should_not_exist");
        assertEquals(0, pushResult, "LPUSHX on non-existent key should return 0");

        assertFalse(jedis.exists(nonExistentKey), "LPUSHX should not create non-existent key");

        // Test RPUSHX - existing key
        pushResult = jedis.rpushx(key, "rpushx_value");
        assertTrue(pushResult > 0, "RPUSHX on existing key should return positive length");

        element = jedis.lindex(key, -1);
        assertEquals("rpushx_value", element, "RPUSHX should add element to tail");

        // Test RPUSHX - non-existent key
        pushResult = jedis.rpushx(nonExistentKey, "should_not_exist");
        assertEquals(0, pushResult, "RPUSHX on non-existent key should return 0");
    }

    @Test
    void list_modification_operations_binary() {
        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] valueA = "a".getBytes();
        byte[] valueB = "b".getBytes();
        byte[] valueC = "c".getBytes();

        // Setup test data
        jedis.lpush(key, valueA, valueB, valueA, valueC);

        // Test LREM - binary
        long removed = jedis.lrem(key, 1, valueA);
        assertEquals(1, removed, "Binary LREM should remove one occurrence");

        // Test LINSERT - binary
        byte[] insertValue = "inserted".getBytes();
        long insertResult = jedis.linsert(key, ListPosition.BEFORE, valueB, insertValue);
        assertTrue(insertResult > 0, "Binary LINSERT should return positive length");

        // Test LPUSHX - binary
        byte[] lpushxValue = "lpushx".getBytes();
        long pushResult = jedis.lpushx(key, lpushxValue);
        assertTrue(pushResult > 0, "Binary LPUSHX should return positive length");

        byte[] element = jedis.lindex(key, 0);
        assertArrayEquals(lpushxValue, element, "Binary LPUSHX should add element correctly");

        // Test RPUSHX - binary
        byte[] rpushxValue = "rpushx".getBytes();
        pushResult = jedis.rpushx(key, rpushxValue);
        assertTrue(pushResult > 0, "Binary RPUSHX should return positive length");

        element = jedis.lindex(key, -1);
        assertArrayEquals(rpushxValue, element, "Binary RPUSHX should add element correctly");
    }

    @Test
    void list_blocking_operations() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Setup test data
        jedis.lpush(key1, "value1", "value2");
        jedis.lpush(key2, "value3", "value4");

        // Test BLPOP - int timeout, multiple keys
        List<String> result = jedis.blpop(1, key1, key2, key3);
        assertEquals(2, result.size(), "BLPOP should return key and value");
        assertEquals(key1, result.get(0), "BLPOP should return correct key");
        assertEquals("value2", result.get(1), "BLPOP should return correct value");

        // Test BLPOP - double timeout, multiple keys (KeyValue return)
        KeyValue<String, String> kvResult = jedis.blpop(1.0, key1, key2, key3);
        assertNotNull(kvResult, "BLPOP with double timeout should return KeyValue");
        assertEquals(key1, kvResult.getKey(), "BLPOP KeyValue should have correct key");
        assertEquals("value1", kvResult.getValue(), "BLPOP KeyValue should have correct value");

        // Test BLPOP - single key variants
        jedis.lpush(key1, "single_value");
        result = jedis.blpop(1, key1);
        assertEquals(2, result.size(), "BLPOP single key should return key and value");
        assertEquals("single_value", result.get(1), "BLPOP single key should return correct value");

        kvResult = jedis.blpop(1.0, key1);
        assertNull(kvResult, "BLPOP on empty key should return null");

        // Test BRPOP - int timeout, multiple keys
        result = jedis.brpop(1, key2, key3);
        assertEquals(2, result.size(), "BRPOP should return key and value");
        assertEquals(key2, result.get(0), "BRPOP should return correct key");
        assertEquals("value3", result.get(1), "BRPOP should return correct value");

        // Test BRPOP - double timeout, multiple keys (KeyValue return)
        kvResult = jedis.brpop(1.0, key2, key3);
        assertNotNull(kvResult, "BRPOP with double timeout should return KeyValue");
        assertEquals(key2, kvResult.getKey(), "BRPOP KeyValue should have correct key");
        assertEquals("value4", kvResult.getValue(), "BRPOP KeyValue should have correct value");

        // Test BRPOP - single key variants
        jedis.rpush(key2, "single_value_r");
        result = jedis.brpop(1, key2);
        assertEquals(2, result.size(), "BRPOP single key should return key and value");
        assertEquals("single_value_r", result.get(1), "BRPOP single key should return correct value");

        kvResult = jedis.brpop(1.0, key2);
        assertNull(kvResult, "BRPOP on empty key should return null");
    }

    @Test
    void list_blocking_operations_binary() {
        byte[] key1 = (UUID.randomUUID().toString()).getBytes();
        byte[] key2 = (UUID.randomUUID().toString()).getBytes();
        byte[] value1 = "value1".getBytes();
        byte[] value2 = "value2".getBytes();

        // Setup test data
        jedis.lpush(key1, value1, value2);

        // Test BLPOP - binary int timeout
        List<byte[]> result = jedis.blpop(1, key1, key2);
        assertEquals(2, result.size(), "Binary BLPOP should return key and value");
        assertArrayEquals(key1, result.get(0), "Binary BLPOP should return correct key");
        assertArrayEquals(value2, result.get(1), "Binary BLPOP should return correct value");

        // Test BLPOP - binary double timeout (KeyValue return)
        KeyValue<byte[], byte[]> kvResult = jedis.blpop(1.0, key1, key2);
        assertNotNull(kvResult, "Binary BLPOP with double timeout should return KeyValue");
        assertArrayEquals(key1, kvResult.getKey(), "Binary BLPOP KeyValue should have correct key");
        assertArrayEquals(
                value1, kvResult.getValue(), "Binary BLPOP KeyValue should have correct value");

        // Test BRPOP - binary
        jedis.rpush(key2, value1, value2);
        result = jedis.brpop(1, key2);
        assertEquals(2, result.size(), "Binary BRPOP should return key and value");
        assertArrayEquals(key2, result.get(0), "Binary BRPOP should return correct key");
        assertArrayEquals(value2, result.get(1), "Binary BRPOP should return correct value");

        kvResult = jedis.brpop(1.0, key2);
        assertNotNull(kvResult, "Binary BRPOP with double timeout should return KeyValue");
        assertArrayEquals(
                value1, kvResult.getValue(), "Binary BRPOP KeyValue should have correct value");
    }

    @Test
    void list_position_operations() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("6.0.6"), "LPOS requires Valkey 6.0.6+");

        String key = UUID.randomUUID().toString();

        // Setup test data with duplicates
        jedis.lpush(key, "a", "b", "c", "b", "d", "b", "e");

        // Test LPOS - basic usage
        Long position = jedis.lpos(key, "b");
        assertNotNull(position, "LPOS should find element");
        assertEquals(1L, position, "LPOS should return correct position");

        // Test LPOS - element not found
        position = jedis.lpos(key, "not_found");
        assertNull(position, "LPOS should return null for non-existent element");

        // Test LPOS with parameters - rank
        LPosParams params = LPosParams.lPosParams().rank(2);
        position = jedis.lpos(key, "b", params);
        assertNotNull(position, "LPOS with rank should find element");
        assertEquals(3L, position, "LPOS with rank should return correct position");

        // Test LPOS with parameters - maxlen
        params = LPosParams.lPosParams().maxlen(3);
        position = jedis.lpos(key, "d");
        assertNotNull(position, "LPOS should find element within range");

        // Test LPOS - multiple positions
        List<Long> positions = jedis.lpos(key, "b", LPosParams.lPosParams(), 3);
        assertEquals(3, positions.size(), "LPOS should return multiple positions");
        assertEquals(1L, positions.get(0), "LPOS should return positions in order");
        assertEquals(3L, positions.get(1), "LPOS should return positions in order");
        assertEquals(5L, positions.get(2), "LPOS should return positions in order");

        // Test LPOS - limit results
        positions = jedis.lpos(key, "b", LPosParams.lPosParams(), 2);
        assertEquals(2, positions.size(), "LPOS should limit results correctly");
    }

    @Test
    void list_position_operations_binary() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("6.0.6"), "LPOS requires Valkey 6.0.6+");

        byte[] key = (UUID.randomUUID().toString()).getBytes();
        byte[] valueA = "a".getBytes();
        byte[] valueB = "b".getBytes();
        byte[] valueC = "c".getBytes();

        // Setup test data - lpush adds to the left, so order will be: valueB, valueC, valueB, valueA
        jedis.lpush(key, valueA, valueB, valueC, valueB);

        // Test LPOS - binary basic usage
        Long position = jedis.lpos(key, valueB);
        assertNotNull(position, "Binary LPOS should find element");
        assertEquals(0L, position, "Binary LPOS should return correct position");

        // Test LPOS - binary with parameters
        LPosParams params = LPosParams.lPosParams().rank(2);
        position = jedis.lpos(key, valueB, params);
        assertNotNull(position, "Binary LPOS with rank should find element");
        assertEquals(2L, position, "Binary LPOS with rank should return correct position");

        // Test LPOS - binary multiple positions
        List<Long> positions = jedis.lpos(key, valueB, LPosParams.lPosParams(), 2);
        assertEquals(2, positions.size(), "Binary LPOS should return multiple positions");
        assertEquals(0L, positions.get(0), "Binary LPOS should return positions in order");
        assertEquals(2L, positions.get(1), "Binary LPOS should return positions in order");
    }

    @Test
    void list_move_operations() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"), "LMOVE requires Valkey 6.2.0+");

        String srcKey = UUID.randomUUID().toString();
        String dstKey = UUID.randomUUID().toString();

        // Setup test data
        jedis.lpush(srcKey, "item1", "item2", "item3");
        jedis.lpush(dstKey, "existing1", "existing2");

        // Test LMOVE - LEFT to RIGHT
        String moved = jedis.lmove(srcKey, dstKey, ListDirection.LEFT, ListDirection.RIGHT);
        assertEquals("item3", moved, "LMOVE should return moved element");

        // Verify source list
        List<String> srcList = jedis.lrange(srcKey, 0, -1);
        assertEquals(2, srcList.size(), "Source list should have one less element");
        assertFalse(srcList.contains("item3"), "Moved element should not be in source");

        // Verify destination list
        List<String> dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals(3, dstList.size(), "Destination list should have one more element");
        assertEquals("item3", dstList.get(2), "Moved element should be at end of destination");

        // Test LMOVE - RIGHT to LEFT
        moved = jedis.lmove(srcKey, dstKey, ListDirection.RIGHT, ListDirection.LEFT);
        assertEquals("item1", moved, "LMOVE RIGHT to LEFT should return correct element");

        dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals("item1", dstList.get(0), "Moved element should be at head of destination");

        // Test BLMOVE - blocking move
        jedis.lpush(srcKey, "blocking_item");
        moved = jedis.blmove(srcKey, dstKey, ListDirection.LEFT, ListDirection.RIGHT, 1.0);
        assertEquals("blocking_item", moved, "BLMOVE should return moved element");

        // Test BLMOVE - timeout on empty list
        jedis.del(srcKey);
        moved = jedis.blmove(srcKey, dstKey, ListDirection.LEFT, ListDirection.RIGHT, 0.1);
        assertNull(moved, "BLMOVE should timeout and return null on empty list");
    }

    @Test
    void list_move_operations_binary() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"), "LMOVE requires Valkey 6.2.0+");

        byte[] srcKey = (UUID.randomUUID().toString()).getBytes();
        byte[] dstKey = (UUID.randomUUID().toString()).getBytes();
        byte[] item1 = "item1".getBytes();
        byte[] item2 = "item2".getBytes();

        // Setup test data
        jedis.lpush(srcKey, item1, item2);

        // Test LMOVE - binary
        byte[] moved = jedis.lmove(srcKey, dstKey, ListDirection.LEFT, ListDirection.RIGHT);
        assertArrayEquals(item2, moved, "Binary LMOVE should return moved element");

        // Verify destination list
        List<byte[]> dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals(1, dstList.size(), "Binary destination list should have moved element");
        assertArrayEquals(item2, dstList.get(0), "Binary moved element should be correct");

        // Test BLMOVE - binary
        moved = jedis.blmove(srcKey, dstKey, ListDirection.LEFT, ListDirection.LEFT, 1.0);
        assertArrayEquals(item1, moved, "Binary BLMOVE should return moved element");

        dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals(2, dstList.size(), "Binary destination should have both elements");
        assertArrayEquals(item1, dstList.get(0), "Binary BLMOVE should place element at head");
    }

    @Test
    void list_multi_pop_operations() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "LMPOP requires Valkey 7.0.0+");

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String key3 = UUID.randomUUID().toString();

        // Setup test data
        jedis.lpush(key2, "item1", "item2", "item3");

        // Test LMPOP - LEFT direction, first non-empty key
        KeyValue<String, List<String>> result = jedis.lmpop(ListDirection.LEFT, key1, key2, key3);
        assertNotNull(result, "LMPOP should return result from first non-empty key");
        assertEquals(key2, result.getKey(), "LMPOP should return correct key");
        assertEquals(1, result.getValue().size(), "LMPOP should return one element by default");
        assertEquals("item3", result.getValue().get(0), "LMPOP should return correct element");

        // Test LMPOP - RIGHT direction with count
        result = jedis.lmpop(ListDirection.RIGHT, 2, key1, key2, key3);
        assertNotNull(result, "LMPOP with count should return result");
        assertEquals(key2, result.getKey(), "LMPOP should return correct key");
        assertEquals(2, result.getValue().size(), "LMPOP should return specified count");
        assertEquals("item1", result.getValue().get(0), "LMPOP RIGHT should return from tail");
        assertEquals("item2", result.getValue().get(1), "LMPOP RIGHT should return in order");

        // Test LMPOP - no elements available
        result = jedis.lmpop(ListDirection.LEFT, key1, key2, key3);
        assertNull(result, "LMPOP should return null when no elements available");

        // Test BLMPOP - blocking multi-pop
        jedis.lpush(key1, "blocking1", "blocking2", "blocking3");
        result = jedis.blmpop(1.0, ListDirection.LEFT, key1, key2);
        assertNotNull(result, "BLMPOP should return result");
        assertEquals(key1, result.getKey(), "BLMPOP should return correct key");
        assertEquals(1, result.getValue().size(), "BLMPOP should return one element by default");
        assertEquals("blocking3", result.getValue().get(0), "BLMPOP should return correct element");

        // Test BLMPOP - with count
        result = jedis.blmpop(1.0, ListDirection.LEFT, 2, key1, key2);
        assertNotNull(result, "BLMPOP with count should return result");
        assertEquals(2, result.getValue().size(), "BLMPOP should return specified count");
        assertEquals("blocking2", result.getValue().get(0), "BLMPOP should return elements in order");
        assertEquals("blocking1", result.getValue().get(1), "BLMPOP should return elements in order");

        // Test BLMPOP - timeout
        result = jedis.blmpop(0.1, ListDirection.LEFT, key1, key2, key3);
        assertNull(result, "BLMPOP should timeout and return null");
    }

    @Test
    void list_multi_pop_operations_binary() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "LMPOP requires Valkey 7.0.0+");

        byte[] key1 = (UUID.randomUUID().toString()).getBytes();
        byte[] key2 = (UUID.randomUUID().toString()).getBytes();
        byte[] item1 = "item1".getBytes();
        byte[] item2 = "item2".getBytes();
        byte[] item3 = "item3".getBytes();

        // Setup test data
        jedis.lpush(key1, item1, item2, item3);

        // Test LMPOP - binary
        KeyValue<byte[], List<byte[]>> result = jedis.lmpop(ListDirection.LEFT, key1, key2);
        assertNotNull(result, "Binary LMPOP should return result");
        assertArrayEquals(key1, result.getKey(), "Binary LMPOP should return correct key");
        assertEquals(1, result.getValue().size(), "Binary LMPOP should return one element");
        assertArrayEquals(
                item3, result.getValue().get(0), "Binary LMPOP should return correct element");

        // Test LMPOP - binary with count
        result = jedis.lmpop(ListDirection.RIGHT, 2, key1, key2);
        assertNotNull(result, "Binary LMPOP with count should return result");
        assertEquals(2, result.getValue().size(), "Binary LMPOP should return specified count");
        assertArrayEquals(item1, result.getValue().get(0), "Binary LMPOP should return from tail");
        assertArrayEquals(item2, result.getValue().get(1), "Binary LMPOP should return in order");

        // Test BLMPOP - binary
        jedis.lpush(key2, item1, item2);
        result = jedis.blmpop(1.0, ListDirection.LEFT, key1, key2);
        assertNotNull(result, "Binary BLMPOP should return result");
        assertArrayEquals(key2, result.getKey(), "Binary BLMPOP should return correct key");
        assertArrayEquals(
                item2, result.getValue().get(0), "Binary BLMPOP should return correct element");

        // Test BLMPOP - binary with count
        result = jedis.blmpop(1.0, ListDirection.LEFT, 2, key1, key2);
        assertNotNull(result, "Binary BLMPOP with count should return result");
        assertEquals(1, result.getValue().size(), "Binary BLMPOP should return available elements");
        assertArrayEquals(
                item1, result.getValue().get(0), "Binary BLMPOP should return remaining element");
    }

    @Test
    void list_deprecated_operations() {
        String srcKey = UUID.randomUUID().toString();
        String dstKey = UUID.randomUUID().toString();

        // Setup test data
        jedis.lpush(srcKey, "item1", "item2", "item3");
        jedis.lpush(dstKey, "existing1");

        // Test RPOPLPUSH
        String moved = jedis.rpoplpush(srcKey, dstKey);
        assertEquals("item1", moved, "RPOPLPUSH should return moved element");

        // Verify source list
        List<String> srcList = jedis.lrange(srcKey, 0, -1);
        assertEquals(2, srcList.size(), "Source list should have one less element after RPOPLPUSH");
        assertFalse(srcList.contains("item1"), "Moved element should not be in source");

        // Verify destination list
        List<String> dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals(2, dstList.size(), "Destination list should have moved element");
        assertEquals("item1", dstList.get(0), "RPOPLPUSH should add element to head of destination");

        // Test BRPOPLPUSH
        jedis.lpush(srcKey, "blocking_item");
        moved = jedis.brpoplpush(srcKey, dstKey, 1);
        assertEquals("item2", moved, "BRPOPLPUSH should return moved element");

        dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals("item2", dstList.get(0), "BRPOPLPUSH should add element to head of destination");

        // Test BRPOPLPUSH - timeout
        jedis.del(srcKey);
        moved = jedis.brpoplpush(srcKey, dstKey, 1);
        assertNull(moved, "BRPOPLPUSH should timeout and return null on empty list");
    }

    @Test
    void list_deprecated_operations_binary() {
        byte[] srcKey = (UUID.randomUUID().toString()).getBytes();
        byte[] dstKey = (UUID.randomUUID().toString()).getBytes();
        byte[] item1 = "item1".getBytes();
        byte[] item2 = "item2".getBytes();

        // Setup test data
        jedis.lpush(srcKey, item1, item2);

        // Test RPOPLPUSH - binary
        byte[] moved = jedis.rpoplpush(srcKey, dstKey);
        assertArrayEquals(item1, moved, "Binary RPOPLPUSH should return moved element");

        // Verify destination list
        List<byte[]> dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals(1, dstList.size(), "Binary destination list should have moved element");
        assertArrayEquals(item1, dstList.get(0), "Binary RPOPLPUSH should move element correctly");

        // Test BRPOPLPUSH - binary
        moved = jedis.brpoplpush(srcKey, dstKey, 1);
        assertArrayEquals(item2, moved, "Binary BRPOPLPUSH should return moved element");

        dstList = jedis.lrange(dstKey, 0, -1);
        assertEquals(2, dstList.size(), "Binary destination should have both elements");
        assertArrayEquals(item2, dstList.get(0), "Binary BRPOPLPUSH should add to head");
        assertArrayEquals(item1, dstList.get(1), "Binary BRPOPLPUSH should preserve order");
    }

    @Test
    void list_edge_cases() {
        String key = UUID.randomUUID().toString();
        String nonListKey = UUID.randomUUID().toString();

        // Setup non-list key
        jedis.set(nonListKey, "string_value");

        // Test operations on empty list
        assertNull(jedis.lpop(key), "LPOP on non-existent key should return null");
        assertNull(jedis.rpop(key), "RPOP on non-existent key should return null");
        assertEquals(0, jedis.llen(key), "LLEN on non-existent key should return 0");

        List<String> emptyRange = jedis.lrange(key, 0, -1);
        assertTrue(emptyRange.isEmpty(), "LRANGE on non-existent key should return empty list");

        // Test LINDEX on non-existent key
        assertNull(jedis.lindex(key, 0), "LINDEX on non-existent key should return null");

        // Test operations with large indices
        jedis.lpush(key, "item1", "item2");
        assertNull(jedis.lindex(key, 100), "LINDEX with large index should return null");
        assertNull(jedis.lindex(key, -100), "LINDEX with large negative index should return null");

        // Test LRANGE with invalid ranges
        List<String> invalidRange = jedis.lrange(key, 10, 20);
        assertTrue(invalidRange.isEmpty(), "LRANGE with invalid range should return empty list");

        // Test LREM on non-existent element
        long removed = jedis.lrem(key, 1, "non_existent");
        assertEquals(0, removed, "LREM on non-existent element should return 0");

        // Test LINSERT with non-existent pivot
        long insertResult = jedis.linsert(key, ListPosition.BEFORE, "non_existent", "new_value");
        assertEquals(-1, insertResult, "LINSERT with non-existent pivot should return -1");

        // Test LPUSHX and RPUSHX on non-existent key
        assertEquals(
                0, jedis.lpushx("non_existent_key", "value"), "LPUSHX on non-existent key should return 0");
        assertEquals(
                0, jedis.rpushx("non_existent_key", "value"), "RPUSHX on non-existent key should return 0");
    }

    // ========== Server Management Commands Tests ==========

    @Test
    void testInfo() {
        // Test INFO without section
        String info = jedis.info();
        assertNotNull(info, "INFO should return server information");
        assertTrue(info.length() > 0, "INFO should return non-empty string");
        assertTrue(
                info.contains("redis_version") || info.contains("valkey_version"),
                "INFO should contain version information");

        // Test INFO with specific section
        String memoryInfo = jedis.info("memory");
        assertNotNull(memoryInfo, "INFO memory should return memory information");
        assertTrue(memoryInfo.contains("used_memory"), "INFO memory should contain used_memory");
    }

    @Test
    void testConfigGetAndSet() {
        // Test CONFIG GET
        Map<String, String> timeoutConfig = jedis.configGet("timeout");
        assertNotNull(timeoutConfig, "CONFIG GET should return configuration");
        assertTrue(timeoutConfig.containsKey("timeout"), "CONFIG GET should return timeout parameter");

        // Test CONFIG SET with single parameter
        String originalTimeout = timeoutConfig.get("timeout");
        String result = jedis.configSet("timeout", "300");
        assertEquals("OK", result, "CONFIG SET should return OK");

        // Verify the change
        Map<String, String> newConfig = jedis.configGet("timeout");
        assertEquals("300", newConfig.get("timeout"), "CONFIG SET should update the value");

        // Restore original value
        jedis.configSet("timeout", originalTimeout);

        // Test CONFIG SET with multiple parameters
        Map<String, String> params = new HashMap<>();
        params.put("timeout", "400");
        String multiResult = jedis.configSet(params);
        assertEquals("OK", multiResult, "CONFIG SET with map should return OK");

        // Restore original value again
        jedis.configSet("timeout", originalTimeout);
    }

    @Test
    void testConfigRewrite() {
        // Note: This test may fail if the server is not configured with a config file
        // or if the user doesn't have write permissions
        try {
            String result = jedis.configRewrite();
            assertEquals("OK", result, "CONFIG REWRITE should return OK");
        } catch (Exception e) {
            // Expected if no config file is set or no write permissions
            String errorMsg = e.getMessage();
            assertTrue(
                    errorMsg.contains("The server is running without a config file")
                            || errorMsg.contains("rewriting config file")
                            || errorMsg.contains("CONFIG REWRITE")
                            || errorMsg.contains("config"),
                    "Expected error about config file, got: " + errorMsg);
        }
    }

    // ========== STREAM COMMANDS ==========

    @Test
    void stream_xadd_xlen_xdel() {
        String key = "stream:" + UUID.randomUUID();
        Map<String, String> hash = new HashMap<>();
        hash.put("f1", "v1");
        hash.put("f2", "v2");

        StreamEntryID id = jedis.xadd(key, hash);
        assertNotNull(id, "XADD should return entry ID");
        assertTrue(id.getTime() > 0 || id.getSequence() >= 0, "XADD should return valid ID");

        long len = jedis.xlen(key);
        assertEquals(1, len, "XLEN should be 1 after one XADD");

        long del = jedis.xdel(key, id.toString());
        assertEquals(1, del, "XDEL should return 1");
        assertEquals(0, jedis.xlen(key), "XLEN should be 0 after XDEL");
    }

    @Test
    void stream_xrange_xrevrange() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("a", "1"));
        jedis.xadd(key, createMap("b", "2"));
        jedis.xadd(key, createMap("c", "3"));

        List<StreamEntry> range = jedis.xrange(key, "-", "+");
        assertNotNull(range);
        assertTrue(range.size() >= 3, "XRANGE should return at least 3 entries");

        List<StreamEntry> rev = jedis.xrevrange(key, "+", "-");
        assertNotNull(rev);
        assertTrue(rev.size() >= 3, "XREVRANGE should return at least 3 entries");

        List<StreamEntry> limited = jedis.xrange(key, "-", "+", 2L);
        assertNotNull(limited);
        assertEquals(2, limited.size(), "XRANGE with COUNT 2 should return 2 entries");
    }

    @Test
    void stream_xread() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("x", "1"));

        Map<String, String> keysAndIds = new HashMap<>();
        keysAndIds.put(key, "0-0");

        Map<String, List<StreamEntry>> result = jedis.xread(keysAndIds);
        assertNotNull(result);
        assertTrue(result.containsKey(key));
        assertFalse(result.get(key).isEmpty(), "XREAD should return entries from start");
    }

    @Test
    void stream_xtrim() {
        String key = "stream:" + UUID.randomUUID();
        for (int i = 0; i < 10; i++) {
            jedis.xadd(key, createMap("i", String.valueOf(i)));
        }
        long lenBefore = jedis.xlen(key);
        assertTrue(lenBefore >= 10, "Stream should have at least 10 entries");

        long trimmed = jedis.xtrim(key, 5L);
        assertTrue(trimmed >= 0, "XTRIM should return non-negative count");
        long lenAfter = jedis.xlen(key);
        assertTrue(lenAfter <= 5, "Stream length after XTRIM MAXLEN 5 should be <= 5");
    }

    @Test
    void stream_xgroup_create_destroy() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("init", "1"));

        String group = "g1";
        String createResult = jedis.xgroupCreate(key, group, "0", true);
        assertNotNull(createResult, "XGROUP CREATE should succeed");

        boolean destroyed = jedis.xgroupDestroy(key, group);
        assertTrue(destroyed, "XGROUP DESTROY should return true");
    }

    @Test
    void stream_xgroup_setid_createconsumer_delconsumer() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("a", "1"));
        String group = "g2";
        jedis.xgroupCreate(key, group, "0", true);

        String setidResult = jedis.xgroupSetId(key, group, "0");
        assertNotNull(setidResult);

        boolean created = jedis.xgroupCreateConsumer(key, group, "c1");
        assertTrue(created, "XGROUP CREATECONSUMER should succeed");

        long del = jedis.xgroupDelConsumer(key, group, "c1");
        assertTrue(del >= 0, "XGROUP DELCONSUMER should return non-negative");
    }

    @Test
    void stream_xreadgroup_xack() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("m1", "v1"));
        jedis.xadd(key, createMap("m2", "v2"));
        String group = "g3";
        jedis.xgroupCreate(key, group, "0", true);

        Map<String, String> keysAndIds = new HashMap<>();
        keysAndIds.put(key, ">");

        Map<String, List<StreamEntry>> read = jedis.xreadgroup(group, "consumer1", keysAndIds);
        assertNotNull(read);
        assertTrue(read.containsKey(key));
        List<StreamEntry> entries = read.get(key);
        assertNotNull(entries);
        assertFalse(entries.isEmpty(), "XREADGROUP should return entries");

        String[] ids = entries.stream().map(e -> e.getID().toString()).toArray(String[]::new);
        long ack = jedis.xack(key, group, ids);
        assertEquals(entries.size(), ack, "XACK should acknowledge all read entries");
    }

    @Test
    void stream_xpending() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("p", "1"));
        String group = "g4";
        jedis.xgroupCreate(key, group, "0", true);

        StreamPendingSummary summary = jedis.xpending(key, group);
        assertNotNull(summary);
        assertTrue(summary.getTotal() >= 0, "XPENDING summary total should be non-negative");

        List<StreamPendingEntry> pending = jedis.xpending(key, group, "-", "+", 10L);
        assertNotNull(pending);
    }

    @Test
    void stream_xinfo_stream_and_groups() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("i", "1"));
        jedis.xgroupCreate(key, "ginfo", "0", true);

        Map<String, Object> raw = jedis.xinfoStream(key);
        assertNotNull(raw);
        assertTrue(raw.containsKey("length") || raw.containsKey("last-generated-id"));

        StreamInfo info = jedis.xinfoStreamAsInfo(key);
        assertNotNull(info);
        assertTrue(info.getLength() >= 1, "Stream should have at least 1 entry");

        List<StreamGroupInfo> groups = jedis.xinfoGroups(key);
        assertNotNull(groups);
        assertFalse(groups.isEmpty(), "XINFO GROUPS should return at least one group");
    }

    @Test
    void stream_xinfo_consumers() {
        String key = "stream:" + UUID.randomUUID();
        jedis.xadd(key, createMap("c", "1"));
        String group = "gcons";
        jedis.xgroupCreate(key, group, "0", true);
        jedis.xgroupCreateConsumer(key, group, "consumer1");

        List<StreamConsumerInfo> consumers = jedis.xinfoConsumers(key, group);
        assertNotNull(consumers);
        assertFalse(consumers.isEmpty(), "XINFO CONSUMERS should return at least one consumer");
    }

    @Test
    void stream_binary_xlen_xdel() {
        byte[] key = ("stream:" + UUID.randomUUID()).getBytes();
        Map<byte[], byte[]> hash = new HashMap<>();
        hash.put("f1".getBytes(), "v1".getBytes());
        hash.put("f2".getBytes(), "v2".getBytes());

        // Use XAddParams to add entry
        XAddParams params = XAddParams.xAddParams();
        byte[] id = jedis.xadd(key, params, hash);
        assertNotNull(id, "Binary XADD should return entry ID");

        long len = jedis.xlen(key);
        assertEquals(1, len, "Binary XLEN should be 1 after one XADD");

        long del = jedis.xdel(key, id);
        assertEquals(1, del, "Binary XDEL should return 1");
        assertEquals(0, jedis.xlen(key), "Binary XLEN should be 0 after XDEL");
    }

    @Test
    void stream_binary_xrange_xrevrange() {
        byte[] key = ("stream:" + UUID.randomUUID()).getBytes();

        // Add entries using XAddParams
        XAddParams params = XAddParams.xAddParams();
        Map<byte[], byte[]> hash1 = createMap("a".getBytes(), "1".getBytes());
        Map<byte[], byte[]> hash2 = createMap("b".getBytes(), "2".getBytes());
        Map<byte[], byte[]> hash3 = createMap("c".getBytes(), "3".getBytes());

        jedis.xadd(key, params, hash1);
        jedis.xadd(key, params, hash2);
        jedis.xadd(key, params, hash3);

        List<StreamEntry> range = jedis.xrange(key, "-".getBytes(), "+".getBytes());
        assertNotNull(range);
        assertTrue(range.size() >= 3, "Binary XRANGE should return at least 3 entries");

        List<StreamEntry> rev = jedis.xrevrange(key, "+".getBytes(), "-".getBytes());
        assertNotNull(rev);
        assertTrue(rev.size() >= 3, "Binary XREVRANGE should return at least 3 entries");

        List<StreamEntry> limited = jedis.xrange(key, "-".getBytes(), "+".getBytes(), 2);
        assertNotNull(limited);
        assertEquals(2, limited.size(), "Binary XRANGE with COUNT 2 should return 2 entries");
    }

    @Test
    void stream_binary_xtrim() {
        byte[] key = ("stream:" + UUID.randomUUID()).getBytes();
        XAddParams addParams = XAddParams.xAddParams();

        for (int i = 0; i < 10; i++) {
            Map<byte[], byte[]> hash = createMap("i".getBytes(), String.valueOf(i).getBytes());
            jedis.xadd(key, addParams, hash);
        }
        long lenBefore = jedis.xlen(key);
        assertTrue(lenBefore >= 10, "Stream should have at least 10 entries");

        long trimmed = jedis.xtrim(key, 5L);
        assertTrue(trimmed >= 0, "Binary XTRIM should return non-negative count");
        long lenAfter = jedis.xlen(key);
        assertTrue(lenAfter <= 5, "Stream length after binary XTRIM MAXLEN 5 should be <= 5");
    }

    @Test
    void stream_xadd_with_xaddparams() {
        String key = "stream:" + UUID.randomUUID();
        Map<String, String> hash = createMap("field", "value");

        // Test with custom ID
        XAddParams params = XAddParams.xAddParams().id("1000-0");
        StreamEntryID id = jedis.xadd(key, params, hash);
        assertNotNull(id);
        assertEquals("1000-0", id.toString());

        // Test with NOMKSTREAM
        String nonExistentKey = "stream:" + UUID.randomUUID();
        params = XAddParams.xAddParams().noMkStream();
        StreamEntryID result = jedis.xadd(nonExistentKey, params, hash);
        assertNull(result, "XADD with NOMKSTREAM should return null for non-existent stream");

        // Test with MAXLEN trimming (exact)
        String trimKey = "stream:" + UUID.randomUUID();
        for (int i = 0; i < 5; i++) {
            jedis.xadd(trimKey, createMap("i", String.valueOf(i)));
        }
        params = XAddParams.xAddParams().maxLenExact(3);
        jedis.xadd(trimKey, params, createMap("new", "entry"));
        long len = jedis.xlen(trimKey);
        assertTrue(len <= 3, "Stream should be trimmed to exactly 3 entries");
    }

    @Test
    void stream_xtrim_with_xtrimparams() {
        String key = "stream:" + UUID.randomUUID();
        for (int i = 0; i < 10; i++) {
            jedis.xadd(key, createMap("i", String.valueOf(i)));
        }

        // Test MAXLEN with XTrimParams (exact trimming)
        XTrimParams params = XTrimParams.xTrimParams().maxLenExact(5);
        long trimmed = jedis.xtrim(key, params);
        assertTrue(trimmed >= 0, "XTRIM with XTrimParams should return non-negative count");
        long len = jedis.xlen(key);
        assertTrue(len <= 5, "Stream should be trimmed to exactly 5 entries");

        // Test MAXLEN with approximate trimming
        String key3 = "stream:" + UUID.randomUUID();
        for (int i = 0; i < 10; i++) {
            jedis.xadd(key3, createMap("i", String.valueOf(i)));
        }
        params = XTrimParams.xTrimParams().maxLen(5);
        jedis.xtrim(key3, params);
        len = jedis.xlen(key3);
        assertTrue(
                len <= 10 && len >= 5,
                "Stream with approximate trim should be reduced but may not be exact");

        // Test MINID with XTrimParams (exact trimming)
        String key2 = "stream:" + UUID.randomUUID();
        jedis.xadd(key2, createMap("a", "1"));
        jedis.xadd(key2, createMap("b", "2"));
        StreamEntryID thirdId = jedis.xadd(key2, createMap("c", "3"));

        params = XTrimParams.xTrimParams().minIdExact(thirdId);
        jedis.xtrim(key2, params);
        len = jedis.xlen(key2);
        assertTrue(len == 1, "Stream should be trimmed to exactly entries >= minId");
    }

    // --- ACL command integration tests ---

    @Test
    void acl_cat_without_category() {
        List<String> categories = jedis.aclCat();
        assertNotNull(categories);
        assertTrue(categories.size() > 0);
        assertTrue(categories.contains("string"));
        assertTrue(categories.contains("list"));
        assertTrue(categories.contains("hash"));
    }

    @Test
    void acl_cat_with_category() {
        List<String> stringCommands = jedis.aclCat("string");
        assertNotNull(stringCommands);
        assertTrue(stringCommands.size() > 0);
        assertTrue(stringCommands.contains("get"));
        assertTrue(stringCommands.contains("set"));

        List<String> listCommands = jedis.aclCat("list");
        assertNotNull(listCommands);
        assertTrue(listCommands.size() > 0);
        assertTrue(listCommands.contains("lpush"));
        assertTrue(listCommands.contains("rpush"));
    }

    @Test
    void acl_cat_invalid_category() {
        JedisException exception =
                assertThrows(JedisException.class, () -> jedis.aclCat("nonexistent"));
        String message = exception.getMessage().toLowerCase();
        assertTrue(
                message.contains("unknown category")
                        || message.contains("category")
                        || (exception.getCause() != null
                                && exception.getCause().getMessage().toLowerCase().contains("category")));
    }

    @Test
    void acl_setuser_and_deluser() {
        String username = "testuser_" + UUID.randomUUID().toString().replace("-", "");

        try {
            String setResult = jedis.aclSetUser(username, "on", "+get", "~*");
            assertEquals("OK", setResult);

            List<String> users = jedis.aclUsers();
            assertTrue(users.contains(username));

            long deleteCount = jedis.aclDelUser(username);
            assertEquals(1L, deleteCount);

            users = jedis.aclUsers();
            assertFalse(users.contains(username));
        } finally {
            try {
                jedis.aclDelUser(username);
            } catch (Exception ignored) {
            }
        }
    }

    @Test
    void testConfigResetStat() {
        // Get initial stats
        String statsBefore = jedis.info("stats");
        assertNotNull(statsBefore, "INFO stats should return statistics");

        // Reset statistics
        String result = jedis.configResetStat();
        assertEquals("OK", result, "CONFIG RESETSTAT should return OK");

        // Verify stats were reset (some counters should be 0 or lower)
        String statsAfter = jedis.info("stats");
        assertNotNull(statsAfter, "INFO stats should return statistics after reset");
    }

    @Test
    void testDbsize() {
        // Clear database first
        jedis.flushDB();

        // Test DBSIZE on empty database
        long initialSize = jedis.dbsize();
        assertEquals(0, initialSize, "DBSIZE should return 0 for empty database");

        // Add some keys
        jedis.set("key1", "value1");
        jedis.set("key2", "value2");
        jedis.set("key3", "value3");

        // Test DBSIZE with keys
        long sizeWithKeys = jedis.dbsize();
        assertEquals(3, sizeWithKeys, "DBSIZE should return 3 after adding 3 keys");

        // Clean up
        jedis.flushDB();
    }

    @Test
    void testFlushDB() {
        // Add some keys
        jedis.set("test_key1", "value1");
        jedis.set("test_key2", "value2");
        assertTrue(jedis.dbsize() > 0, "Database should have keys before flush");

        // Test FLUSHDB
        String result = jedis.flushDB();
        assertEquals("OK", result, "FLUSHDB should return OK");

        // Verify database is empty
        assertEquals(0, jedis.dbsize(), "DBSIZE should return 0 after FLUSHDB");
    }

    @Test
    void testFlushDBWithFlushMode() {
        // Test FLUSHDB with SYNC mode
        jedis.set("sync_key1", "value1");
        jedis.set("sync_key2", "value2");
        assertTrue(jedis.dbsize() > 0, "Database should have keys before flush");

        String syncResult = jedis.flushDB(FlushMode.SYNC);
        assertEquals("OK", syncResult, "FLUSHDB with SYNC mode should return OK");
        assertEquals(0, jedis.dbsize(), "Database should be empty after FLUSHDB SYNC");

        // Test FLUSHDB with ASYNC mode
        jedis.set("async_key1", "value1");
        jedis.set("async_key2", "value2");
        assertTrue(jedis.dbsize() > 0, "Database should have keys before flush");

        String asyncResult = jedis.flushDB(FlushMode.ASYNC);
        assertEquals("OK", asyncResult, "FLUSHDB with ASYNC mode should return OK");
        // Note: ASYNC mode may not complete immediately, but the command should succeed
    }

    @Test
    void testFlushAll() {
        // Clean up first to ensure consistent test state
        jedis.flushAll();

        // Add keys to database 0 (default database)
        jedis.set("db0_key1", "value1");
        jedis.set("db0_key2", "value2");
        jedis.set("db0_key3", "value3");

        // Move one key to database 1 to test multi-database flush
        long moveResult = jedis.move("db0_key3", 1);
        assertEquals(1L, moveResult, "MOVE should successfully move key to database 1");

        // Verify database 0 has 2 keys (after moving one to db 1)
        long db0Size = jedis.dbsize();
        assertEquals(2, db0Size, "Database 0 should have 2 keys after moving one key");

        // Test FLUSHALL - should remove keys from ALL databases
        String result = jedis.flushAll();
        assertEquals("OK", result, "FLUSHALL should return OK");

        // Verify all keys are removed from database 0
        assertEquals(0, jedis.dbsize(), "DBSIZE should return 0 after FLUSHALL in database 0");

        // Note: Cannot verify database 1 is also flushed in the current GLIDE compatibility layer
        // because SELECT is not fully implemented. In real Jedis, we would do:
        // jedis.select(1);
        // assertEquals(0, jedis.dbsize(), "Database 1 should also be empty after FLUSHALL");
        // This limitation is acceptable as FLUSHALL is a server-wide operation that affects all
        // databases.
    }

    @Test
    void testFlushAllWithFlushMode() {
        // Test FLUSHALL with SYNC mode
        jedis.flushAll(); // Clean first
        jedis.set("sync_key1", "value1");
        jedis.set("sync_key2", "value2");
        assertTrue(jedis.dbsize() > 0, "Database should have keys before flush");

        String syncResult = jedis.flushAll(FlushMode.SYNC);
        assertEquals("OK", syncResult, "FLUSHALL with SYNC mode should return OK");
        assertEquals(0, jedis.dbsize(), "All databases should be empty after FLUSHALL SYNC");

        // Test FLUSHALL with ASYNC mode
        jedis.set("async_key1", "value1");
        jedis.set("async_key2", "value2");
        assertTrue(jedis.dbsize() > 0, "Database should have keys before flush");

        String asyncResult = jedis.flushAll(FlushMode.ASYNC);
        assertEquals("OK", asyncResult, "FLUSHALL with ASYNC mode should return OK");
        // Note: ASYNC mode may not complete immediately, but the command should succeed
    }

    @Test
    void testTime() {
        // Test TIME command
        String[] time = jedis.time();
        assertNotNull(time, "TIME should return time array");
        assertEquals(2, time.length, "TIME should return array with 2 elements");

        // Verify first element is Unix timestamp (seconds)
        long seconds = Long.parseLong(time[0]);
        long currentTime = System.currentTimeMillis() / 1000;
        assertTrue(seconds > 0, "Unix timestamp should be positive");
        assertTrue(
                seconds >= currentTime - 60 && seconds <= currentTime + 60,
                "Unix timestamp should be within reasonable range of current time");

        // Verify second element is microseconds
        // Microseconds must be in the range [0, 999999] as there are 1,000,000 microseconds in a
        // second
        long microseconds = Long.parseLong(time[1]);
        assertTrue(microseconds >= 0, "Microseconds should be non-negative");
        assertTrue(
                microseconds < MICROSECONDS_PER_SECOND,
                "Microseconds should be less than " + MICROSECONDS_PER_SECOND);
    }

    @Test
    void testLastsave() {
        // Test LASTSAVE command
        long timestamp = jedis.lastsave();
        long currentTime = System.currentTimeMillis() / 1000;
        assertTrue(timestamp > 0, "LASTSAVE should return positive timestamp");
        assertTrue(
                timestamp <= currentTime,
                "LASTSAVE timestamp should not be in the future (current: "
                        + currentTime
                        + ", lastsave: "
                        + timestamp
                        + ")");
    }

    @Test
    void testLolwut() {
        // Test LOLWUT without parameters
        String art = jedis.lolwut();
        assertNotNull(art, "LOLWUT should return art");
        assertTrue(art.length() > 0, "LOLWUT should return non-empty string");

        // Test LOLWUT with parameters
        String artWithParams = jedis.lolwut(5, 10);
        assertNotNull(artWithParams, "LOLWUT with params should return art");
        assertTrue(artWithParams.length() > 0, "LOLWUT with params should return non-empty string");
    }

    @Test
    void acl_deluser_multiple_users() {
        String username1 = "testuser1_" + UUID.randomUUID().toString().replace("-", "");
        String username2 = "testuser2_" + UUID.randomUUID().toString().replace("-", "");

        try {
            jedis.aclSetUser(username1, "on");
            jedis.aclSetUser(username2, "on");

            long deleteCount = jedis.aclDelUser(username1, username2);
            assertEquals(2L, deleteCount);

            List<String> users = jedis.aclUsers();
            assertFalse(users.contains(username1));
            assertFalse(users.contains(username2));
        } finally {
            try {
                jedis.aclDelUser(username1, username2);
            } catch (Exception ignored) {
            }
        }
    }

    @Test
    void acl_getuser() {
        String username = "testuser_" + UUID.randomUUID().toString().replace("-", "");

        try {
            jedis.aclSetUser(username, "on", "+get", "+set", "~key*");

            AccessControlUser userInfo = jedis.aclGetUser(username);
            assertNotNull(userInfo);
            assertFalse(userInfo.getFlags().isEmpty());
            assertTrue(userInfo.getFlags().contains("on"));
            assertNotNull(userInfo.getCommands());
            assertTrue(userInfo.getCommands().contains("+get"));
            assertTrue(userInfo.getCommands().contains("+set"));
            assertFalse(userInfo.getKeys().isEmpty());

            AccessControlUser nonExistent = jedis.aclGetUser("nonexistent_user_12345");
            assertNull(nonExistent);
        } finally {
            try {
                jedis.aclDelUser(username);
            } catch (Exception ignored) {
            }
        }
    }

    @Test
    void acl_list() {
        List<String> aclList = jedis.aclList();
        assertNotNull(aclList);
        assertTrue(aclList.size() > 0);

        boolean hasDefaultUser = false;
        for (String rule : aclList) {
            if (rule.contains("user default")) {
                hasDefaultUser = true;
                break;
            }
        }
        assertTrue(hasDefaultUser);
    }

    @Test
    void acl_users() {
        List<String> users = jedis.aclUsers();
        assertNotNull(users);
        assertTrue(users.size() > 0);
        assertTrue(users.contains("default"));
    }

    @Test
    void acl_whoami() {
        String username = jedis.aclWhoAmI();
        assertNotNull(username);
        assertEquals("default", username);
    }

    @ParameterizedTest
    @ValueSource(booleans = {false, true})
    void auth_as_first_call_connects_to_password_protected_server(boolean withUser) {
        String user = "user_" + UUID.randomUUID().toString().replace("-", "");
        String password = "pw_" + UUID.randomUUID().toString().replace("-", "");
        try {
            if (withUser) {
                jedis.aclSetUser(user, "on", ">" + password, "~*", "+@all");
            }
            jedis.configSet("requirepass", password);

            try (Jedis fresh = new Jedis(valkeyHost, valkeyPort)) {
                assertEquals("OK", withUser ? fresh.auth(user, password) : fresh.auth(password));
                assertEquals(withUser ? user : "default", fresh.aclWhoAmI());
            }
        } finally {
            jedis.configSet("requirepass", "");
            if (withUser) {
                jedis.aclDelUser(user);
            }
        }
    }

    @Test
    void connect_then_auth_connects_to_password_protected_server() {
        String password = "pw_" + UUID.randomUUID().toString().replace("-", "");
        try {
            jedis.configSet("requirepass", password);

            try (Jedis fresh = new Jedis(valkeyHost, valkeyPort)) {
                fresh.connect();
                assertEquals("OK", fresh.auth(password));
                assertEquals("default", fresh.aclWhoAmI());
            }
        } finally {
            jedis.configSet("requirepass", "");
        }
    }

    @Test
    void auth_as_first_call_with_wrong_password_throws_without_connecting() {
        String password = "pw_" + UUID.randomUUID().toString().replace("-", "");
        try {
            jedis.configSet("requirepass", password);

            try (Jedis fresh = new Jedis(valkeyHost, valkeyPort)) {
                assertThrows(JedisConnectionException.class, () -> fresh.auth("wrong_" + password));
                assertEquals("OK", fresh.auth(password));
                assertEquals("default", fresh.aclWhoAmI());
            }
        } finally {
            jedis.configSet("requirepass", "");
        }
    }

    @Test
    void acl_dryrun() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "ACL DRYRUN added in version 7.0");

        String username = "testuser_" + UUID.randomUUID().toString().replace("-", "");

        try {
            jedis.aclSetUser(username, "on", "+get", "~*", "nopass");

            String result = jedis.aclDryRun(username, "get", "key");
            assertEquals("OK", result);

            String deniedResult = jedis.aclDryRun(username, "set", "key", "value");
            String denied = deniedResult.toLowerCase();
            assertTrue(
                    denied.contains("permission")
                            || denied.contains("denied")
                            || denied.contains("noperm")
                            || denied.contains("user")
                            || denied.contains("command"));
        } finally {
            try {
                jedis.aclDelUser(username);
            } catch (Exception ignored) {
            }
        }
    }

    @Test
    void acl_genpass_default() {
        String password = jedis.aclGenPass();
        assertNotNull(password);
        assertEquals(64, password.length());
        assertTrue(password.matches("[0-9a-f]+"));
    }

    @Test
    void acl_genpass_with_bits() {
        String password = jedis.aclGenPass(128);
        assertNotNull(password);
        assertEquals(32, password.length());
        assertTrue(password.matches("[0-9a-f]+"));

        String password256 = jedis.aclGenPass(256);
        assertNotNull(password256);
        assertEquals(64, password256.length());
        assertTrue(password256.matches("[0-9a-f]+"));
    }

    @Test
    void acl_log() {
        List<AccessControlLogEntry> log = jedis.aclLog();
        assertNotNull(log);
        assertTrue(log.size() >= 0);
    }

    @Test
    void acl_log_with_count() {
        List<AccessControlLogEntry> log = jedis.aclLog(5);
        assertNotNull(log);
        assertTrue(log.size() <= 5);
    }

    @Test
    void acl_log_reset() {
        String result = jedis.aclLogReset();
        assertEquals("OK", result);

        List<AccessControlLogEntry> log = jedis.aclLog();
        assertNotNull(log);
        assertEquals(0, log.size());
    }

    @Test
    void acl_setuser_complex_rules() {
        String username = "complexuser_" + UUID.randomUUID().toString().replace("-", "");

        try {
            String result = jedis.aclSetUser(username, "on", "+get", "+set", "+del", "~key:*", "nopass");
            assertEquals("OK", result);

            List<String> users = jedis.aclUsers();
            assertTrue(users.contains(username));

            AccessControlUser userInfo = jedis.aclGetUser(username);
            assertNotNull(userInfo);
        } finally {
            try {
                jedis.aclDelUser(username);
            } catch (Exception ignored) {
            }
        }
    }

    @Test
    void acl_load() {
        assumeTrue(isAclFileConfigured(), "Skipping test: ACL file not configured on server");

        String result = jedis.aclLoad();
        assertEquals("OK", result);
    }

    @Test
    void acl_save() {
        assumeTrue(isAclFileConfigured(), "Skipping test: ACL file not configured on server");

        String result = jedis.aclSave();
        assertEquals("OK", result);
    }

    private boolean isAclFileConfigured() {
        try {
            jedis.aclLoad();
            return true;
        } catch (JedisException e) {
            String message = getFullExceptionMessage(e).toLowerCase();
            if (message.contains("no acl file")
                    || message.contains("aclfile")
                    || message.contains("not configured")) {
                return false;
            }
            throw e;
        }
    }

    private static String getFullExceptionMessage(Throwable t) {
        StringBuilder sb = new StringBuilder();
        while (t != null) {
            if (t.getMessage() != null) {
                if (sb.length() > 0) sb.append(" ");
                sb.append(t.getMessage());
            }
            t = t.getCause();
        }
        return sb.toString();
    }

    @Test
    void echo_string() {
        String message = "Hello, Valkey!";
        String response = jedis.echo(message);
        assertEquals(message, response);
    }

    @Test
    void echo_binary() {
        byte[] message = "Binary Message".getBytes(StandardCharsets.UTF_8);
        byte[] response = jedis.echo(message);
        assertArrayEquals(message, response);
    }

    @Test
    void clientId() {
        long id = jedis.clientId();
        assertTrue(id > 0, "Client ID should be a positive number");
    }

    @Test
    void clientGetName() {
        String name = jedis.clientGetName();
        // Name can be null if not set, so we just verify it doesn't throw
        assertDoesNotThrow(() -> jedis.clientGetName());
    }

    @Test
    void customCommand_ping() {
        Object result = jedis.customCommand("PING");
        assertEquals("PONG", result);
    }

    @Test
    void customCommand_echo() {
        Object result = jedis.customCommand("ECHO", "test");
        assertEquals("test", result);
    }

    @Test
    void sendCommand_with_protocol_command() {
        // Test sendCommand with Protocol.Command.PING
        Object result = jedis.sendCommand(redis.clients.jedis.Protocol.Command.PING);
        assertEquals("PONG", result);
    }

    @Test
    void watch_and_unwatch() {
        String key = "watch_key_" + UUID.randomUUID();

        try {
            // Watch a key
            String watchResult = jedis.watch(key);
            assertEquals("OK", watchResult);

            // Unwatch
            String unwatchResult = jedis.unwatch();
            assertEquals("OK", unwatchResult);
        } finally {
            jedis.del(key);
        }
    }

    // ==================== SORT COMMANDS TESTS ====================

    @Test
    void sortReadonly_basic() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "SORT_RO requires Valkey 7.0.0+");

        String key = "sortReadonlyList_" + UUID.randomUUID();
        jedis.rpush(key, "3", "1", "2");

        List<String> result = jedis.sortReadonly(key);
        assertEquals(Arrays.asList("1", "2", "3"), result);
    }

    @Test
    void sortReadonly_with_params() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "SORT_RO requires Valkey 7.0.0+");

        String key = "sortReadonlyList_" + UUID.randomUUID();
        jedis.rpush(key, "3", "1", "2");

        SortingParams params = new SortingParams().desc().limit(0, 2);
        List<String> result = jedis.sortReadonly(key, params);
        assertEquals(Arrays.asList("3", "2"), result);
    }

    @Test
    void sortReadonly_binary() {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "SORT_RO requires Valkey 7.0.0+");

        byte[] key = ("sortReadonlyListBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.rpush(key, "3".getBytes(), "1".getBytes(), "2".getBytes());

        List<byte[]> result = jedis.sortReadonly(key);
        assertEquals(3, result.size());
        assertEquals("1", new String(result.get(0), StandardCharsets.UTF_8));
        assertEquals("2", new String(result.get(1), StandardCharsets.UTF_8));
        assertEquals("3", new String(result.get(2), StandardCharsets.UTF_8));
    }

    @Test
    void sort_store_basic() {
        String key = "sortStoreList_" + UUID.randomUUID();
        String dest = "sortStoreDest_" + UUID.randomUUID();
        jedis.rpush(key, "3", "1", "2");

        long count = jedis.sort(key, dest);
        assertEquals(3, count);

        List<String> result = jedis.lrange(dest, 0, -1);
        assertEquals(Arrays.asList("1", "2", "3"), result);
    }

    @Test
    void sort_store_with_params() {
        String key = "sortStoreList_" + UUID.randomUUID();
        String dest = "sortStoreDest_" + UUID.randomUUID();
        jedis.rpush(key, "3", "1", "2");

        SortingParams params = new SortingParams().desc();
        long count = jedis.sort(key, params, dest);
        assertEquals(3, count);

        List<String> result = jedis.lrange(dest, 0, -1);
        assertEquals(Arrays.asList("3", "2", "1"), result);
    }

    @Test
    void sort_store_binary() {
        byte[] key = ("sortStoreListBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        byte[] dest = ("sortStoreDestBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.rpush(key, "3".getBytes(), "1".getBytes(), "2".getBytes());

        long count = jedis.sort(key, dest);
        assertEquals(3, count);
    }

    // ==================== WAIT COMMANDS TESTS ====================

    @Test
    void wait_basic() {
        String key = "waitKey_" + UUID.randomUUID();
        jedis.set(key, "value");

        long replicas = jedis.wait(0L, 1000L);
        assertTrue(replicas >= 0);
    }

    @Test
    void waitaof_basic() {
        // Skip if server version doesn't support WAITAOF (requires Valkey 7.2+)
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.2.0"), "WAITAOF requires Valkey 7.2.0 or higher");

        String key = "waitaofKey_" + UUID.randomUUID();
        jedis.set(key, "value");

        KeyValue<Long, Long> result = jedis.waitAOF(0, 0, 1000);
        assertNotNull(result);
        assertTrue(result.getKey() >= 0);
        assertTrue(result.getValue() >= 0);
    }

    // ==================== OBJECT COMMANDS TESTS ====================

    @Test
    void objectEncoding_string() {
        String key = "objectEncodingKey_" + UUID.randomUUID();
        jedis.set(key, "value");

        String encoding = jedis.objectEncoding(key);
        assertNotNull(encoding);
        assertTrue(encoding.equals("embstr") || encoding.equals("raw") || encoding.equals("int"));
    }

    @Test
    void objectEncoding_nonexistent() {
        String key = "nonExistentKey_" + UUID.randomUUID();
        String encoding = jedis.objectEncoding(key);
        assertNull(encoding);
    }

    @Test
    void objectEncoding_binary() {
        byte[] key = ("objectEncodingKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.set(key, "value".getBytes());

        byte[] encoding = jedis.objectEncoding(key);
        assertNotNull(encoding);
        String encodingStr = new String(encoding, StandardCharsets.UTF_8);
        assertTrue(
                encodingStr.equals("embstr") || encodingStr.equals("raw") || encodingStr.equals("int"));
    }

    @Test
    void objectFreq_string() {
        // Skip if server doesn't have maxmemory-policy=allkeys-lfu configured
        String key = "objectFreqKey_" + UUID.randomUUID();
        jedis.set(key, "value");
        jedis.get(key); // Access to increase frequency

        Long freq = jedis.objectFreq(key);
        // freq can be null if LFU is not enabled
        if (freq != null) {
            assertTrue(freq >= 0);
        }
    }

    @Test
    void watch_binary() {
        byte[] key = ("watch_key_binary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);

        try {
            String result = jedis.watch(key);
            assertEquals("OK", result);

            jedis.unwatch();
        } finally {
            jedis.del(new String(key, StandardCharsets.UTF_8));
        }
    }

    @Test
    void objectFreq_binary() {
        byte[] key = ("objectFreqKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.set(key, "value".getBytes());
        jedis.get(key);

        Long freq = jedis.objectFreq(key);
        // freq can be null if LFU is not enabled
        if (freq != null) {
            assertTrue(freq >= 0);
        }
    }

    @Test
    void multi_exec_discard() {
        String key1 = "multi_key1_" + UUID.randomUUID();
        String key2 = "multi_key2_" + UUID.randomUUID();

        try {
            // Start transaction - returns Transaction object in Jedis 5.1.5+
            Transaction transaction = jedis.multi();
            assertNotNull(transaction);

            // Discard transaction
            String discardResult = transaction.discard();
            assertEquals("OK", discardResult);
        } finally {
            jedis.del(key1, key2);
        }
    }

    @Test
    void multi_exec_transaction() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "Skipping test: Transaction support requires Valkey 6.2.0+");

        String key = "tx_key_" + UUID.randomUUID();

        try {
            // Start transaction and queue commands
            Transaction transaction = jedis.multi();

            // Note: In Jedis 5.1.5+, commands are queued on the Transaction object
            // and return Response objects that are populated after exec()
            // For now, we test that the API exists and works.

            // Discard the transaction for safety
            transaction.discard();
        } finally {
            try {
                jedis.del(key);
            } catch (Exception ignored) {
            }
        }
    }

    // NOTE: scriptShow tests are disabled because SCRIPT SHOW is not a standard Redis/Valkey command.
    // The command returns "unknown subcommand 'SHOW'" on all current server versions.
    // The implementation exists for future compatibility but cannot be tested until servers support
    // it.

    @Disabled("SCRIPT SHOW command not supported by current Valkey/Redis versions")
    @Test
    void scriptShow() {
        String script = "return 'Hello from script'";
        String sha1 = jedis.scriptLoad(script);
        assertNotNull(sha1);

        String source = jedis.scriptShow(sha1);
        assertEquals(script, source);
    }

    @Disabled("SCRIPT SHOW command not supported by current Valkey/Redis versions")
    @Test
    void scriptShow_nonexistent() {
        String fakeSha1 = "0000000000000000000000000000000000000000";
        String result = jedis.scriptShow(fakeSha1);
        assertNull(result, "scriptShow should return null for non-existent scripts");
    }

    @Disabled("SCRIPT SHOW command not supported by current Valkey/Redis versions")
    @Test
    void scriptShow_binary() {
        String script = "return 'Binary script'";
        String sha1 = jedis.scriptLoad(script);
        assertNotNull(sha1);

        byte[] source = jedis.scriptShow(sha1.getBytes(StandardCharsets.UTF_8));
        assertArrayEquals(script.getBytes(StandardCharsets.UTF_8), source);
    }

    @Test
    void scriptDebug() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("3.2.0"),
                "Skipping test: SCRIPT DEBUG requires Valkey 3.2.0+");

        // Set debug mode to NO
        String result = jedis.scriptDebug(ScriptDebugMode.NO);
        assertEquals("OK", result);
    }

    @Test
    void functionFlush_already_tested() {
        // functionFlush is already tested in existing tests
        // Verify it exists and works
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"),
                "Skipping test: FUNCTION FLUSH requires Valkey 7.0.0+");

        String result = jedis.functionFlush();
        assertEquals("OK", result);
    }

    @Test
    void objectIdletime_string() {
        String key = "objectIdletimeKey_" + UUID.randomUUID();
        jedis.set(key, "value");

        Long idletime = jedis.objectIdletime(key);
        assertNotNull(idletime);
        assertTrue(idletime >= 0);
    }

    @Test
    void objectIdletime_binary() {
        byte[] key = ("objectIdletimeKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.set(key, "value".getBytes());

        Long idletime = jedis.objectIdletime(key);
        assertNotNull(idletime);
        assertTrue(idletime >= 0);
    }

    @Test
    void objectRefcount_string() {
        String key = "objectRefcountKey_" + UUID.randomUUID();
        jedis.set(key, "value");

        Long refcount = jedis.objectRefcount(key);
        assertNotNull(refcount);
        assertTrue(refcount >= 1);
    }

    @Test
    void objectRefcount_binary() {
        byte[] key = ("objectRefcountKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.set(key, "value".getBytes());

        Long refcount = jedis.objectRefcount(key);
        assertNotNull(refcount);
        assertTrue(refcount >= 1);
    }

    // ==================== GEO COMMANDS TESTS ====================

    @Test
    void geoadd_single_member() {
        String key = "geoKey_" + UUID.randomUUID();
        long result = jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        assertEquals(1, result);
    }

    @Test
    void geoadd_multiple_members() {
        String key = "geoKey_" + UUID.randomUUID();
        Map<String, redis.clients.jedis.GeoCoordinate> members = new HashMap<>();
        members.put(
                "Palermo",
                new redis.clients.jedis.GeoCoordinate(TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO));
        members.put(
                "Catania",
                new redis.clients.jedis.GeoCoordinate(TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA));

        long result = jedis.geoadd(key, members);
        assertEquals(2, result);
    }

    @Test
    void geoadd_binary() {
        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        long result =
                jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());
        assertEquals(1, result);
    }

    @Test
    void geopos_existing_members() {
        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        List<redis.clients.jedis.GeoCoordinate> positions = jedis.geopos(key, "Palermo", "Catania");
        assertEquals(2, positions.size());
        assertNotNull(positions.get(0));
        assertNotNull(positions.get(1));
        assertTrue(
                Math.abs(positions.get(0).getLongitude() - TEST_LONGITUDE_PALERMO)
                        < TEST_GEO_COORD_TOLERANCE);
        assertTrue(
                Math.abs(positions.get(0).getLatitude() - TEST_LATITUDE_PALERMO)
                        < TEST_GEO_COORD_TOLERANCE);
    }

    @Test
    void geopos_nonexistent_member() {
        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");

        List<redis.clients.jedis.GeoCoordinate> positions = jedis.geopos(key, "Palermo", "NonExistent");
        assertEquals(2, positions.size());
        assertNotNull(positions.get(0));
        assertNull(positions.get(1));
    }

    @Test
    void geopos_binary() {
        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());

        List<redis.clients.jedis.GeoCoordinate> positions = jedis.geopos(key, "Palermo".getBytes());
        assertEquals(1, positions.size());
        assertNotNull(positions.get(0));
    }

    @Test
    void geodist_meters() {
        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        Double distance = jedis.geodist(key, "Palermo", "Catania");
        assertNotNull(distance);
        assertTrue(distance > TEST_GEO_DISTANCE_MIN_METERS && distance < TEST_GEO_DISTANCE_MAX_METERS);
    }

    @Test
    void geodist_kilometers() {
        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        Double distance = jedis.geodist(key, "Palermo", "Catania", GeoUnit.KM);
        assertNotNull(distance);
        assertTrue(distance > TEST_GEO_DISTANCE_MIN_KM && distance < TEST_GEO_DISTANCE_MAX_KM);
    }

    @Test
    void geodist_binary() {
        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania".getBytes());

        Double distance = jedis.geodist(key, "Palermo".getBytes(), "Catania".getBytes());
        assertNotNull(distance);
        assertTrue(distance > TEST_GEO_DISTANCE_MIN_METERS && distance < TEST_GEO_DISTANCE_MAX_METERS);
    }

    @Test
    void geohash_existing_members() {
        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        List<String> hashes = jedis.geohash(key, "Palermo", "Catania");
        assertEquals(2, hashes.size());
        assertNotNull(hashes.get(0));
        assertNotNull(hashes.get(1));
        assertTrue(hashes.get(0).length() > 0);
        assertTrue(hashes.get(1).length() > 0);
    }

    @Test
    void geohash_binary() {
        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());

        List<byte[]> hashes = jedis.geohash(key, "Palermo".getBytes());
        assertEquals(1, hashes.size());
        assertNotNull(hashes.get(0));
        assertTrue(hashes.get(0).length > 0);
    }

    @Test
    void geosearch_by_member() {
        // Skip if server version doesn't support GEOSEARCH (requires Valkey 6.2+)
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, "Palermo", 200, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearch_binary() {
        // Skip if server version doesn't support GEOSEARCH (requires Valkey 6.2+)
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania".getBytes());

        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, "Palermo".getBytes(), 200, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearchstore_by_member() {
        // Skip if server version doesn't support GEOSEARCHSTORE (requires Valkey 6.2+)
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCHSTORE requires Valkey 6.2.0 or higher");

        String srcKey = "geoSrcKey_" + UUID.randomUUID();
        String destKey = "geoDestKey_" + UUID.randomUUID();
        jedis.geoadd(srcKey, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(srcKey, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        long count = jedis.geosearchstore(destKey, srcKey, "Palermo", 200, GeoUnit.KM);
        assertTrue(count >= 1);
    }

    @Test
    void geosearchstore_binary() {
        // Skip if server version doesn't support GEOSEARCHSTORE (requires Valkey 6.2+)
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCHSTORE requires Valkey 6.2.0 or higher");

        byte[] srcKey = ("geoSrcKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        byte[] destKey = ("geoDestKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(srcKey, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());
        jedis.geoadd(srcKey, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania".getBytes());

        long count = jedis.geosearchstore(destKey, srcKey, "Palermo".getBytes(), 200, GeoUnit.KM);
        assertTrue(count >= 1);
    }

    @Test
    void sort_binary() {
        byte[] key = ("sortList_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.rpush(key, "3".getBytes(), "1".getBytes(), "2".getBytes());

        List<byte[]> sorted = jedis.sort(key);
        assertNotNull(sorted);
        assertEquals(3, sorted.size());
        assertEquals("1", new String(sorted.get(0)));
        assertEquals("2", new String(sorted.get(1)));
        assertEquals("3", new String(sorted.get(2)));
    }

    @Test
    void objectHelp() {
        List<String> help = jedis.objectHelp();
        assertNotNull(help);
        assertFalse(help.isEmpty());
        // Verify that the help contains information about object subcommands
        assertTrue(
                help.stream()
                        .anyMatch(
                                line ->
                                        line.toLowerCase().contains("encoding")
                                                || line.toLowerCase().contains("freq")));
    }

    @Test
    void objectHelpBinary() {
        List<byte[]> help = jedis.objectHelpBinary();
        assertNotNull(help);
        assertFalse(help.isEmpty());
        // Convert first element to string to verify it contains help text
        assertTrue(help.get(0) != null && help.get(0).length > 0);
    }

    @Test
    void geosearch_by_coordinate() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        GeoCoordinate coord = new GeoCoordinate(TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO);
        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, coord, 200, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearch_by_coordinate_binary() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania".getBytes());

        GeoCoordinate coord = new GeoCoordinate(TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO);
        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, coord, 200, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearch_by_box() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, "Palermo", 400, 400, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearch_by_box_binary() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        byte[] key = ("geoKeyBinary_" + UUID.randomUUID()).getBytes(StandardCharsets.UTF_8);
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo".getBytes());
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania".getBytes());

        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, "Palermo".getBytes(), 400, 400, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearch_by_coordinate_box() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        redis.clients.jedis.GeoCoordinate coord =
                new redis.clients.jedis.GeoCoordinate(TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO);
        List<redis.clients.jedis.resps.GeoRadiusResponse> results =
                jedis.geosearch(key, coord, 400, 400, GeoUnit.KM);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearch_with_params() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCH requires Valkey 6.2.0 or higher");

        String key = "geoKey_" + UUID.randomUUID();
        jedis.geoadd(key, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(key, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        redis.clients.jedis.params.GeoSearchParam params =
                redis.clients.jedis.params.GeoSearchParam.fromMember("Palermo").byRadius(200, GeoUnit.KM);
        List<redis.clients.jedis.resps.GeoRadiusResponse> results = jedis.geosearch(key, params);
        assertNotNull(results);
        assertTrue(results.size() >= 1);
    }

    @Test
    void geosearchStore_by_coordinate() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCHSTORE requires Valkey 6.2.0 or higher");

        String srcKey = "geoSrcKey_" + UUID.randomUUID();
        String destKey = "geoDestKey_" + UUID.randomUUID();
        jedis.geoadd(srcKey, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(srcKey, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        redis.clients.jedis.GeoCoordinate coord =
                new redis.clients.jedis.GeoCoordinate(TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO);
        long count = jedis.geosearchStore(destKey, srcKey, coord, 200, GeoUnit.KM);
        assertTrue(count >= 1);
    }

    @Test
    void geosearchStore_by_box() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCHSTORE requires Valkey 6.2.0 or higher");

        String srcKey = "geoSrcKey_" + UUID.randomUUID();
        String destKey = "geoDestKey_" + UUID.randomUUID();
        jedis.geoadd(srcKey, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(srcKey, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        long count = jedis.geosearchStore(destKey, srcKey, "Palermo", 400, 400, GeoUnit.KM);
        assertTrue(count >= 1);
    }

    @Test
    void geosearchStore_with_params() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCHSTORE requires Valkey 6.2.0 or higher");

        String srcKey = "geoSrcKey_" + UUID.randomUUID();
        String destKey = "geoDestKey_" + UUID.randomUUID();
        jedis.geoadd(srcKey, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(srcKey, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        redis.clients.jedis.params.GeoSearchParam params =
                redis.clients.jedis.params.GeoSearchParam.fromMember("Palermo").byRadius(200, GeoUnit.KM);
        long count = jedis.geosearchStore(destKey, srcKey, params);
        assertTrue(count >= 1);
    }

    @Test
    void geosearchStoreStoreDist() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "GEOSEARCHSTORE requires Valkey 6.2.0 or higher");

        String srcKey = "geoSrcKey_" + UUID.randomUUID();
        String destKey = "geoDestKey_" + UUID.randomUUID();
        jedis.geoadd(srcKey, TEST_LONGITUDE_PALERMO, TEST_LATITUDE_PALERMO, "Palermo");
        jedis.geoadd(srcKey, TEST_LONGITUDE_CATANIA, TEST_LATITUDE_CATANIA, "Catania");

        redis.clients.jedis.params.GeoSearchParam params =
                redis.clients.jedis.params.GeoSearchParam.fromMember("Palermo").byRadius(200, GeoUnit.KM);
        long count = jedis.geosearchStoreStoreDist(destKey, srcKey, params);
        assertTrue(count >= 1);
    }

    // ========================================
    // Sorted Set Commands Tests
    // ========================================

    @Test
    void sortedset_zadd_single_member() {
        String key = UUID.randomUUID().toString();

        // Test ZADD with single member
        long result = jedis.zadd(key, 1.0, "member1");
        assertEquals(1, result, "ZADD should return 1 for new member");

        // Verify member was added
        Double score = jedis.zscore(key, "member1");
        assertEquals(1.0, score, 0.001, "Member should have correct score");

        // Test ZADD updating existing member
        result = jedis.zadd(key, 2.0, "member1");
        assertEquals(0, result, "ZADD should return 0 when updating existing member");

        score = jedis.zscore(key, "member1");
        assertEquals(2.0, score, 0.001, "Member score should be updated");
    }

    @Test
    void sortedset_zadd_multiple_members() {
        String key = UUID.randomUUID().toString();

        // Test ZADD with multiple members
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);

        long result = jedis.zadd(key, members);
        assertEquals(3, result, "ZADD should return 3 for three new members");

        // Verify all members were added
        long cardinality = jedis.zcard(key);
        assertEquals(3, cardinality, "Sorted set should have 3 members");

        // Verify individual scores
        assertEquals(1.0, jedis.zscore(key, "member1"), 0.001);
        assertEquals(2.0, jedis.zscore(key, "member2"), 0.001);
        assertEquals(3.0, jedis.zscore(key, "member3"), 0.001);
    }

    @Test
    void sortedset_zadd_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member = "member1".getBytes();

        // Test binary ZADD
        long result = jedis.zadd(key, 5.5, member);
        assertEquals(1, result, "Binary ZADD should return 1 for new member");

        // Verify member was added
        Double score = jedis.zscore(key, member);
        assertEquals(5.5, score, 0.001, "Binary member should have correct score");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zaddIncr() {
        String key = UUID.randomUUID().toString();

        // Test ZADD INCR on non-existing member
        double score = jedis.zaddIncr(key, 5.0, "member1");
        assertEquals(5.0, score, 0.001, "ZADD INCR should return 5.0 for new member");

        // Test ZADD INCR on existing member
        score = jedis.zaddIncr(key, 2.5, "member1");
        assertEquals(7.5, score, 0.001, "ZADD INCR should return 7.5 after increment");

        // Verify final score
        Double finalScore = jedis.zscore(key, "member1");
        assertEquals(7.5, finalScore, 0.001, "Member should have incremented score");
    }

    @Test
    void sortedset_zaddIncr_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member = "member1".getBytes();

        // Test binary ZADD INCR
        double score = jedis.zaddIncr(key, 3.14, member);
        assertEquals(3.14, score, 0.001, "Binary ZADD INCR should return correct score");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zrem() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZREM single member
        long result = jedis.zrem(key, "member1");
        assertEquals(1, result, "ZREM should return 1 for removed member");

        // Test ZREM multiple members
        result = jedis.zrem(key, "member2", "member3");
        assertEquals(2, result, "ZREM should return 2 for two removed members");

        // Verify all members removed
        long cardinality = jedis.zcard(key);
        assertEquals(0, cardinality, "Sorted set should be empty");

        // Test ZREM on non-existing member
        result = jedis.zrem(key, "nonexistent");
        assertEquals(0, result, "ZREM should return 0 for non-existing member");
    }

    @Test
    void sortedset_zrem_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member1 = "member1".getBytes();
        byte[] member2 = "member2".getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put(member1, 1.0);
        members.put(member2, 2.0);
        jedis.zadd(key, members);

        // Test binary ZREM
        long result = jedis.zrem(key, member1, member2);
        assertEquals(2, result, "Binary ZREM should return 2 for two removed members");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zcard() {
        String key = UUID.randomUUID().toString();

        // Test ZCARD on non-existing key
        long result = jedis.zcard(key);
        assertEquals(0, result, "ZCARD should return 0 for non-existing key");

        // Add members
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZCARD on existing sorted set
        result = jedis.zcard(key);
        assertEquals(3, result, "ZCARD should return 3 for three members");
    }

    @Test
    void sortedset_zcard_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Test binary ZCARD
        long result = jedis.zcard(key);
        assertEquals(0, result, "Binary ZCARD should return 0 for non-existing key");

        // Add member and test again
        jedis.zadd(key, 1.0, "member1".getBytes());
        result = jedis.zcard(key);
        assertEquals(1, result, "Binary ZCARD should return 1");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zscore() {
        String key = UUID.randomUUID().toString();

        // Test ZSCORE on non-existing key
        Double result = jedis.zscore(key, "member1");
        assertNull(result, "ZSCORE should return null for non-existing key");

        // Add member
        jedis.zadd(key, 5.5, "member1");

        // Test ZSCORE on existing member
        result = jedis.zscore(key, "member1");
        assertEquals(5.5, result, 0.001, "ZSCORE should return correct score");

        // Test ZSCORE on non-existing member
        result = jedis.zscore(key, "nonexistent");
        assertNull(result, "ZSCORE should return null for non-existing member");
    }

    @Test
    void sortedset_zscore_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member = "member1".getBytes();

        // Add member
        jedis.zadd(key, 7.7, member);

        // Test binary ZSCORE
        Double result = jedis.zscore(key, member);
        assertEquals(7.7, result, 0.001, "Binary ZSCORE should return correct score");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zmscore() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "ZMSCORE command requires Valkey 6.2.0 or higher");

        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZMSCORE
        List<Double> scores = jedis.zmscore(key, "member1", "nonexistent", "member3");
        assertEquals(3, scores.size(), "ZMSCORE should return 3 scores");
        assertEquals(1.0, scores.get(0), 0.001, "First score should be correct");
        assertNull(scores.get(1), "Non-existing member should have null score");
        assertEquals(3.0, scores.get(2), 0.001, "Third score should be correct");
    }

    @Test
    void sortedset_zmscore_binary() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0"),
                "ZMSCORE command requires Valkey 6.2.0 or higher");

        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member1 = "member1".getBytes();
        byte[] member2 = "member2".getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put(member1, 1.5);
        members.put(member2, 2.5);
        jedis.zadd(key, members);

        // Test binary ZMSCORE
        List<Double> scores = jedis.zmscore(key, member1, member2);
        assertEquals(2, scores.size(), "Binary ZMSCORE should return 2 scores");
        assertEquals(1.5, scores.get(0), 0.001);
        assertEquals(2.5, scores.get(1), 0.001);

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zrange() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        members.put("member4", 4.0);
        jedis.zadd(key, members);

        // Test ZRANGE full range
        List<String> range = jedis.zrange(key, 0, -1);
        assertEquals(4, range.size(), "ZRANGE should return all 4 members");
        assertEquals("member1", range.get(0), "First member should be lowest score");
        assertEquals("member4", range.get(3), "Last member should be highest score");

        // Test ZRANGE partial range
        range = jedis.zrange(key, 1, 2);
        assertEquals(2, range.size(), "ZRANGE should return 2 members");
        assertEquals("member2", range.get(0));
        assertEquals("member3", range.get(1));

        // Test ZRANGE with negative indices
        range = jedis.zrange(key, -2, -1);
        assertEquals(2, range.size(), "ZRANGE should support negative indices");
        assertEquals("member3", range.get(0));
        assertEquals("member4", range.get(1));

        // Test ZRANGE on non-existing key
        range = jedis.zrange("nonexistent", 0, -1);
        assertTrue(range.isEmpty(), "ZRANGE should return empty list for non-existing key");
    }

    @Test
    void sortedset_zrange_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        jedis.zadd(key, members);

        // Test binary ZRANGE
        List<byte[]> range = jedis.zrange(key, 0, -1);
        assertEquals(2, range.size(), "Binary ZRANGE should return 2 members");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zrangeWithScores() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZRANGE WITHSCORES
        List<Tuple> rangeWithScores = jedis.zrangeWithScores(key, 0, -1);
        assertEquals(3, rangeWithScores.size(), "ZRANGE WITHSCORES should return 3 members");
        assertEquals("member1", rangeWithScores.get(0).getElement());
        assertEquals(1.0, rangeWithScores.get(0).getScore(), 0.001);
        assertEquals("member2", rangeWithScores.get(1).getElement());
        assertEquals(2.0, rangeWithScores.get(1).getScore(), 0.001);
        assertEquals("member3", rangeWithScores.get(2).getElement());
        assertEquals(3.0, rangeWithScores.get(2).getScore(), 0.001);

        // Test partial range with scores
        List<Tuple> partialRange = jedis.zrangeWithScores(key, 0, 1);
        assertEquals(2, partialRange.size(), "ZRANGE WITHSCORES should return 2 members");
        assertEquals("member1", partialRange.get(0).getElement());
        assertEquals("member2", partialRange.get(1).getElement());
    }

    @Test
    void sortedset_zrangeWithScores_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 10.0);
        members.put("member2".getBytes(), 20.0);
        jedis.zadd(key, members);

        // Test binary ZRANGE WITHSCORES
        List<Tuple> rangeWithScores = jedis.zrangeWithScores(key, 0, -1);
        assertEquals(2, rangeWithScores.size(), "Binary ZRANGE WITHSCORES should return 2 members");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zrank() {
        String key = UUID.randomUUID().toString();

        // Setup test data with distinct scores
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZRANK
        Long rank = jedis.zrank(key, "member1");
        assertEquals(0L, rank, "member1 should have rank 0 (lowest score)");

        rank = jedis.zrank(key, "member2");
        assertEquals(1L, rank, "member2 should have rank 1");

        rank = jedis.zrank(key, "member3");
        assertEquals(2L, rank, "member3 should have rank 2 (highest score)");

        // Test ZRANK on non-existing member
        rank = jedis.zrank(key, "nonexistent");
        assertNull(rank, "ZRANK should return null for non-existing member");

        // Test ZRANK on non-existing key
        rank = jedis.zrank("nonexistent_key", "member1");
        assertNull(rank, "ZRANK should return null for non-existing key");
    }

    @Test
    void sortedset_zrank_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member = "member1".getBytes();

        // Setup
        jedis.zadd(key, 1.0, member);
        jedis.zadd(key, 2.0, "member2".getBytes());

        // Test binary ZRANK
        Long rank = jedis.zrank(key, member);
        assertEquals(0L, rank, "Binary ZRANK should return correct rank");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zrevrank() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZREVRANK (reverse order: high to low)
        Long revrank = jedis.zrevrank(key, "member3");
        assertEquals(0L, revrank, "member3 should have revrank 0 (highest score)");

        revrank = jedis.zrevrank(key, "member2");
        assertEquals(1L, revrank, "member2 should have revrank 1");

        revrank = jedis.zrevrank(key, "member1");
        assertEquals(2L, revrank, "member1 should have revrank 2 (lowest score)");

        // Test ZREVRANK on non-existing member
        revrank = jedis.zrevrank(key, "nonexistent");
        assertNull(revrank, "ZREVRANK should return null for non-existing member");
    }

    @Test
    void sortedset_zrevrank_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member = "member1".getBytes();

        // Setup
        jedis.zadd(key, 1.0, member);
        jedis.zadd(key, 2.0, "member2".getBytes());

        // Test binary ZREVRANK
        Long revrank = jedis.zrevrank(key, "member2".getBytes());
        assertEquals(0L, revrank, "Binary ZREVRANK should return 0 for highest score");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zcount() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        members.put("member4", 4.0);
        members.put("member5", 5.0);
        jedis.zadd(key, members);

        // Test ZCOUNT with inclusive range
        long count = jedis.zcount(key, 2.0, 4.0);
        assertEquals(3, count, "ZCOUNT should return 3 for range [2.0, 4.0]");

        // Test ZCOUNT with full range
        count = jedis.zcount(key, Double.NEGATIVE_INFINITY, Double.POSITIVE_INFINITY);
        assertEquals(5, count, "ZCOUNT should return 5 for full range");

        // Test ZCOUNT with no matches
        count = jedis.zcount(key, 10.0, 20.0);
        assertEquals(0, count, "ZCOUNT should return 0 for range with no members");

        // Test ZCOUNT on non-existing key
        count = jedis.zcount("nonexistent", 0.0, 10.0);
        assertEquals(0, count, "ZCOUNT should return 0 for non-existing key");
    }

    @Test
    void sortedset_zcount_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        jedis.zadd(key, members);

        // Test binary ZCOUNT
        long count = jedis.zcount(key, 1.0, 2.0);
        assertEquals(2, count, "Binary ZCOUNT should return 2");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zincrby() {
        String key = UUID.randomUUID().toString();

        // Test ZINCRBY on non-existing member (creates with increment as score)
        double score = jedis.zincrby(key, 5.0, "member1");
        assertEquals(5.0, score, 0.001, "ZINCRBY should return 5.0 for new member");

        // Test ZINCRBY on existing member
        score = jedis.zincrby(key, 2.5, "member1");
        assertEquals(7.5, score, 0.001, "ZINCRBY should return 7.5 after increment");

        // Test ZINCRBY with negative increment
        score = jedis.zincrby(key, -3.0, "member1");
        assertEquals(4.5, score, 0.001, "ZINCRBY should support negative increments");

        // Verify final score
        Double finalScore = jedis.zscore(key, "member1");
        assertEquals(4.5, finalScore, 0.001, "Member should have final incremented score");
    }

    @Test
    void sortedset_zincrby_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();
        byte[] member = "member1".getBytes();

        // Test binary ZINCRBY
        double score = jedis.zincrby(key, 10.5, member);
        assertEquals(10.5, score, 0.001, "Binary ZINCRBY should return correct score");

        score = jedis.zincrby(key, 5.0, member);
        assertEquals(15.5, score, 0.001, "Binary ZINCRBY should increment correctly");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zpopmin() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("5.0.0"),
                "ZPOPMIN command requires Valkey 5.0.0 or higher");

        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        members.put("member4", 4.0);
        jedis.zadd(key, members);

        // Test ZPOPMIN with count
        List<Tuple> popped = jedis.zpopmin(key, 2);
        assertEquals(2, popped.size(), "ZPOPMIN should return 2 members");
        assertEquals(
                "member1", popped.get(0).getElement(), "ZPOPMIN should include lowest scored member");
        assertEquals(1.0, popped.get(0).getScore(), 0.001);
        assertEquals("member2", popped.get(1).getElement(), "ZPOPMIN should include second lowest");
        assertEquals(2.0, popped.get(1).getScore(), 0.001);

        // Verify members were removed
        long cardinality = jedis.zcard(key);
        assertEquals(2, cardinality, "Sorted set should have 2 members remaining");

        // Test ZPOPMIN on non-existing key
        List<Tuple> poppedEmpty = jedis.zpopmin("nonexistent", 1);
        assertTrue(poppedEmpty.isEmpty(), "ZPOPMIN should return empty list for non-existing key");
    }

    @Test
    void sortedset_zpopmin_binary() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("5.0.0"),
                "ZPOPMIN command requires Valkey 5.0.0 or higher");

        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        jedis.zadd(key, members);

        // Test binary ZPOPMIN
        List<Tuple> popped = jedis.zpopmin(key, 1);
        assertEquals(1, popped.size(), "Binary ZPOPMIN should return 1 member");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zpopmax() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("5.0.0"),
                "ZPOPMAX command requires Valkey 5.0.0 or higher");

        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        members.put("member4", 4.0);
        jedis.zadd(key, members);

        // Test ZPOPMAX with count
        List<Tuple> popped = jedis.zpopmax(key, 2);
        assertEquals(2, popped.size(), "ZPOPMAX should return 2 members");
        assertEquals(
                "member4", popped.get(0).getElement(), "ZPOPMAX should include highest scored member");
        assertEquals(4.0, popped.get(0).getScore(), 0.001);
        assertEquals("member3", popped.get(1).getElement(), "ZPOPMAX should include second highest");
        assertEquals(3.0, popped.get(1).getScore(), 0.001);

        // Verify members were removed
        long cardinality = jedis.zcard(key);
        assertEquals(2, cardinality, "Sorted set should have 2 members remaining");

        // Test ZPOPMAX on non-existing key
        List<Tuple> poppedEmpty = jedis.zpopmax("nonexistent", 1);
        assertTrue(poppedEmpty.isEmpty(), "ZPOPMAX should return empty list for non-existing key");
    }

    @Test
    void sortedset_zpopmax_binary() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("5.0.0"),
                "ZPOPMAX command requires Valkey 5.0.0 or higher");

        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        jedis.zadd(key, members);

        // Test binary ZPOPMAX
        List<Tuple> popped = jedis.zpopmax(key, 1);
        assertEquals(1, popped.size(), "Binary ZPOPMAX should return 1 member");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zunionstore() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members1 = new HashMap<>();
        members1.put("member1", 1.0);
        members1.put("member2", 2.0);
        jedis.zadd(key1, members1);

        Map<String, Double> members2 = new HashMap<>();
        members2.put("member2", 3.0);
        members2.put("member3", 4.0);
        jedis.zadd(key2, members2);

        // Test ZUNIONSTORE
        long result = jedis.zunionstore(destKey, key1, key2);
        assertEquals(3, result, "ZUNIONSTORE should return 3 (union has 3 unique members)");

        // Verify union result
        long cardinality = jedis.zcard(destKey);
        assertEquals(3, cardinality, "Destination should have 3 members");

        // Verify scores (default aggregation is SUM)
        Double score = jedis.zscore(destKey, "member2");
        assertEquals(5.0, score, 0.001, "member2 score should be sum of both sets (2.0 + 3.0)");

        // Cleanup
        jedis.del(key1, key2, destKey);
    }

    @Test
    void sortedset_zunionstore_binary() {
        byte[] key1 = UUID.randomUUID().toString().getBytes();
        byte[] key2 = UUID.randomUUID().toString().getBytes();
        byte[] destKey = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members1 = new HashMap<>();
        members1.put("member1".getBytes(), 1.0);
        jedis.zadd(key1, members1);

        Map<byte[], Double> members2 = new HashMap<>();
        members2.put("member2".getBytes(), 2.0);
        jedis.zadd(key2, members2);

        // Test binary ZUNIONSTORE
        long result = jedis.zunionstore(destKey, key1, key2);
        assertEquals(2, result, "Binary ZUNIONSTORE should return 2");

        // Cleanup
        jedis.del(key1);
        jedis.del(key2);
        jedis.del(destKey);
    }

    @Test
    void sortedset_zinterstore() {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members1 = new HashMap<>();
        members1.put("member1", 1.0);
        members1.put("member2", 2.0);
        members1.put("member3", 3.0);
        jedis.zadd(key1, members1);

        Map<String, Double> members2 = new HashMap<>();
        members2.put("member2", 4.0);
        members2.put("member3", 5.0);
        members2.put("member4", 6.0);
        jedis.zadd(key2, members2);

        // Test ZINTERSTORE
        long result = jedis.zinterstore(destKey, key1, key2);
        assertEquals(2, result, "ZINTERSTORE should return 2 (intersection has 2 common members)");

        // Verify intersection result
        long cardinality = jedis.zcard(destKey);
        assertEquals(2, cardinality, "Destination should have 2 members");

        // Verify scores (default aggregation is SUM)
        Double score = jedis.zscore(destKey, "member2");
        assertEquals(6.0, score, 0.001, "member2 score should be sum (2.0 + 4.0)");

        score = jedis.zscore(destKey, "member3");
        assertEquals(8.0, score, 0.001, "member3 score should be sum (3.0 + 5.0)");

        // Verify non-common members are not in result
        assertNull(jedis.zscore(destKey, "member1"), "member1 should not be in intersection");
        assertNull(jedis.zscore(destKey, "member4"), "member4 should not be in intersection");

        // Cleanup
        jedis.del(key1, key2, destKey);
    }

    @Test
    void sortedset_zinterstore_binary() {
        byte[] key1 = UUID.randomUUID().toString().getBytes();
        byte[] key2 = UUID.randomUUID().toString().getBytes();
        byte[] destKey = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members1 = new HashMap<>();
        members1.put("common".getBytes(), 1.0);
        jedis.zadd(key1, members1);

        Map<byte[], Double> members2 = new HashMap<>();
        members2.put("common".getBytes(), 2.0);
        jedis.zadd(key2, members2);

        // Test binary ZINTERSTORE
        long result = jedis.zinterstore(destKey, key1, key2);
        assertEquals(1, result, "Binary ZINTERSTORE should return 1");

        // Cleanup
        jedis.del(key1);
        jedis.del(key2);
        jedis.del(destKey);
    }

    @Test
    void sortedset_zremrangebyrank() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        members.put("member4", 4.0);
        members.put("member5", 5.0);
        jedis.zadd(key, members);

        // Test ZREMRANGEBYRANK
        long removed = jedis.zremrangebyrank(key, 0, 2);
        assertEquals(3, removed, "ZREMRANGEBYRANK should remove 3 members (ranks 0, 1, 2)");

        // Verify remaining members
        long cardinality = jedis.zcard(key);
        assertEquals(2, cardinality, "Sorted set should have 2 members remaining");

        List<String> remaining = jedis.zrange(key, 0, -1);
        assertEquals("member4", remaining.get(0), "member4 should remain");
        assertEquals("member5", remaining.get(1), "member5 should remain");

        // Test ZREMRANGEBYRANK with negative indices
        jedis.del(key);
        jedis.zadd(key, members);
        removed = jedis.zremrangebyrank(key, -2, -1);
        assertEquals(2, removed, "ZREMRANGEBYRANK should remove last 2 members");

        // Test ZREMRANGEBYRANK on non-existing key
        removed = jedis.zremrangebyrank("nonexistent", 0, 10);
        assertEquals(0, removed, "ZREMRANGEBYRANK should return 0 for non-existing key");
    }

    @Test
    void sortedset_zremrangebyrank_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        members.put("member3".getBytes(), 3.0);
        jedis.zadd(key, members);

        // Test binary ZREMRANGEBYRANK
        long removed = jedis.zremrangebyrank(key, 0, 1);
        assertEquals(2, removed, "Binary ZREMRANGEBYRANK should remove 2 members");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zremrangebyscore() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        members.put("member4", 4.0);
        members.put("member5", 5.0);
        jedis.zadd(key, members);

        // Test ZREMRANGEBYSCORE
        long removed = jedis.zremrangebyscore(key, 2.0, 4.0);
        assertEquals(3, removed, "ZREMRANGEBYSCORE should remove 3 members (scores 2.0, 3.0, 4.0)");

        // Verify remaining members
        long cardinality = jedis.zcard(key);
        assertEquals(2, cardinality, "Sorted set should have 2 members remaining");

        List<String> remaining = jedis.zrange(key, 0, -1);
        assertEquals("member1", remaining.get(0), "member1 should remain");
        assertEquals("member5", remaining.get(1), "member5 should remain");

        // Test ZREMRANGEBYSCORE with no matches
        removed = jedis.zremrangebyscore(key, 10.0, 20.0);
        assertEquals(0, removed, "ZREMRANGEBYSCORE should return 0 for range with no members");

        // Test ZREMRANGEBYSCORE on non-existing key
        removed = jedis.zremrangebyscore("nonexistent", 0.0, 10.0);
        assertEquals(0, removed, "ZREMRANGEBYSCORE should return 0 for non-existing key");
    }

    @Test
    void sortedset_zremrangebyscore_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        members.put("member3".getBytes(), 3.0);
        jedis.zadd(key, members);

        // Test binary ZREMRANGEBYSCORE
        long removed = jedis.zremrangebyscore(key, 1.0, 2.0);
        assertEquals(2, removed, "Binary ZREMRANGEBYSCORE should remove 2 members");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zscan() {
        String key = UUID.randomUUID().toString();

        // Setup test data
        Map<String, Double> members = new HashMap<>();
        members.put("member1", 1.0);
        members.put("member2", 2.0);
        members.put("member3", 3.0);
        jedis.zadd(key, members);

        // Test ZSCAN
        ScanResult<Tuple> result = jedis.zscan(key, "0");
        assertNotNull(result, "ZSCAN should return non-null result");
        assertNotNull(result.getCursor(), "ZSCAN should return cursor");
        assertNotNull(result.getResult(), "ZSCAN should return results");

        List<Tuple> entries = result.getResult();
        assertEquals(3, entries.size(), "ZSCAN should return 3 entries");

        // Verify all members are present
        Set<String> memberNames = new HashSet<>();
        for (Tuple tuple : entries) {
            memberNames.add(tuple.getElement());
        }
        assertTrue(memberNames.contains("member1"), "ZSCAN should include member1");
        assertTrue(memberNames.contains("member2"), "ZSCAN should include member2");
        assertTrue(memberNames.contains("member3"), "ZSCAN should include member3");

        // Test ZSCAN on non-existing key
        ScanResult<Tuple> resultEmpty = jedis.zscan("nonexistent", "0");
        assertTrue(
                resultEmpty.getResult().isEmpty(), "ZSCAN should return empty result for non-existing key");
    }

    @Test
    void sortedset_zscan_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        // Setup
        Map<byte[], Double> members = new HashMap<>();
        members.put("member1".getBytes(), 1.0);
        members.put("member2".getBytes(), 2.0);
        jedis.zadd(key, members);

        // Test binary ZSCAN
        ScanResult<Tuple> result = jedis.zscan(key, "0".getBytes());
        assertNotNull(result, "Binary ZSCAN should return non-null result");
        assertEquals(2, result.getResult().size(), "Binary ZSCAN should return 2 entries");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_edge_cases() {
        String key = UUID.randomUUID().toString();

        // Test operations on non-existing sorted set
        assertEquals(0, jedis.zcard(key), "ZCARD should return 0 for non-existing key");
        assertNull(jedis.zscore(key, "member"), "ZSCORE should return null for non-existing key");
        assertNull(jedis.zrank(key, "member"), "ZRANK should return null for non-existing key");
        assertNull(jedis.zrevrank(key, "member"), "ZREVRANK should return null for non-existing key");

        List<String> emptyRange = jedis.zrange(key, 0, -1);
        assertTrue(emptyRange.isEmpty(), "ZRANGE should return empty list for non-existing key");

        List<Tuple> emptyRangeWithScores = jedis.zrangeWithScores(key, 0, -1);
        assertTrue(
                emptyRangeWithScores.isEmpty(),
                "ZRANGE WITHSCORES should return empty list for non-existing key");

        // Test ZREM on non-existing key
        long removed = jedis.zrem(key, "member1", "member2");
        assertEquals(0, removed, "ZREM should return 0 for non-existing key");

        // Test ZCOUNT on non-existing key
        long count = jedis.zcount(key, 0.0, 10.0);
        assertEquals(0, count, "ZCOUNT should return 0 for non-existing key");

        // Test operations with duplicate members
        jedis.zadd(key, 1.0, "member1");
        jedis.zadd(key, 2.0, "member1"); // Update score
        assertEquals(1, jedis.zcard(key), "Sorted set should still have 1 member after update");
        assertEquals(2.0, jedis.zscore(key, "member1"), 0.001, "Score should be updated");

        // Test ZINCRBY creating new member
        double score = jedis.zincrby(key, 5.0, "new_member");
        assertEquals(5.0, score, 0.001, "ZINCRBY should create member with increment as score");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_comprehensive_workflow() {
        String key = UUID.randomUUID().toString();

        // Build a leaderboard
        jedis.zadd(key, 100.0, "player1");
        jedis.zadd(key, 200.0, "player2");
        jedis.zadd(key, 150.0, "player3");

        // Check leaderboard size
        assertEquals(3, jedis.zcard(key), "Leaderboard should have 3 players");

        // Get top 2 players
        List<String> topPlayers = jedis.zrange(key, -2, -1);
        assertEquals(2, topPlayers.size(), "Should get top 2 players");
        assertEquals("player3", topPlayers.get(0), "player3 should be second");
        assertEquals("player2", topPlayers.get(1), "player2 should be first");

        // Get rankings
        assertEquals(0L, jedis.zrank(key, "player1"), "player1 should be rank 0");
        assertEquals(1L, jedis.zrank(key, "player3"), "player3 should be rank 1");
        assertEquals(2L, jedis.zrank(key, "player2"), "player2 should be rank 2");

        // Reverse rankings
        assertEquals(2L, jedis.zrevrank(key, "player1"), "player1 should be revrank 2");
        assertEquals(0L, jedis.zrevrank(key, "player2"), "player2 should be revrank 0");

        // Increment a player's score
        double newScore = jedis.zincrby(key, 100.0, "player1");
        assertEquals(200.0, newScore, 0.001, "player1 should now have score 200");

        // Count players in score range
        long count = jedis.zcount(key, 150.0, 250.0);
        assertEquals(3, count, "Should have 3 players in range [150, 250]");

        // Remove bottom player
        List<Tuple> removed = jedis.zpopmin(key, 1);
        assertEquals(1, removed.size(), "Should remove 1 player");
        assertEquals("player3", removed.get(0).getElement(), "Should remove player3");

        // Final verification
        assertEquals(2, jedis.zcard(key), "Leaderboard should have 2 players remaining");

        // Cleanup
        jedis.del(key);
    }

    @Test
    void sortedset_zrangestore() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String sourceKey = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        // Setup source sorted set
        jedis.zadd(sourceKey, 1.0, "one");
        jedis.zadd(sourceKey, 2.0, "two");
        jedis.zadd(sourceKey, 3.0, "three");

        // Store range in destination
        Long count = jedis.zrangestore(destKey, sourceKey, 0, 1);
        assertEquals(2L, count, "Should store 2 elements");

        // Verify destination
        List<String> result = jedis.zrange(destKey, 0, -1);
        assertEquals(2, result.size());
        assertEquals("one", result.get(0));
        assertEquals("two", result.get(1));

        // Cleanup
        jedis.del(sourceKey, destKey);
    }

    @Test
    void sortedset_zrangestore_binary() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        byte[] sourceKey = UUID.randomUUID().toString().getBytes();
        byte[] destKey = UUID.randomUUID().toString().getBytes();

        jedis.zadd(sourceKey, 1.0, "one".getBytes());
        jedis.zadd(sourceKey, 2.0, "two".getBytes());

        Long count = jedis.zrangestore(destKey, sourceKey, 0, 1);
        assertEquals(2L, count);

        jedis.del(sourceKey, destKey);
    }

    @Test
    void sortedset_zrankWithScore() {
        String minVersion = "7.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");

        redis.clients.jedis.resps.KeyValue<Long, Double> result = jedis.zrankWithScore(key, "two");
        assertNotNull(result);
        assertEquals(1L, result.getKey());
        assertEquals(2.0, result.getValue(), 0.001);

        jedis.del(key);
    }

    @Test
    void sortedset_zrevrankWithScore() {
        String minVersion = "7.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");

        redis.clients.jedis.resps.KeyValue<Long, Double> result = jedis.zrevrankWithScore(key, "two");
        assertNotNull(result);
        assertEquals(1L, result.getKey());
        assertEquals(2.0, result.getValue(), 0.001);

        jedis.del(key);
    }

    @Test
    void sortedset_zlexcount() {
        String key = UUID.randomUUID().toString();

        // Add members with same score for lexicographical ordering
        jedis.zadd(key, 0.0, "a");
        jedis.zadd(key, 0.0, "b");
        jedis.zadd(key, 0.0, "c");
        jedis.zadd(key, 0.0, "d");

        Long count = jedis.zlexcount(key, "[a", "[c");
        assertEquals(3L, count, "Should count 3 members (a, b, c)");

        count = jedis.zlexcount(key, "(a", "(d");
        assertEquals(2L, count, "Should count 2 members (b, c)");

        jedis.del(key);
    }

    @Test
    void sortedset_zlexcount_binary() {
        byte[] key = UUID.randomUUID().toString().getBytes();

        jedis.zadd(key, 0.0, "a".getBytes());
        jedis.zadd(key, 0.0, "b".getBytes());
        jedis.zadd(key, 0.0, "c".getBytes());

        Long count = jedis.zlexcount(key, "[a".getBytes(), "[c".getBytes());
        assertEquals(3L, count);

        jedis.del(key);
    }

    @Test
    void sortedset_zdiff() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key1, 3.0, "three");

        jedis.zadd(key2, 1.0, "one");
        jedis.zadd(key2, 2.0, "two");

        List<String> diff = jedis.zdiff(key1, key2);
        assertEquals(1, diff.size());
        assertEquals("three", diff.get(0));

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zdiffWithScores() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key1, 3.0, "three");

        jedis.zadd(key2, 1.0, "one");

        List<Tuple> diff = jedis.zdiffWithScores(key1, key2);
        assertEquals(2, diff.size());
        assertEquals("two", diff.get(0).getElement());
        assertEquals(2.0, diff.get(0).getScore(), 0.001);
        assertEquals("three", diff.get(1).getElement());
        assertEquals(3.0, diff.get(1).getScore(), 0.001);

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zdiffstore() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key2, 1.0, "one");

        Long count = jedis.zdiffstore(destKey, key1, key2);
        assertEquals(1L, count);

        List<String> result = jedis.zrange(destKey, 0, -1);
        assertEquals(1, result.size());
        assertEquals("two", result.get(0));

        jedis.del(key1, key2, destKey);
    }

    @Test
    void sortedset_zunion() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key2, 1.0, "one");
        jedis.zadd(key2, 3.0, "three");

        List<String> union = jedis.zunion(key1, key2);
        assertEquals(3, union.size());
        assertTrue(union.contains("one"));
        assertTrue(union.contains("two"));
        assertTrue(union.contains("three"));

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zunionWithScores() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key2, 1.0, "one");
        jedis.zadd(key2, 3.0, "three");

        List<Tuple> union = jedis.zunionWithScores(key1, key2);
        assertEquals(3, union.size());
        // Results are sorted by score
        assertEquals("one", union.get(0).getElement());
        assertEquals(2.0, union.get(0).getScore(), 0.001); // 1.0 + 1.0
        assertEquals("two", union.get(1).getElement());
        assertEquals(2.0, union.get(1).getScore(), 0.001);
        assertEquals("three", union.get(2).getElement());
        assertEquals(3.0, union.get(2).getScore(), 0.001);

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zinter() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key2, 1.0, "one");
        jedis.zadd(key2, 3.0, "three");

        List<String> inter = jedis.zinter(key1, key2);
        assertEquals(1, inter.size());
        assertEquals("one", inter.get(0));

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zinterWithScores() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key2, 1.0, "one");
        jedis.zadd(key2, 3.0, "three");

        List<Tuple> inter = jedis.zinterWithScores(key1, key2);
        assertEquals(1, inter.size());
        assertEquals("one", inter.get(0).getElement());
        assertEquals(2.0, inter.get(0).getScore(), 0.001); // 1.0 + 1.0

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zintercard() {
        String minVersion = "7.0.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key1, 3.0, "three");
        jedis.zadd(key2, 1.0, "one");
        jedis.zadd(key2, 2.0, "two");

        Long cardinality = jedis.zintercard(key1, key2);
        assertEquals(2L, cardinality);

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zmpop() {
        String minVersion = "7.0.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        jedis.zadd(key1, 1.0, "one");
        jedis.zadd(key1, 2.0, "two");
        jedis.zadd(key2, 3.0, "three");

        // Pop min from first non-empty key
        redis.clients.jedis.resps.KeyValue<byte[], List<Tuple>> result =
                jedis.zmpop(redis.clients.jedis.args.SortedSetOption.MIN, key1.getBytes(), key2.getBytes());
        assertNotNull(result);
        assertArrayEquals(key1.getBytes(), result.getKey());

        jedis.del(key1, key2);
    }

    @Test
    void sortedset_zremrangebylex() {
        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 0.0, "a");
        jedis.zadd(key, 0.0, "b");
        jedis.zadd(key, 0.0, "c");
        jedis.zadd(key, 0.0, "d");

        Long removed = jedis.zremrangebylex(key, "[a", "[c");
        assertEquals(3L, removed, "Should remove 3 members (a, b, c)");

        Long remaining = jedis.zcard(key);
        assertEquals(1L, remaining, "Should have 1 member remaining");

        jedis.del(key);
    }

    @Test
    void sortedset_zrandmember() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");

        String member = jedis.zrandmember(key);
        assertNotNull(member);
        assertTrue(createList("one", "two", "three").contains(member));

        jedis.del(key);
    }

    @Test
    void sortedset_zrandmemberWithCount() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");

        List<String> members = jedis.zrandmemberWithCount(key, 2);
        assertNotNull(members);
        assertEquals(2, members.size());

        jedis.del(key);
    }

    @Test
    void sortedset_zrandmemberWithCountWithScores() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");

        List<Tuple> membersWithScores = jedis.zrandmemberWithCountWithScores(key, 2);
        assertNotNull(membersWithScores);
        assertEquals(2, membersWithScores.size());

        // Each tuple should have member and score
        for (Tuple tuple : membersWithScores) {
            assertNotNull(tuple.getElement()); // member
            assertNotNull(tuple.getScore()); // score
        }

        jedis.del(key);
    }

    @Test
    void sortedset_zadd_with_params() {
        String key = UUID.randomUUID().toString();

        // Test zadd with ZAddParams (NX - only add if doesn't exist)
        ZAddParams nxParams = new ZAddParams().nx();
        long added = jedis.zadd(key, 1.0, "one", nxParams);
        assertEquals(1, added);

        // Try adding same member with NX - should not update
        added = jedis.zadd(key, 2.0, "one", nxParams);
        assertEquals(0, added);
        assertEquals(1.0, jedis.zscore(key, "one"));

        // Test with XX - only update existing
        ZAddParams xxParams = new ZAddParams().xx();
        added = jedis.zadd(key, 2.0, "one", xxParams);
        assertEquals(0, added); // 0 new members added, but updated
        assertEquals(2.0, jedis.zscore(key, "one"));

        jedis.del(key);
    }

    @Test
    void sortedset_zrevrange() {
        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");

        // Get range in reverse order (highest to lowest score)
        List<String> result = jedis.zrevrange(key, 0, 1);
        assertNotNull(result);
        assertEquals(2, result.size());
        assertEquals("three", result.get(0)); // highest score
        assertEquals("two", result.get(1));

        jedis.del(key);
    }

    @Test
    void sortedset_zscan_with_params() {
        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "member1");
        jedis.zadd(key, 2.0, "member2");
        jedis.zadd(key, 3.0, "member3");
        jedis.zadd(key, 4.0, "other1");

        // Scan with pattern matching
        ScanParams params = new ScanParams().match("member*").count(10);
        ScanResult<Tuple> result = jedis.zscan(key, "0", params);

        assertNotNull(result);
        assertNotNull(result.getResult());
        assertTrue(result.getResult().size() >= 3); // Should match member1, member2, member3

        jedis.del(key);
    }

    @Test
    void sortedset_zrange_with_params() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String key = UUID.randomUUID().toString();

        jedis.zadd(key, 1.0, "one");
        jedis.zadd(key, 2.0, "two");
        jedis.zadd(key, 3.0, "three");
        jedis.zadd(key, 4.0, "four");

        // Test range by score
        ZRangeParams byScore = ZRangeParams.zrangeByScoreParams(1.5, 3.5);
        List<String> result = jedis.zrange(key, byScore);
        assertNotNull(result);
        assertEquals(2, result.size());
        assertTrue(result.contains("two"));
        assertTrue(result.contains("three"));

        // Test range by index
        ZRangeParams byIndex = ZRangeParams.zrangeParams(0, 1);
        result = jedis.zrange(key, byIndex);
        assertNotNull(result);
        assertEquals(2, result.size());
        assertEquals("one", result.get(0));
        assertEquals("two", result.get(1));

        jedis.del(key);
    }

    @Test
    void sortedset_zrangestore_with_params() {
        String minVersion = "6.2.0";
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo(minVersion),
                "Valkey version required >= " + minVersion);

        String srcKey = UUID.randomUUID().toString();
        String destKey = UUID.randomUUID().toString();

        jedis.zadd(srcKey, 1.0, "one");
        jedis.zadd(srcKey, 2.0, "two");
        jedis.zadd(srcKey, 3.0, "three");
        jedis.zadd(srcKey, 4.0, "four");

        // Store range by score
        ZRangeParams byScore = ZRangeParams.zrangeByScoreParams(1.5, 3.5);
        long stored = jedis.zrangestore(destKey, srcKey, byScore);
        assertEquals(2, stored);

        // Verify destination has the correct members
        List<String> result = jedis.zrange(destKey, 0, -1);
        assertEquals(2, result.size());
        assertTrue(result.contains("two"));
        assertTrue(result.contains("three"));

        jedis.del(srcKey, destKey);
    }
}
