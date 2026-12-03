/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.cluster;

import static glide.TestConfiguration.SERVER_VERSION;
import static glide.TestUtilities.assertDeepEquals;
import static glide.TestUtilities.commonClusterClientConfig;
import static glide.TestUtilities.concatenateArrays;
import static glide.TestUtilities.createClientWithRetry;
import static glide.TestUtilities.generateLuaLibCode;
import static glide.api.BaseClient.OK;
import static glide.api.models.GlideString.gs;
import static glide.api.models.commands.SortBaseOptions.OrderBy.DESC;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_PRIMARIES;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleSingleNodeRoute.RANDOM;
import static glide.utils.Java8Utils.createMap;
import static glide.utils.Java8Utils.repeat;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;

import glide.BatchTestUtilities.BatchBuilder;
import glide.api.GlideClusterClient;
import glide.api.models.ClusterBatch;
import glide.api.models.GlideString;
import glide.api.models.commands.SortOptions;
import glide.api.models.commands.batch.ClusterBatchOptions;
import glide.api.models.commands.function.FunctionRestorePolicy;
import glide.api.models.commands.stream.StreamAddOptions;
import glide.api.models.configuration.ProtocolVersion;
import glide.api.models.configuration.RequestRoutingConfiguration.SingleNodeRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SlotIdRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SlotType;
import glide.api.models.exceptions.RequestException;
import java.time.Instant;
import java.time.temporal.ChronoUnit;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.ExecutionException;
import java.util.stream.Stream;
import lombok.SneakyThrows;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Named;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.Arguments;
import org.junit.jupiter.params.provider.MethodSource;

@Timeout(10) // seconds
public class ClusterBatchTests {

    private static final List<Arguments> clients = new ArrayList<>();

    // Client setup runs once before the whole parameterized suite. Under heavy CI load the initial
    // connect can fail transiently, so use the shared bounded-retry helper (see its javadoc for why
    // Glide's native reconnect strategy is not sufficient here). See issue #5343.
    @BeforeAll
    @SneakyThrows
    public static void init() {
        clients.add(Arguments.of(Named.of("RESP2", connectWithRetry(ProtocolVersion.RESP2))));
        clients.add(Arguments.of(Named.of("RESP3", connectWithRetry(ProtocolVersion.RESP3))));
    }

    private static GlideClusterClient connectWithRetry(ProtocolVersion protocol) {
        return createClientWithRetry(
                () ->
                        GlideClusterClient.createClient(
                                commonClusterClientConfig().requestTimeout(7000).protocol(protocol).build()));
    }

    @AfterAll
    @SneakyThrows
    @SuppressWarnings("unchecked")
    public static void teardown() {
        for (Arguments client : clients) {
            ((Named<GlideClusterClient>) client.get()[0]).getPayload().close();
        }
    }

    @AfterEach
    @SneakyThrows
    @SuppressWarnings("unchecked")
    public void cleanup() {
        // Flush all databases to ensure clean state between tests
        for (Arguments client : clients) {
            ((Named<GlideClusterClient>) client.get()[0]).getPayload().flushall().get();
        }
    }

    public static Stream<Arguments> getClients() {
        return clients.stream();
    }

    @SneakyThrows
    public static Stream<Arguments> getClientsWithAtomic() {
        return getClients()
                .flatMap(
                        args -> Stream.of(true, false).map(isAtomic -> Arguments.of(args.get()[0], isAtomic)));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_info(GlideClusterClient clusterClient) {
        ClusterBatch transaction = new ClusterBatch(true).customCommand(new String[] {"info"});
        Object[] result = clusterClient.exec(transaction, true).get();
        assertTrue(((String) result[0]).contains("# Stats"));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void custom_command_info(GlideClusterClient clusterClient, boolean isAtomic) {
        ClusterBatch batch = new ClusterBatch(isAtomic).customCommand(new String[] {"ping"});
        Object[] result = clusterClient.exec(batch, true).get();
        assertEquals(result[0], "PONG");
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void info_simple_route_test(GlideClusterClient clusterClient, boolean isAtomic) {
        ClusterBatch batch = new ClusterBatch(isAtomic).info().info();
        ClusterBatchOptions options = ClusterBatchOptions.builder().route(RANDOM).build();

        Object[] result = clusterClient.exec(batch, true, options).get();

        assertTrue(((String) result[0]).contains("# Stats"));
        assertTrue(((String) result[1]).contains("# Stats"));
    }

    public static Stream<Arguments> getCommonBatchBuilders() {
        return glide.BatchTestUtilities.getCommonBatchBuilders()
                .flatMap(
                        test ->
                                getClients()
                                        .flatMap(
                                                client ->
                                                        Stream.of(true, false)
                                                                .map(
                                                                        isAtomic ->
                                                                                Arguments.of(
                                                                                        test.get()[0], // test name (String)
                                                                                        test.get()[1], // BatchBuilder
                                                                                        client.get()[0], // GlideClusterClient
                                                                                        isAtomic // boolean isAtomic
                                                                                        ))));
    }

    @SneakyThrows
    @ParameterizedTest(name = "{0} - isAtomic: {3}")
    @MethodSource("getCommonBatchBuilders")
    public void batches_with_group_of_commands(
            String testName, BatchBuilder builder, GlideClusterClient clusterClient, boolean isAtomic) {
        ClusterBatch batch = new ClusterBatch(isAtomic);
        Object[] expectedResult = builder.apply(batch, isAtomic);

        Object[] results = clusterClient.exec(batch, true).get();
        assertDeepEquals(expectedResult, results);
    }

    public static Stream<Arguments> getPrimaryNodeBatchBuilders() {
        return glide.BatchTestUtilities.getPrimaryNodeBatchBuilders()
                .flatMap(
                        test ->
                                getClients()
                                        .flatMap(
                                                client ->
                                                        Stream.of(true, false)
                                                                .map(
                                                                        isAtomic ->
                                                                                Arguments.of(
                                                                                        test.get()[0], // test name
                                                                                        test.get()[1], // builder
                                                                                        client.get()[0], // client
                                                                                        isAtomic))));
    }

    @SneakyThrows
    @ParameterizedTest(name = "{0} - isAtomic: {3}")
    @MethodSource("getPrimaryNodeBatchBuilders")
    public void keyless_batches_with_group_of_commands(
            String testName, BatchBuilder builder, GlideClusterClient clusterClient, boolean isAtomic) {
        ClusterBatch batch = new ClusterBatch(isAtomic);
        Object[] expectedResult = builder.apply(batch, isAtomic);
        if (expectedResult.length == 0 && !isAtomic) {
            // Empty pipelines returns an error
            return;
        }
        SingleNodeRoute route = new SlotIdRoute(1, SlotType.PRIMARY);
        ClusterBatchOptions options = ClusterBatchOptions.builder().route(route).build();
        Object[] results = clusterClient.exec(batch, true, options).get();

        assertDeepEquals(expectedResult, results);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    public void test_batch_large_values(GlideClusterClient clusterClient, boolean isAtomic) {
        // Skip on macOS - the macOS tests run on self hosted VMs which have resource limits
        // making this test flaky with "no buffer space available" errors. See -
        // https://github.com/valkey-io/valkey-glide/issues/4902
        String os = System.getProperty("os.name").toLowerCase();
        if (os.contains("mac")) {
            return;
        }
        int length = 1 << 25; // 33mb
        String key = new String(new char[length]).replace("\\0", "0");
        String value = new String(new char[length]).replace("\\0", "0");

        ClusterBatch batch = new ClusterBatch(isAtomic);
        batch.set(key, value);
        batch.get(key);

        Object[] expectedResult =
                new Object[] {
                    OK, // batch.set(key, value);
                    value, // batch.get(key);
                };

        Object[] result = clusterClient.exec(batch, true).get();
        assertArrayEquals(expectedResult, result);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    public void test_batch_many_arguments(GlideClusterClient clusterClient, boolean isAtomic) {
        // ~52k arguments in one batch: far past the JNI default local reference capacity, and
        // every argument goes through the native per-argument copy. Value lengths vary and
        // include an empty value, so bytes left over in a reused native buffer would show up.
        String key = UUID.randomUUID().toString();
        int fieldCount = 50;
        int commandCount = 1_000;
        String[] fields = new String[fieldCount];
        String[] expectedValues = new String[fieldCount];
        Map<String, String> fieldValues = new LinkedHashMap<>();
        for (int i = 0; i < fieldCount; i++) {
            fields[i] = "field" + i;
            expectedValues[i] = repeat("v", (i * 37) % 200);
            fieldValues.put(fields[i], expectedValues[i]);
        }

        ClusterBatch batch = new ClusterBatch(isAtomic);
        batch.hset(key, fieldValues);
        for (int i = 0; i < commandCount; i++) {
            batch.hmget(key, fields);
        }

        Object[] result = clusterClient.exec(batch, true).get();
        assertEquals(commandCount + 1, result.length);
        assertEquals((long) fieldCount, result[0]);
        for (int i = 1; i <= commandCount; i++) {
            assertArrayEquals(expectedValues, (Object[]) result[i]);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void lastsave(GlideClusterClient clusterClient, boolean isAtomic) {
        Instant yesterday = Instant.now().minus(1, ChronoUnit.DAYS);
        Object[] response = clusterClient.exec(new ClusterBatch(isAtomic).lastsave(), true).get();
        assertTrue(Instant.ofEpochSecond((long) response[0]).isAfter(yesterday));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void objectFreq(GlideClusterClient clusterClient, boolean isAtomic) {
        String objectFreqKey = "key";
        String maxmemoryPolicy = "maxmemory-policy";
        String oldPolicy =
                clusterClient.configGet(new String[] {maxmemoryPolicy}).get().get(maxmemoryPolicy);
        try {
            ClusterBatch batch = new ClusterBatch(isAtomic);
            batch.configSet(Collections.singletonMap(maxmemoryPolicy, "allkeys-lfu"));
            batch.set(objectFreqKey, "");
            batch.objectFreq(objectFreqKey);
            Object[] response = clusterClient.exec(batch, true).get();
            assertEquals(OK, response[0]);
            assertEquals(OK, response[1]);
            assertTrue((long) response[2] >= 0L);
        } finally {
            clusterClient.configSet(Collections.singletonMap(maxmemoryPolicy, oldPolicy));
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void objectIdletime(GlideClusterClient clusterClient, boolean isAtomic) {
        String objectIdletimeKey = "key";
        ClusterBatch batch = new ClusterBatch(isAtomic);
        batch.set(objectIdletimeKey, "");
        batch.objectIdletime(objectIdletimeKey);
        Object[] response = clusterClient.exec(batch, true).get();
        assertEquals(OK, response[0]);
        assertTrue((long) response[1] >= 0L);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void objectRefcount(GlideClusterClient clusterClient, boolean isAtomic) {
        String objectRefcountKey = "key";
        ClusterBatch batch = new ClusterBatch(isAtomic);
        batch.set(objectRefcountKey, "");
        batch.objectRefcount(objectRefcountKey);
        Object[] response = clusterClient.exec(batch, true).get();
        assertEquals(OK, response[0]);
        assertTrue((long) response[1] >= 0L);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void zrank_zrevrank_withscores(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.2.0"));
        String zSetKey1 = "{key}:zsetKey1-" + UUID.randomUUID();
        ClusterBatch batch = new ClusterBatch(true);
        batch.zadd(zSetKey1, createMap("one", 1.0, "two", 2.0, "three", 3.0));
        batch.zrankWithScore(zSetKey1, "one");
        batch.zrevrankWithScore(zSetKey1, "one");

        Object[] result = clusterClient.exec(batch, true).get();
        assertEquals(3L, result[0]);
        assertArrayEquals(new Object[] {0L, 1.0}, (Object[]) result[1]);
        assertArrayEquals(new Object[] {2L, 1.0}, (Object[]) result[2]);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void watch(GlideClusterClient clusterClient) {
        String key1 = "{key}-1" + UUID.randomUUID();
        String key2 = "{key}-2" + UUID.randomUUID();
        String key3 = "{key}-3" + UUID.randomUUID();
        String key4 = "{key}-4" + UUID.randomUUID();
        String foobarString = "foobar";
        String helloString = "hello";
        String[] keys = new String[] {key1, key2, key3};
        ClusterBatch setFoobarTransaction = new ClusterBatch(true);
        ClusterBatch setHelloTransaction = new ClusterBatch(true);
        String[] expectedExecResponse = new String[] {OK, OK, OK};

        // Returns null when a watched key is modified before it is executed in a transaction command.
        // Transaction commands are not performed.
        assertEquals(OK, clusterClient.watch(keys).get());
        assertEquals(OK, clusterClient.set(key2, helloString).get());
        setFoobarTransaction.set(key1, foobarString).set(key2, foobarString).set(key3, foobarString);
        assertNull(clusterClient.exec(setFoobarTransaction, true).get()); // Sanity check
        assertNull(clusterClient.get(key1).get());
        assertEquals(helloString, clusterClient.get(key2).get());
        assertNull(clusterClient.get(key3).get());

        // Transaction executes command successfully with a read command on the watch key before
        // transaction is executed.
        assertEquals(OK, clusterClient.watch(keys).get());
        assertEquals(helloString, clusterClient.get(key2).get());
        assertArrayEquals(expectedExecResponse, clusterClient.exec(setFoobarTransaction, true).get());
        assertEquals(foobarString, clusterClient.get(key1).get()); // Sanity check
        assertEquals(foobarString, clusterClient.get(key2).get());
        assertEquals(foobarString, clusterClient.get(key3).get());

        // Transaction executes command successfully with unmodified watched keys
        assertEquals(OK, clusterClient.watch(keys).get());
        assertArrayEquals(expectedExecResponse, clusterClient.exec(setFoobarTransaction, true).get());
        assertEquals(foobarString, clusterClient.get(key1).get()); // Sanity check
        assertEquals(foobarString, clusterClient.get(key2).get());
        assertEquals(foobarString, clusterClient.get(key3).get());

        // Transaction executes command successfully with a modified watched key but is not in the
        // transaction.
        assertEquals(OK, clusterClient.watch(new String[] {key4}).get());
        setHelloTransaction.set(key1, helloString).set(key2, helloString).set(key3, helloString);
        assertArrayEquals(expectedExecResponse, clusterClient.exec(setHelloTransaction, true).get());
        assertEquals(helloString, clusterClient.get(key1).get()); // Sanity check
        assertEquals(helloString, clusterClient.get(key2).get());
        assertEquals(helloString, clusterClient.get(key3).get());

        // TODO activate test when https://github.com/valkey-io/valkey-glide/issues/2380 fixed
        // ExecutionException executionException =
        //         assertThrows(ExecutionException.class, () -> clusterClient.watch(new String[]
        // {}).get());
        // assertInstanceOf(RequestException.class, executionException.getCause());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void unwatch(GlideClusterClient clusterClient) {
        String key1 = "{key}-1" + UUID.randomUUID();
        String key2 = "{key}-2" + UUID.randomUUID();
        String foobarString = "foobar";
        String helloString = "hello";
        String[] keys = new String[] {key1, key2};
        ClusterBatch setFoobarTransaction = new ClusterBatch(true);
        String[] expectedExecResponse = new String[] {OK, OK};

        // UNWATCH returns OK when there no watched keys
        assertEquals(OK, clusterClient.unwatch().get());

        // Transaction executes successfully after modifying a watched key then calling UNWATCH
        assertEquals(OK, clusterClient.watch(keys).get());
        assertEquals(OK, clusterClient.set(key2, helloString).get());
        assertEquals(OK, clusterClient.unwatch().get());
        assertEquals(OK, clusterClient.unwatch(ALL_PRIMARIES).get());
        setFoobarTransaction.set(key1, foobarString).set(key2, foobarString);
        assertArrayEquals(expectedExecResponse, clusterClient.exec(setFoobarTransaction, true).get());
        assertEquals(foobarString, clusterClient.get(key1).get());
        assertEquals(foobarString, clusterClient.get(key2).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void spublish(GlideClusterClient clusterClient, boolean isAtomic) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");
        ClusterBatch batch = new ClusterBatch(isAtomic).publish("messagae", "Schannel", true);

        assertArrayEquals(new Object[] {0L}, clusterClient.exec(batch, true).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void sort(GlideClusterClient clusterClient, boolean isAtomic) {
        String prefix = "{" + UUID.randomUUID() + "}:";
        String key1 = prefix + "1";
        String key2 = prefix + "2";
        String key3 = prefix + "3";
        String key4 = prefix + "4";
        String key5 = prefix + "5";
        String key6 = prefix + "6";
        String[] descendingList = new String[] {"3", "2", "1"};
        ClusterBatch batch = new ClusterBatch(isAtomic);
        String[] ascendingListByAge = new String[] {"Bob", "Alice"};
        String[] descendingListByAge = new String[] {"Alice", "Bob"};
        batch
                .lpush(key1, new String[] {"3", "1", "2"})
                .sort(key1, SortOptions.builder().orderBy(DESC).build())
                .sortStore(key1, key2, SortOptions.builder().orderBy(DESC).build())
                .lrange(key2, 0, -1);

        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            batch.sortReadOnly(key1, SortOptions.builder().orderBy(DESC).build());
        }

        if (SERVER_VERSION.isGreaterThanOrEqualTo("8.0.0")) {
            batch
                    .hset(key3, createMap("name", "Alice", "age", "30"))
                    .hset(key4, createMap("name", "Bob", "age", "25"))
                    .lpush(key5, new String[] {"4", "3"})
                    .sort(
                            key5,
                            SortOptions.builder()
                                    .byPattern(prefix + "*->age")
                                    .getPattern(prefix + "*->name")
                                    .build())
                    .sort(
                            key5,
                            SortOptions.builder()
                                    .orderBy(DESC)
                                    .byPattern(prefix + "*->age")
                                    .getPattern(prefix + "*->name")
                                    .build())
                    .sortStore(
                            key5,
                            key6,
                            SortOptions.builder()
                                    .byPattern(prefix + "*->age")
                                    .getPattern(prefix + "*->name")
                                    .build())
                    .lrange(key6, 0, -1)
                    .sortStore(
                            key5,
                            key6,
                            SortOptions.builder()
                                    .orderBy(DESC)
                                    .byPattern(prefix + "*->age")
                                    .getPattern(prefix + "*->name")
                                    .build())
                    .lrange(key6, 0, -1);
        }

        Object[] results = clusterClient.exec(batch, true).get();
        Object[] expectedResult =
                new Object[] {
                    3L, // lpush(key1, new String[] {"3", "1", "2"})
                    descendingList, // sort(key1, SortOptions.builder().orderBy(DESC).build())
                    3L, // sortStore(key1, key2, SortOptions.builder().orderBy(DESC).build())
                    descendingList, // lrange(key2, 0, -1)
                };

        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            expectedResult =
                    concatenateArrays(
                            expectedResult, new Object[] {descendingList} // sortReadOnly(key1, SortOptions)
                            );
        }

        if (SERVER_VERSION.isGreaterThanOrEqualTo("8.0.0")) {
            expectedResult =
                    concatenateArrays(
                            expectedResult,
                            new Object[] {
                                2L, // hset(key3, createMap("name", "Alice", "age", "30"))
                                2L, // hset(key4, createMap("name", "Bob", "age", "25"))
                                2L, // lpush(key5, new String[] {"4", "3"})
                                ascendingListByAge, // sort(key5, SortOptions)
                                descendingListByAge, // sort(key5, SortOptions)
                                2L, // sortStore(key5, key6, SortOptions)
                                ascendingListByAge, // lrange(key6, 0, -1)
                                2L, // sortStore(key5, key6, SortOptions)
                                descendingListByAge, // lrange(key6, 0, -1)
                            });
        }

        assertDeepEquals(expectedResult, results);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    public void waitTest(GlideClusterClient clusterClient, boolean isAtomic) {
        // setup
        String key = UUID.randomUUID().toString();
        long numreplicas = 1L;
        long timeout = 1000L;
        ClusterBatch batch = new ClusterBatch(isAtomic);

        batch.set(key, "value").wait(numreplicas, timeout);
        Object[] results = clusterClient.exec(batch, true).get();
        Object[] expectedResult =
                new Object[] {
                    OK, // set(key,  "value")
                    0L, // wait(numreplicas, timeout)
                };
        assertEquals(expectedResult[0], results[0]);
        assertTrue((Long) expectedResult[1] <= (Long) results[1]);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void test_batch_function_dump_restore(GlideClusterClient clusterClient, boolean isAtomic) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"));
        String libName = "mylib";
        String funcName = "myfun";
        String code =
                generateLuaLibCode(libName, Collections.singletonMap(funcName, "return args[1]"), true);

        // Setup
        clusterClient.functionLoad(code, true).get();

        // Verify functionDump
        ClusterBatch batch = new ClusterBatch(isAtomic).withBinaryOutput().functionDump();
        Object[] result = clusterClient.exec(batch, true).get();
        GlideString payload = (GlideString) result[0];

        // Verify functionRestore
        batch = new ClusterBatch(isAtomic);
        batch.functionRestore(payload.getBytes(), FunctionRestorePolicy.REPLACE);
        // For the cluster mode, PRIMARY SlotType is required to avoid the error:
        //  "RequestError: An error was signalled by the server -
        //   ReadOnly: You can't write against a read only replica."
        ClusterBatchOptions options =
                ClusterBatchOptions.builder().route(new SlotIdRoute(1, SlotType.PRIMARY)).build();

        Object[] response = clusterClient.exec(batch, true, options).get();
        assertEquals(OK, response[0]);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    @SneakyThrows
    public void test_batch_xinfoStream(GlideClusterClient clusterClient, boolean isAtomic) {
        ClusterBatch batch = new ClusterBatch(isAtomic);
        final String streamKey = "{streamKey}-" + UUID.randomUUID();
        LinkedHashMap<String, Object> expectedStreamInfo =
                new LinkedHashMap<String, Object>() {
                    {
                        put("radix-tree-keys", 1L);
                        put("radix-tree-nodes", 2L);
                        put("length", 1L);
                        put("groups", 0L);
                        put("first-entry", new Object[] {"0-1", new Object[] {"field1", "value1"}});
                        put("last-generated-id", "0-1");
                        put("last-entry", new Object[] {"0-1", new Object[] {"field1", "value1"}});
                    }
                };
        LinkedHashMap<String, Object> expectedStreamFullInfo =
                new LinkedHashMap<String, Object>() {
                    {
                        put("radix-tree-keys", 1L);
                        put("radix-tree-nodes", 2L);
                        put("entries", new Object[][] {{"0-1", new Object[] {"field1", "value1"}}});
                        put("length", 1L);
                        put("groups", new Object[0]);
                        put("last-generated-id", "0-1");
                    }
                };

        batch
                .xadd(
                        streamKey,
                        Collections.singletonMap("field1", "value1"),
                        StreamAddOptions.builder().id("0-1").build())
                .xinfoStream(streamKey)
                .xinfoStreamFull(streamKey);

        Object[] results = clusterClient.exec(batch, true).get();

        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            expectedStreamInfo.put("max-deleted-entry-id", "0-0");
            expectedStreamInfo.put("entries-added", 1L);
            expectedStreamInfo.put("recorded-first-entry-id", "0-1");
            expectedStreamFullInfo.put("max-deleted-entry-id", "0-0");
            expectedStreamFullInfo.put("entries-added", 1L);
            expectedStreamFullInfo.put("recorded-first-entry-id", "0-1");
        }

        assertDeepEquals(
                new Object[] {
                    "0-1", // xadd(streamKey, Collections.singletonMap("field1", "value1"), ...
                    // .id("0-1").build());
                    expectedStreamInfo, // xinfoStream(streamKey)
                    expectedStreamFullInfo, // xinfoStreamFull(streamKey)
                },
                results);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    public void binary_strings(GlideClusterClient clusterClient, boolean isAtomic) {
        String key = UUID.randomUUID().toString();
        clusterClient.set(key, "_").get();
        // use dump to ensure that we have non-string convertible bytes
        byte[] bytes = clusterClient.dump(gs(key)).get();

        ClusterBatch batch =
                new ClusterBatch(isAtomic).withBinaryOutput().set(gs(key), gs(bytes)).get(gs(key));

        Object[] responses = clusterClient.exec(batch, true).get();

        assertDeepEquals(
                new Object[] {
                    OK, gs(bytes),
                },
                responses);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithAtomic")
    public void slot_id_route_out_of_range_rejected(
            GlideClusterClient clusterClient, boolean isAtomic) {
        for (int invalidSlot : new int[] {16384, 70000, -1}) {
            SingleNodeRoute route = new SlotIdRoute(invalidSlot, SlotType.PRIMARY);

            // Command test
            ExecutionException cmdException =
                    assertThrows(
                            ExecutionException.class,
                            () -> clusterClient.customCommand(new String[] {"PING"}, route).get());
            assertInstanceOf(RequestException.class, cmdException.getCause());
            assertTrue(cmdException.getCause().getMessage().contains("Invalid slot ID"));

            // Batch test
            ClusterBatch batch = new ClusterBatch(isAtomic).ping();
            ClusterBatchOptions options = ClusterBatchOptions.builder().route(route).build();
            ExecutionException batchException =
                    assertThrows(
                            ExecutionException.class, () -> clusterClient.exec(batch, true, options).get());
            assertInstanceOf(RequestException.class, batchException.getCause());
            assertTrue(batchException.getCause().getMessage().contains("Invalid slot ID"));
        }
    }
}
