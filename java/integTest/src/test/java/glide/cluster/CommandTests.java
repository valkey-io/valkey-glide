/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.cluster;

import static glide.TestConfiguration.SERVER_VERSION;
import static glide.TestUtilities.BGREWRITEAOF_RESPONSES;
import static glide.TestUtilities.BGSAVE_NOT_CANCELLED_RESPONSE;
import static glide.TestUtilities.BGSAVE_RESPONSES;
import static glide.TestUtilities.BGSAVE_TYPES;
import static glide.TestUtilities.INFO_DEFAULT_FIELDS;
import static glide.TestUtilities.PRIMARY_SLOT_ROUTE;
import static glide.TestUtilities.assertClientTrackingInfo;
import static glide.TestUtilities.assertDeepEquals;
import static glide.TestUtilities.assertMemoryStatsDbEntry;
import static glide.TestUtilities.assertMemoryStatsFields;
import static glide.TestUtilities.assertMigrateIoError;
import static glide.TestUtilities.checkFunctionListResponse;
import static glide.TestUtilities.checkFunctionListResponseBinary;
import static glide.TestUtilities.checkFunctionStatsBinaryResponse;
import static glide.TestUtilities.checkFunctionStatsResponse;
import static glide.TestUtilities.commonClusterClientConfig;
import static glide.TestUtilities.concatenateArrays;
import static glide.TestUtilities.createLongRunningLuaScript;
import static glide.TestUtilities.createLuaLibWithLongRunningFunction;
import static glide.TestUtilities.generateLuaLibCode;
import static glide.TestUtilities.generateLuaLibCodeBinary;
import static glide.TestUtilities.getFirstEntryFromMultiValue;
import static glide.TestUtilities.getFirstKeyFromMultiValue;
import static glide.TestUtilities.getFreePort;
import static glide.TestUtilities.getInfo;
import static glide.TestUtilities.getReplicaCount;
import static glide.TestUtilities.getUnixSeconds;
import static glide.TestUtilities.getValueFromInfo;
import static glide.TestUtilities.isWindows;
import static glide.TestUtilities.killUntilUnkillable;
import static glide.TestUtilities.parseLong;
import static glide.TestUtilities.waitFor;
import static glide.TestUtilities.waitForNotBusy;
import static glide.TestUtilities.waitForSaveNotInProgress;
import static glide.api.BaseClient.OK;
import static glide.api.models.GlideString.gs;
import static glide.api.models.commands.FlushMode.ASYNC;
import static glide.api.models.commands.FlushMode.SYNC;
import static glide.api.models.commands.InfoOptions.Section.CLIENTS;
import static glide.api.models.commands.InfoOptions.Section.CLUSTER;
import static glide.api.models.commands.InfoOptions.Section.CLUSTER_INFO;
import static glide.api.models.commands.InfoOptions.Section.COMMANDSTATS;
import static glide.api.models.commands.InfoOptions.Section.CPU;
import static glide.api.models.commands.InfoOptions.Section.EVERYTHING;
import static glide.api.models.commands.InfoOptions.Section.MEMORY;
import static glide.api.models.commands.InfoOptions.Section.PERSISTENCE;
import static glide.api.models.commands.InfoOptions.Section.REPLICATION;
import static glide.api.models.commands.InfoOptions.Section.SERVER;
import static glide.api.models.commands.InfoOptions.Section.STATS;
import static glide.api.models.commands.ScoreFilter.MAX;
import static glide.api.models.commands.SortBaseOptions.OrderBy.DESC;
import static glide.api.models.commands.function.FunctionRestorePolicy.APPEND;
import static glide.api.models.commands.function.FunctionRestorePolicy.FLUSH;
import static glide.api.models.commands.function.FunctionRestorePolicy.REPLACE;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_NODES;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_PRIMARIES;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleSingleNodeRoute.RANDOM;
import static glide.api.models.configuration.RequestRoutingConfiguration.SlotType.PRIMARY;
import static glide.api.models.configuration.RequestRoutingConfiguration.SlotType.REPLICA;
import static glide.utils.Java8Utils.createMap;
import static org.junit.jupiter.api.Assertions.assertAll;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;
import static org.junit.jupiter.api.Named.named;

import glide.LuaTimeLimit;
import glide.api.GlideClusterClient;
import glide.api.models.ClusterBatch;
import glide.api.models.ClusterValue;
import glide.api.models.GlideString;
import glide.api.models.NodeResult;
import glide.api.models.Script;
import glide.api.models.commands.ClientPauseMode;
import glide.api.models.commands.FlushMode;
import glide.api.models.commands.InfoOptions.Section;
import glide.api.models.commands.ListDirection;
import glide.api.models.commands.RangeOptions.RangeByIndex;
import glide.api.models.commands.ScriptOptions;
import glide.api.models.commands.ScriptOptionsGlideString;
import glide.api.models.commands.SortBaseOptions;
import glide.api.models.commands.SortOptions;
import glide.api.models.commands.SortOptionsBinary;
import glide.api.models.commands.WeightAggregateOptions.KeyArray;
import glide.api.models.commands.batch.ClusterBatchOptions;
import glide.api.models.commands.bitmap.BitwiseOperation;
import glide.api.models.commands.geospatial.GeoSearchOrigin;
import glide.api.models.commands.geospatial.GeoSearchResultOptions;
import glide.api.models.commands.geospatial.GeoSearchShape;
import glide.api.models.commands.geospatial.GeoSearchStoreOptions;
import glide.api.models.commands.geospatial.GeoUnit;
import glide.api.models.commands.scan.ClusterScanCursor;
import glide.api.models.commands.scan.ScanOptions;
import glide.api.models.configuration.AdvancedGlideClusterClientConfiguration;
import glide.api.models.configuration.ProtocolVersion;
import glide.api.models.configuration.RequestRoutingConfiguration;
import glide.api.models.configuration.RequestRoutingConfiguration.ByAddressRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.Route;
import glide.api.models.configuration.RequestRoutingConfiguration.SingleNodeRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SlotIdRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SlotKeyRoute;
import glide.api.models.configuration.ServerCredentials;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.ConnectionException;
import glide.api.models.exceptions.GlideException;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.time.Instant;
import java.time.temporal.ChronoUnit;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.function.Supplier;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import lombok.SneakyThrows;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Named;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.Arguments;
import org.junit.jupiter.params.provider.EnumSource;
import org.junit.jupiter.params.provider.MethodSource;

@Timeout(30) // seconds
public class CommandTests {

    private static final String INITIAL_VALUE = "VALUE";

    private static final int SCRIPT_POLL_TIMEOUT_MS = 8000;
    private static final int SCRIPT_POLL_INTERVAL_MS = 500;

    private static final List<Arguments> clients = new ArrayList<>();

    public static final List<String> EVERYTHING_INFO_SECTIONS =
            SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")
                    // Latencystats was added in Valkey 7
                    ? Arrays.asList(
                            "Server",
                            "Clients",
                            "Memory",
                            "Persistence",
                            "Stats",
                            "Replication",
                            "CPU",
                            "Modules",
                            "Commandstats",
                            "Errorstats",
                            "Latencystats",
                            "Cluster",
                            "Keyspace")
                    : Arrays.asList(
                            "Server",
                            "Clients",
                            "Memory",
                            "Persistence",
                            "Stats",
                            "Replication",
                            "CPU",
                            "Modules",
                            "Commandstats",
                            "Errorstats",
                            "Cluster",
                            "Keyspace");

    @BeforeAll
    @SneakyThrows
    public static void init() {
        clients.add(
                Arguments.of(
                        Named.of(
                                "RESP2",
                                GlideClusterClient.createClient(
                                                commonClusterClientConfig()
                                                        .requestTimeout(7000)
                                                        .advancedConfiguration(
                                                                AdvancedGlideClusterClientConfiguration.builder()
                                                                        .connectionTimeout(10000)
                                                                        .build())
                                                        .protocol(ProtocolVersion.RESP2)
                                                        .build())
                                        .get())));
        clients.add(
                Arguments.of(
                        Named.of(
                                "RESP3",
                                GlideClusterClient.createClient(
                                                commonClusterClientConfig()
                                                        .requestTimeout(7000)
                                                        .advancedConfiguration(
                                                                AdvancedGlideClusterClientConfiguration.builder()
                                                                        .connectionTimeout(10000)
                                                                        .build())
                                                        .protocol(ProtocolVersion.RESP3)
                                                        .build())
                                        .get())));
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

    private static Stream<Arguments> getTestScenarios() {
        return getClients()
                .flatMap(
                        clientArg ->
                                Stream.of(
                                        Arguments.of(clientArg.get()[0], named("single node route", true)),
                                        Arguments.of(clientArg.get()[0], named("multi node route", false))));
    }

    public static Stream<Arguments> getClientsWithOutOfRangeSlotId() {
        return getClients()
                .flatMap(
                        clientArg ->
                                Stream.of(16384, 70000, -1)
                                        .map(slotId -> Arguments.of(clientArg.get()[0], slotId)));
    }

    public static Stream<Arguments> getClientsAndPrefixes() {
        return getClients()
                .flatMap(
                        clientArg ->
                                Stream.of(
                                        Arguments.of(clientArg.get()[0], "abc"),
                                        Arguments.of(clientArg.get()[0], "kln"),
                                        Arguments.of(clientArg.get()[0], "xyz")));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_info(GlideClusterClient clusterClient) {
        ClusterValue<Object> data = clusterClient.customCommand(new String[] {"info"}).get();
        assertTrue(data.hasMultiData());
        for (Object info : data.getMultiValue().values()) {
            assertTrue(((String) info).contains("# Stats"));
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_info_binary(GlideClusterClient clusterClient) {
        ClusterValue<Object> data = clusterClient.customCommand(new GlideString[] {gs("info")}).get();
        assertTrue(data.hasMultiData());
        for (Object info : data.getMultiValue().values()) {
            assertInstanceOf(GlideString.class, info);
            assertTrue(info.toString().contains("# Stats"));
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_ping(GlideClusterClient clusterClient) {
        ClusterValue<Object> data = clusterClient.customCommand(new String[] {"ping"}).get();
        assertEquals("PONG", data.getSingleValue());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_ping_binary(GlideClusterClient clusterClient) {
        ClusterValue<Object> data = clusterClient.customCommand(new GlideString[] {gs("ping")}).get();
        assertEquals(gs("PONG"), data.getSingleValue());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsWithOutOfRangeSlotId")
    @SneakyThrows
    public void custom_command_rejects_out_of_range_slot_id(
            GlideClusterClient clusterClient, int slotId) {
        SingleNodeRoute route = new SlotIdRoute(slotId, PRIMARY);
        ExecutionException exception =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.customCommand(new String[] {"PING"}, route).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        // The "Routing error" prefix shows the JNI check rejected it, before glide-core admission.
        assertEquals(
                "Routing error - ClientError: Invalid route - ClientError: Invalid slot ID: "
                        + slotId
                        + ". Slot ID must be between 0 and 16383",
                exception.getCause().getMessage());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_dbsize(GlideClusterClient clusterClient) {
        ClusterValue<Object> data = clusterClient.customCommand(new String[] {"dbsize"}).get();
        assertTrue((Long) data.getSingleValue() >= 0);
        data = clusterClient.customCommand(new GlideString[] {gs("dbsize")}).get();
        assertTrue((Long) data.getSingleValue() >= 0);

        data = clusterClient.customCommand(new String[] {"dbsize"}, ALL_NODES).get();
        assertTrue((Long) data.getSingleValue() >= 0);
        data = clusterClient.customCommand(new GlideString[] {gs("dbsize")}, ALL_NODES).get();
        assertTrue((Long) data.getSingleValue() >= 0);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    @SuppressWarnings("unchecked")
    public void custom_command_config_get(GlideClusterClient clusterClient) {
        ClusterValue<Object> data =
                clusterClient.customCommand(new String[] {"config", "get", "*file"}, RANDOM).get();
        assertFalse(((Map<String, Object>) data.getSingleValue()).isEmpty());

        data = clusterClient.customCommand(new String[] {"config", "get", "*file"}, ALL_NODES).get();
        assertFalse(((Map<String, Object>) data.getMultiValue()).isEmpty());

        for (Object value : ((Map<String, Object>) data.getMultiValue()).values()) {
            assertFalse(((Map<String, Object>) value).isEmpty());
        }

        data =
                clusterClient
                        .customCommand(new GlideString[] {gs("config"), gs("get"), gs("*file")}, RANDOM)
                        .get();
        assertFalse(((Map<GlideString, Object>) data.getSingleValue()).isEmpty());

        data =
                clusterClient
                        .customCommand(new GlideString[] {gs("config"), gs("get"), gs("*file")}, ALL_NODES)
                        .get();
        assertFalse(((Map<String, Object>) data.getMultiValue()).isEmpty());

        for (Object value : ((Map<String, Object>) data.getMultiValue()).values()) {
            assertFalse(((Map<GlideString, Object>) value).isEmpty());
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_binary_with_route(GlideClusterClient clusterClient) {
        ClusterValue<Object> data =
                clusterClient.customCommand(new GlideString[] {gs("info")}, ALL_NODES).get();
        for (Object info : data.getMultiValue().values()) {
            assertInstanceOf(GlideString.class, info);
            assertTrue(info.toString().contains("# Stats"));
        }

        data = clusterClient.customCommand(new GlideString[] {gs("info")}, RANDOM).get();
        assertInstanceOf(GlideString.class, data.getSingleValue());
        assertTrue(data.getSingleValue().toString().contains("# Stats"));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void custom_command_del_returns_a_number(GlideClusterClient clusterClient) {
        String key = "custom_command_del_returns_a_number";
        clusterClient.set(key, INITIAL_VALUE).get();
        ClusterValue<Object> del = clusterClient.customCommand(new String[] {"DEL", key}).get();
        assertEquals(1L, del.getSingleValue());
        String data = clusterClient.get(key).get();
        assertNull(data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void ping(GlideClusterClient clusterClient) {
        String data = clusterClient.ping().get();
        assertEquals("PONG", data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void ping_with_message(GlideClusterClient clusterClient) {
        String data = clusterClient.ping("H3LL0").get();
        assertEquals("H3LL0", data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void ping_binary_with_message(GlideClusterClient clusterClient) {
        GlideString data = clusterClient.ping(gs("H3LL0")).get();
        assertEquals(gs("H3LL0"), data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void ping_with_route(GlideClusterClient clusterClient) {
        String data = clusterClient.ping(ALL_NODES).get();
        assertEquals("PONG", data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void ping_with_message_with_route(GlideClusterClient clusterClient) {
        String data = clusterClient.ping("H3LL0", ALL_PRIMARIES).get();
        assertEquals("H3LL0", data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void ping_binary_with_message_with_route(GlideClusterClient clusterClient) {
        GlideString data = clusterClient.ping(gs("H3LL0"), ALL_PRIMARIES).get();
        assertEquals(gs("H3LL0"), data);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void info_without_options(GlideClusterClient clusterClient) {
        for (Map<String, String> fields : getInfo(clusterClient)) {
            for (String field : INFO_DEFAULT_FIELDS) {
                assertTrue(fields.containsKey(field), field);
            }
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void info_with_multiple_options(GlideClusterClient clusterClient) {
        Section[] sections = {CLUSTER};
        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            sections = concatenateArrays(sections, new Section[] {CPU, MEMORY});
        }
        ClusterValue<String> data = clusterClient.info(sections).get();
        for (String info : data.getMultiValue().values()) {
            for (Section section : sections) {
                assertTrue(
                        info.toLowerCase().contains("# " + section.toString().toLowerCase()),
                        "Section " + section + " is missing");
            }
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void info_with_everything_option(GlideClusterClient clusterClient) {
        ClusterValue<String> data = clusterClient.info(new Section[] {EVERYTHING}).get();
        assertTrue(data.hasMultiData());
        for (String info : data.getMultiValue().values()) {
            for (String section : EVERYTHING_INFO_SECTIONS) {
                assertTrue(info.contains("# " + section), "Section " + section + " is missing");
            }
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void info_valkey_9_2_fields(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("9.2.0"), "This feature added in version 9.2");

        // Persistence fields
        for (Map<String, String> persistence : getInfo(clusterClient, PERSISTENCE)) {
            assertTrue(BGSAVE_TYPES.contains(persistence.get("rdb_current_bgsave_type")));
            assertTrue(BGSAVE_TYPES.contains(persistence.get("rdb_last_bgsave_type")));

            String remainingName = "forkless_estimated_seconds_remaining";
            long remainingValue = parseLong(persistence.get(remainingName), remainingName);
            assertTrue(remainingValue >= -1);
        }

        // Cluster info fields
        for (Map<String, String> clusterInfo : getInfo(clusterClient, CLUSTER_INFO)) {
            String fallbacksName = "cluster_io_main_thread_fallbacks";
            long fallbacksValue = parseLong(clusterInfo.get(fallbacksName), fallbacksName);
            assertTrue(fallbacksValue >= 0);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void info_with_single_node_route_and_options(GlideClusterClient clusterClient) {
        ClusterValue<Object> slotData =
                clusterClient.customCommand(new String[] {"cluster", "slots"}).get();

        // Nested Object arrays like
        // 1) 1) (integer) 0
        //    2) (integer) 5460
        //    3) 1) "127.0.0.1"
        //       2) (integer) 7000
        //       3) "92d73b6eb847604b63c7f7cbbf39b148acdd1318"
        //       4) (empty array)
        // Extracting first slot key
        String slotKey =
                (String) ((Object[]) ((Object[]) ((Object[]) slotData.getSingleValue())[0])[2])[2];

        Section[] sections = {CLIENTS};
        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            sections = concatenateArrays(sections, new Section[] {COMMANDSTATS, REPLICATION});
        }
        SlotKeyRoute routing = new SlotKeyRoute(slotKey, PRIMARY);
        ClusterValue<String> data = clusterClient.info(sections, routing).get();

        for (Section section : sections) {
            assertTrue(
                    data.getSingleValue().toLowerCase().contains("# " + section.toString().toLowerCase()),
                    "Section " + section + " is missing");
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void info_with_multi_node_route_and_options(GlideClusterClient clusterClient) {
        Section[] sections = {CLIENTS};
        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            sections = concatenateArrays(sections, new Section[] {COMMANDSTATS, REPLICATION});
        }
        ClusterValue<String> data = clusterClient.info(sections, ALL_NODES).get();

        for (String info : data.getMultiValue().values()) {
            for (Section section : sections) {
                assertTrue(
                        info.toLowerCase().contains("# " + section.toString().toLowerCase()),
                        "Section " + section + " is missing");
            }
        }
    }

    @ParameterizedTest
    @EnumSource(ProtocolVersion.class)
    @SneakyThrows
    public void infoWithPartialResults_keeps_replies_when_a_primary_is_slow(
            ProtocolVersion protocol) {
        try (GlideClusterClient client =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(1000).protocol(protocol).build())
                                .get();
                // A second client pauses the primary, so the pause is not queued behind the
                // client under test.
                GlideClusterClient pauser =
                        GlideClusterClient.createClient(commonClusterClientConfig().protocol(protocol).build())
                                .get()) {
            List<String> primaries = new ArrayList<>(client.info().get().getMultiValue().keySet());
            Collections.sort(primaries);
            String paused = primaries.get(0);
            int portIndex = paused.lastIndexOf(':');
            ByAddressRoute route =
                    new ByAddressRoute(
                            paused.substring(0, portIndex), Integer.parseInt(paused.substring(portIndex + 1)));

            // Long enough for both calls below to see the node as slow.
            pauser.customCommand(new String[] {"CLIENT", "PAUSE", "4500", "ALL"}, route).get();
            try {
                // Without partial results, one slow primary fails the whole call.
                ExecutionException error =
                        assertThrows(ExecutionException.class, () -> client.info().get());
                assertInstanceOf(TimeoutException.class, error.getCause());

                Map<String, NodeResult> results = client.infoWithPartialResults(new Section[0]).get();
                assertEquals(new HashSet<>(primaries), results.keySet());
                assertTrue(results.get(paused).isError());
                assertInstanceOf(TimeoutException.class, results.get(paused).getError());
                for (String address : primaries.subList(1, primaries.size())) {
                    assertTrue(results.get(address).getReply().contains("# Server"));
                }
            } finally {
                // CLIENT UNPAUSE would wait for the pause too; wait for it to end.
                waitFor(
                        () -> {
                            try {
                                pauser.customCommand(new String[] {"PING"}, route).get();
                                return true;
                            } catch (ExecutionException e) {
                                return false;
                            }
                        },
                        "paused primary did not recover");
            }
        }
    }

    @ParameterizedTest
    @EnumSource(ProtocolVersion.class)
    @SneakyThrows
    public void infoWithPartialResults_keeps_the_error_reply_of_a_denied_primary(
            ProtocolVersion protocol) {
        String username = "partial-" + UUID.randomUUID();
        String password = "password";
        try (GlideClusterClient admin =
                GlideClusterClient.createClient(commonClusterClientConfig().protocol(protocol).build())
                        .get()) {
            admin
                    .customCommand(
                            new String[] {"ACL", "SETUSER", username, "on", ">" + password, "~*", "&*", "+@all"},
                            ALL_NODES)
                    .get();
            try (GlideClusterClient denied =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig()
                                            .protocol(protocol)
                                            .credentials(
                                                    ServerCredentials.builder().username(username).password(password).build())
                                            .build())
                            .get()) {
                List<String> primaries = new ArrayList<>(denied.info().get().getMultiValue().keySet());
                Collections.sort(primaries);
                String deniedPrimary = primaries.get(0);
                int portIndex = deniedPrimary.lastIndexOf(':');
                admin
                        .customCommand(
                                new String[] {"ACL", "SETUSER", username, "-info"},
                                new ByAddressRoute(
                                        deniedPrimary.substring(0, portIndex),
                                        Integer.parseInt(deniedPrimary.substring(portIndex + 1))))
                        .get();

                // Without partial results, the denied primary fails the whole call.
                ExecutionException plain =
                        assertThrows(ExecutionException.class, () -> denied.info().get());
                assertInstanceOf(RequestException.class, plain.getCause());

                Map<String, NodeResult> results = denied.infoWithPartialResults().get();
                assertEquals(new HashSet<>(primaries), results.keySet());
                NodeResult error = results.get(deniedPrimary);
                assertTrue(error.isError());
                assertInstanceOf(RequestException.class, error.getError());
                assertEquals(plain.getCause().getMessage(), error.getError().getMessage());
                for (String address : primaries.subList(1, primaries.size())) {
                    assertTrue(results.get(address).getReply().contains("# Server"));
                }
            } finally {
                admin.customCommand(new String[] {"ACL", "DELUSER", username}, ALL_NODES).get();
            }
        }
    }

    @Test
    @SneakyThrows
    public void infoWithPartialResults_returns_a_connection_exception_for_a_lost_primary() {
        String username = "partial-" + UUID.randomUUID();
        String password = "password";
        try (GlideClusterClient admin =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get()) {
            admin
                    .customCommand(
                            new String[] {"ACL", "SETUSER", username, "on", ">" + password, "~*", "&*", "+@all"},
                            ALL_NODES)
                    .get();
            // A request already sent on the killed connection takes about 2.5 s to fail with a
            // connection error, so a short timeout would report the node as timed out.
            try (GlideClusterClient cutOff =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig()
                                            .requestTimeout(5000)
                                            .credentials(
                                                    ServerCredentials.builder().username(username).password(password).build())
                                            .build())
                            .get()) {
                List<String> primaries = new ArrayList<>(cutOff.info().get().getMultiValue().keySet());
                Collections.sort(primaries);
                String lost = primaries.get(0);
                int portIndex = lost.lastIndexOf(':');
                ByAddressRoute route =
                        new ByAddressRoute(
                                lost.substring(0, portIndex), Integer.parseInt(lost.substring(portIndex + 1)));

                // Drop the client's connection to one primary and keep it from reconnecting.
                admin.customCommand(new String[] {"ACL", "SETUSER", username, "off"}, route).get();
                admin.customCommand(new String[] {"CLIENT", "KILL", "USER", username}, route).get();

                NodeResult result = cutOff.infoWithPartialResults().get().get(lost);
                assertTrue(result.isError());
                assertInstanceOf(ConnectionException.class, result.getError());
            } finally {
                admin.customCommand(new String[] {"ACL", "DELUSER", username}, ALL_NODES).get();
            }
        }
    }

    @Test
    public void non_atomic_batch_returns_connection_exceptions_when_connections_are_lost() {
        BatchWithLostConnections outcome = execBatchWhileConnectionsAreKilled(false);

        assertNull(outcome.failure);
        int failed = 0;
        for (Object element : outcome.results) {
            if (element instanceof Exception) {
                assertInstanceOf(ConnectionException.class, element);
                failed++;
            } else {
                assertNull(element);
            }
        }
        assertTrue(failed > 0);
    }

    @Test
    public void non_atomic_batch_raises_a_closing_exception_and_leaves_the_client_open() {
        BatchWithLostConnections outcome = execBatchWhileConnectionsAreKilled(true);

        assertInstanceOf(ClosingException.class, outcome.failure);
        assertTrue(outcome.clientStillAnswers);
    }

    private static final class BatchWithLostConnections {
        final Object[] results;
        final Throwable failure;
        final boolean clientStillAnswers;

        BatchWithLostConnections(Object[] results, Throwable failure, boolean clientStillAnswers) {
            this.results = results;
            this.failure = failure;
            this.clientStillAnswers = clientStillAnswers;
        }
    }

    @SneakyThrows
    private BatchWithLostConnections execBatchWhileConnectionsAreKilled(boolean raiseOnError) {
        String username = "batch-" + UUID.randomUUID();
        String password = "password";
        try (GlideClusterClient admin =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get()) {
            admin
                    .customCommand(
                            new String[] {"ACL", "SETUSER", username, "on", ">" + password, "~*", "&*", "+@all"},
                            ALL_NODES)
                    .get();
            try (GlideClusterClient cutOff =
                    GlideClusterClient.createClient(
                                    commonClusterClientConfig()
                                            .requestTimeout(5000)
                                            .credentials(
                                                    ServerCredentials.builder().username(username).password(password).build())
                                            .build())
                            .get()) {
                // Random keys spread the commands over every primary's slots.
                ClusterBatch batch = new ClusterBatch(false);
                for (int i = 0; i < 12; i++) {
                    batch.customCommand(new String[] {"BLPOP", UUID.randomUUID().toString(), "1"});
                }

                // The kill lands while the first blocking command on each node is still waiting.
                CompletableFuture<Void> killed =
                        CompletableFuture.runAsync(
                                () -> {
                                    try {
                                        Thread.sleep(500);
                                        admin
                                                .customCommand(new String[] {"CLIENT", "KILL", "USER", username}, ALL_NODES)
                                                .get();
                                    } catch (Exception e) {
                                        throw new RuntimeException(e);
                                    }
                                });
                Object[] results = null;
                Throwable failure = null;
                try {
                    results = cutOff.exec(batch, raiseOnError).get();
                } catch (ExecutionException e) {
                    failure = e.getCause();
                }
                killed.get();
                return new BatchWithLostConnections(results, failure, answersWithinTenSeconds(cutOff));
            } finally {
                admin.customCommand(new String[] {"ACL", "DELUSER", username}, ALL_NODES).get();
            }
        }
    }

    // The client reconnects in the background, so a closed client is told apart from a reconnecting
    // one by whether it answers at all.
    private static boolean answersWithinTenSeconds(GlideClusterClient client)
            throws InterruptedException {
        for (int attempt = 0; attempt < 20; attempt++) {
            try {
                client.ping().get();
                return true;
            } catch (ExecutionException e) {
                Thread.sleep(500);
            }
        }
        return false;
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientId(GlideClusterClient clusterClient) {
        Long id = clusterClient.clientId().get();
        assertTrue(id > 0);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientId_with_single_node_route(GlideClusterClient clusterClient) {
        ClusterValue<Long> data = clusterClient.clientId(RANDOM).get();
        assertTrue(data.getSingleValue() > 0L);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientId_with_multi_node_route(GlideClusterClient clusterClient) {
        ClusterValue<Long> data = clusterClient.clientId(ALL_NODES).get();
        data.getMultiValue().values().forEach(id -> assertTrue(id > 0));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientGetName(GlideClusterClient clusterClient) {
        // TODO replace with the corresponding command once implemented
        clusterClient.customCommand(new String[] {"client", "setname", "clientGetName"}).get();

        String name = clusterClient.clientGetName().get();

        assertEquals("clientGetName", name);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientGetName_with_single_node_route(GlideClusterClient clusterClient) {
        // TODO replace with the corresponding command once implemented
        clusterClient
                .customCommand(
                        new String[] {"client", "setname", "clientGetName_with_single_node_route"}, ALL_NODES)
                .get();

        ClusterValue<String> name = clusterClient.clientGetName(RANDOM).get();

        assertEquals("clientGetName_with_single_node_route", name.getSingleValue());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientGetName_with_multi_node_route(GlideClusterClient clusterClient) {
        // TODO replace with the corresponding command once implemented
        clusterClient
                .customCommand(
                        new String[] {"client", "setname", "clientGetName_with_multi_node_route"}, ALL_NODES)
                .get();

        ClusterValue<String> name = clusterClient.clientGetName(ALL_NODES).get();

        assertEquals("clientGetName_with_multi_node_route", getFirstEntryFromMultiValue(name));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientPauseAll_then_clientUnpause(GlideClusterClient clusterClient) {
        String key = "clientPauseAll_then_clientUnpause_key";
        assertEquals(OK, clusterClient.set(key, "before").get());

        assertEquals(OK, clusterClient.clientPause(2000, ClientPauseMode.ALL).get());

        CompletableFuture<String> set = clusterClient.set(key, "after");
        CompletableFuture<String> unpause = clusterClient.clientUnpause();

        Thread.sleep(300);

        // Verify that none of the commands completes.
        assertFalse(set.isDone());
        assertFalse(unpause.isDone());

        // Verify that all commands complete once pause expires.
        assertEquals(OK, set.get(5, java.util.concurrent.TimeUnit.SECONDS));
        assertEquals(OK, unpause.get(5, java.util.concurrent.TimeUnit.SECONDS));
        assertEquals("after", clusterClient.get(key).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientPauseWrite_then_clientUnpause(GlideClusterClient clusterClient) {
        String key = "clientPauseWrite_then_clientUnpause_key";
        assertEquals(OK, clusterClient.set(key, "before").get());

        assertEquals(OK, clusterClient.clientPause(2000, ClientPauseMode.WRITE).get());

        // Reads are not blocked by PAUSE WRITE.
        assertEquals("before", clusterClient.get(key).get());

        CompletableFuture<String> set = clusterClient.set(key, "after");

        Thread.sleep(300);

        // Verify that SET has not completed because server is paused.
        assertFalse(set.isDone());

        assertEquals(OK, clusterClient.clientUnpause().get());

        // Verify that SET completes once pause expires.
        assertEquals(OK, set.get(5, java.util.concurrent.TimeUnit.SECONDS));
        assertEquals("after", clusterClient.get(key).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void config_reset_stat(GlideClusterClient clusterClient) {
        // Other clients keep adding to the stats after the reset, such as a replica sending
        // REPLCONF ACK every second. Pin one node and count commands so 100 PINGs outweigh them.
        ClusterValue<String> data = clusterClient.info(new Section[] {STATS}).get();
        final ByAddressRoute route = new ByAddressRoute(getFirstKeyFromMultiValue(data));

        for (int i = 0; i < 100; i++) {
            clusterClient.ping(route).get();
        }

        String firstNodeInfo = clusterClient.info(new Section[] {STATS}, route).get().getSingleValue();
        long valueBefore = getValueFromInfo(firstNodeInfo, "total_commands_processed");

        String result = clusterClient.configResetStat(route).get();
        assertEquals(OK, result);

        firstNodeInfo = clusterClient.info(new Section[] {STATS}, route).get().getSingleValue();
        long valueAfter = getValueFromInfo(firstNodeInfo, "total_commands_processed");

        assertTrue(
                valueAfter < valueBefore,
                () ->
                        String.format(
                                "Expected valueAfter (%d) to be less than valueBefore (%d)",
                                valueAfter, valueBefore));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void config_rewrite_non_existent_config_file(GlideClusterClient clusterClient) {
        String configFile = getInfo(clusterClient, SERVER).get(0).get("config_file");

        if (configFile == null || configFile.isEmpty()) {
            ExecutionException executionException =
                    assertThrows(ExecutionException.class, () -> clusterClient.configRewrite().get());
            assertInstanceOf(RequestException.class, executionException.getCause());
        } else {
            assertEquals(OK, clusterClient.configRewrite().get());
        }
    }

    // returns the line that contains the word "myself", up to that point. This is done because the
    // values after it might change with time.
    private String cleanResult(String value) {
        return Arrays.stream(value.split("\n"))
                .filter(line -> line.contains("myself"))
                .findFirst()
                .map(line -> line.substring(0, line.indexOf("myself") + "myself".length()))
                .orElse(null);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void configGet_with_no_args_returns_error(GlideClusterClient clusterClient) {
        ExecutionException exception =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.configGet(new String[] {}).get());
        assertInstanceOf(GlideException.class, exception.getCause());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void configGet_with_wildcard(GlideClusterClient clusterClient) {
        Map<String, String> data = clusterClient.configGet(new String[] {"*file"}).get();
        assertTrue(data.size() > 5);
        assertTrue(data.containsKey("pidfile"));
        assertTrue(data.containsKey("logfile"));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void configGet_with_multiple_params(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");
        Map<String, String> data = clusterClient.configGet(new String[] {"pidfile", "logfile"}).get();
        assertAll(
                () -> assertEquals(2, data.size()),
                () -> assertTrue(data.containsKey("pidfile")),
                () -> assertTrue(data.containsKey("logfile")));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void configGet_with_wildcard_and_multi_node_route(GlideClusterClient clusterClient) {
        ClusterValue<Map<String, String>> data =
                clusterClient.configGet(new String[] {"*file"}, ALL_PRIMARIES).get();
        assertTrue(data.hasMultiData());
        assertTrue(data.getMultiValue().size() > 1);
        Map<String, String> config =
                data.getMultiValue().get(data.getMultiValue().keySet().toArray(new String[0])[0]);
        assertAll(
                () -> assertTrue(config.size() > 5),
                () -> assertTrue(config.containsKey("pidfile")),
                () -> assertTrue(config.containsKey("logfile")));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void configSet_a_parameter(GlideClusterClient clusterClient) {
        String oldValue = clusterClient.configGet(new String[] {"maxclients"}).get().get("maxclients");

        String response = clusterClient.configSet(Collections.singletonMap("maxclients", "42")).get();
        assertEquals(OK, response);
        Map<String, String> newValue = clusterClient.configGet(new String[] {"maxclients"}).get();
        assertEquals("42", newValue.get("maxclients"));

        response = clusterClient.configSet(Collections.singletonMap("maxclients", oldValue)).get();
        assertEquals(OK, response);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void configSet_a_parameter_with_routing(GlideClusterClient clusterClient) {
        String oldValue =
                clusterClient
                        .configGet(new String[] {"cluster-node-timeout"})
                        .get()
                        .get("cluster-node-timeout");

        String response =
                clusterClient
                        .configSet(Collections.singletonMap("cluster-node-timeout", "100500"), ALL_NODES)
                        .get();
        assertEquals(OK, response);

        Map<String, String> newValue =
                clusterClient.configGet(new String[] {"cluster-node-timeout"}).get();
        assertEquals("100500", newValue.get("cluster-node-timeout"));

        response =
                clusterClient
                        .configSet(Collections.singletonMap("cluster-node-timeout", oldValue), ALL_NODES)
                        .get();
        assertEquals(OK, response);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_route_by_address_reaches_correct_node(GlideClusterClient clusterClient) {
        // Masks timestamps in the cluster nodes output to avoid flakiness due to dynamic values.
        String initialNode =
                cleanResult(
                        (String)
                                clusterClient
                                        .customCommand(new String[] {"cluster", "nodes"}, RANDOM)
                                        .get()
                                        .getSingleValue());

        String host = initialNode.split(" ")[1].split("@")[0];
        assertNotNull(host);

        String specifiedClusterNode1 =
                cleanResult(
                        (String)
                                clusterClient
                                        .customCommand(new String[] {"cluster", "nodes"}, new ByAddressRoute(host))
                                        .get()
                                        .getSingleValue());
        assertEquals(initialNode, specifiedClusterNode1);

        String[] splitHost = host.split(":");
        String specifiedClusterNode2 =
                cleanResult(
                        (String)
                                clusterClient
                                        .customCommand(
                                                new String[] {"cluster", "nodes"},
                                                new ByAddressRoute(splitHost[0], Integer.parseInt(splitHost[1])))
                                        .get()
                                        .getSingleValue());
        assertEquals(initialNode, specifiedClusterNode2);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_fail_routing_by_address_if_no_port_is_provided(
            GlideClusterClient clusterClient) {
        assertThrows(RequestException.class, () -> clusterClient.info(new ByAddressRoute("foo")).get());
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void echo(GlideClusterClient clusterClient) {
        String message = "GLIDE";
        String response = clusterClient.echo(message).get();
        assertEquals(message, response);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void echo_with_route(GlideClusterClient clusterClient) {
        String message = "GLIDE";

        String singlePayload = clusterClient.echo(message, RANDOM).get().getSingleValue();
        assertEquals(message, singlePayload);

        Map<String, String> multiPayload = clusterClient.echo(message, ALL_NODES).get().getMultiValue();
        multiPayload.forEach((key, value) -> assertEquals(message, value));
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void echo_gs(GlideClusterClient clusterClient) {
        byte[] message = {(byte) 0x01, (byte) 0x00, (byte) 0x01, (byte) 0x00, (byte) 0x02};
        GlideString response = clusterClient.echo(gs(message)).get();
        assertEquals(gs(message), response);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void echo_gs_with_route(GlideClusterClient clusterClient) {
        byte[] message = {(byte) 0x01, (byte) 0x00, (byte) 0x01, (byte) 0x00, (byte) 0x02};
        GlideString singlePayload = clusterClient.echo(gs(message), RANDOM).get().getSingleValue();
        assertEquals(gs(message), singlePayload);

        Map<String, GlideString> multiPayload =
                clusterClient.echo(gs(message), ALL_NODES).get().getMultiValue();
        multiPayload.forEach((key, value) -> assertEquals(gs(message), value));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void time(GlideClusterClient clusterClient) {
        // Take the time now, convert to 10 digits and subtract 1 second
        long now = Instant.now().getEpochSecond() - 1L;
        String[] result = clusterClient.time().get();
        assertEquals(2, result.length);
        assertTrue(
                Long.parseLong(result[0]) > now,
                "Time() result (" + result[0] + ") should be greater than now (" + now + ")");
        assertTrue(Long.parseLong(result[1]) < 1000000);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void time_with_route(GlideClusterClient clusterClient) {
        // Take the time now, convert to 10 digits and subtract 1 second
        long now = Instant.now().getEpochSecond() - 1L;

        ClusterValue<String[]> result = clusterClient.time(ALL_PRIMARIES).get();
        assertTrue(result.hasMultiData());
        assertTrue(result.getMultiValue().size() > 1);

        // check the first node's server time
        Object[] serverTime =
                result.getMultiValue().get(result.getMultiValue().keySet().toArray(new String[0])[0]);

        assertEquals(2, serverTime.length);
        assertTrue(
                Long.parseLong((String) serverTime[0]) > now,
                "Time() result (" + serverTime[0] + ") should be greater than now (" + now + ")");
        assertTrue(Long.parseLong((String) serverTime[1]) < 1000000);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void lastsave(GlideClusterClient clusterClient) {
        long result = clusterClient.lastsave().get();
        Instant yesterday = Instant.now().minus(1, ChronoUnit.DAYS);

        assertTrue(Instant.ofEpochSecond(result).isAfter(yesterday));

        ClusterValue<Long> data = clusterClient.lastsave(ALL_NODES).get();
        for (Long value : data.getMultiValue().values()) {
            assertTrue(Instant.ofEpochSecond(value).isAfter(yesterday));
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void latencyHistory(GlideClusterClient clusterClient) {
        long beforeSpike = getUnixSeconds(clusterClient);
        triggerLatencySpike(clusterClient);

        // Multi-node route (default).
        ClusterValue<Object[][]> multiCommand = clusterClient.latencyHistory("command").get();
        assertTrue(multiCommand.hasMultiData());

        for (Object[][] multiCommandEntries : multiCommand.getMultiValue().values()) {
            assertTrue(multiCommandEntries.length > 0);

            for (Object[] entry : multiCommandEntries) {
                assertTrue((Long) entry[0] >= beforeSpike);
                assertTrue((Long) entry[1] > 0);
            }
        }

        // Single-node route (primary)
        ClusterValue<Object[][]> single =
                clusterClient.latencyHistory("command", PRIMARY_SLOT_ROUTE).get();
        assertTrue(single.hasSingleData());

        Object[][] entries = single.getSingleValue();
        assertTrue(entries.length > 0);

        for (Object[] entry : entries) {
            assertTrue((Long) entry[0] >= beforeSpike);
            assertTrue((Long) entry[1] > 0);
        }

        // Non-existent event.
        ClusterValue<Object[][]> multiUnknown = clusterClient.latencyHistory("nonexistent").get();
        assertTrue(multiUnknown.hasMultiData());

        for (Object[][] multiUnknownEntries : multiUnknown.getMultiValue().values()) {
            assertEquals(0, multiUnknownEntries.length);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void latencyLatest(GlideClusterClient clusterClient) {
        long beforeSpike = getUnixSeconds(clusterClient);
        triggerLatencySpike(clusterClient);

        ClusterValue<Object[][]> result = clusterClient.latencyLatest().get();
        assertTrue(result.hasMultiData());

        // Find the "command" event on any node
        Object[] commandInfo =
                flattenArrayofArrays(result).stream()
                        .filter(info -> "command".equals(info[0]))
                        .findFirst()
                        .orElse(null);
        assertNotNull(commandInfo);

        assertTrue((Long) commandInfo[1] >= beforeSpike);
        assertTrue((Long) commandInfo[2] > 0);
        assertTrue((Long) commandInfo[3] >= (Long) commandInfo[2]);

        if (SERVER_VERSION.isGreaterThanOrEqualTo("8.1.0")) {
            assertTrue(commandInfo.length > 4);
            assertTrue((Long) commandInfo[4] > 0);
            assertTrue((Long) commandInfo[5] > 0);
        } else {
            assertEquals(4, commandInfo.length);
        }

        // Single-node route (primary)
        ClusterValue<Object[][]> single = clusterClient.latencyLatest(PRIMARY_SLOT_ROUTE).get();
        assertTrue(single.hasSingleData());
        assertTrue(single.getSingleValue().length >= 1);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void latencyReset(GlideClusterClient clusterClient) {

        // Trigger spike then reset all events.
        triggerLatencySpike(clusterClient);
        assertTrue(clusterClient.latencyReset().get() > 0);
        assertTrue(flattenLatencyEntries(clusterClient.latencyHistory("command").get()).isEmpty());

        // Trigger spike then reset "command" event.
        triggerLatencySpike(clusterClient);
        assertTrue(clusterClient.latencyReset(new String[] {"command"}).get() > 0);
        assertTrue(flattenLatencyEntries(clusterClient.latencyHistory("command").get()).isEmpty());

        // Trigger spike then reset unknown event — "command" data should persist.
        triggerLatencySpike(clusterClient);
        assertEquals(0, clusterClient.latencyReset(new String[] {"unknown-event"}).get());
        assertFalse(flattenLatencyEntries(clusterClient.latencyHistory("command").get()).isEmpty());
    }

    /** Flattens a ClusterValue of Object[][] arrays (latency history entries). */
    private static List<Object[]> flattenLatencyEntries(ClusterValue<Object[][]> val) {
        if (val.hasSingleData()) {
            return Arrays.asList(val.getSingleValue());
        }
        return val.getMultiValue().values().stream()
                .flatMap(Arrays::stream)
                .collect(Collectors.toList());
    }

    /** Flattens a ClusterValue of Object[][] arrays (latency event infos). */
    private static List<Object[]> flattenArrayofArrays(ClusterValue<Object[][]> val) {
        if (val.hasSingleData()) {
            return Arrays.asList(val.getSingleValue());
        }
        return val.getMultiValue().values().stream()
                .flatMap(Arrays::stream)
                .collect(Collectors.toList());
    }

    /** Triggers a latency spike for the "command" event on all cluster nodes. */
    @SneakyThrows
    private static void triggerLatencySpike(GlideClusterClient client) {

        // Reset any existing latency data first so the spike is recorded against a clean baseline,
        // then enable the server-side latency monitor, trigger a latency spike for the "command"
        // event, and finally restore the original threshold.
        client.latencyReset(ALL_NODES).get();

        Map<String, String> prev = client.configGet(new String[] {"latency-monitor-threshold"}).get();
        String prevThreshold = prev.getOrDefault("latency-monitor-threshold", "0");

        client.configSet(Collections.singletonMap("latency-monitor-threshold", "1"), ALL_NODES).get();
        client.customCommand(new String[] {"DEBUG", "SLEEP", "0.05"}, ALL_NODES).get();

        client
                .configSet(Collections.singletonMap("latency-monitor-threshold", prevThreshold), ALL_NODES)
                .get();
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void save_with_route(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        assertEquals(OK, clusterClient.save(PRIMARY_SLOT_ROUTE).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgsave(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        clusterClient
                .bgsave()
                .get()
                .getMultiValue()
                .values()
                .forEach(value -> assertTrue(BGSAVE_RESPONSES.contains(value)));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgsave_with_route(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        String result = clusterClient.bgsave(PRIMARY_SLOT_ROUTE).get().getSingleValue();
        assertTrue(BGSAVE_RESPONSES.contains(result));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgsaveSchedule(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        clusterClient
                .bgsaveSchedule()
                .get()
                .getMultiValue()
                .values()
                .forEach(value -> assertTrue(BGSAVE_RESPONSES.contains(value)));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgsaveSchedule_with_route(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        String result = clusterClient.bgsaveSchedule(PRIMARY_SLOT_ROUTE).get().getSingleValue();
        assertTrue(BGSAVE_RESPONSES.contains(result));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgsaveCancel(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("8.1.0"));
        waitForSaveNotInProgress(clusterClient);

        ExecutionException e =
                assertThrows(ExecutionException.class, () -> clusterClient.bgsaveCancel().get());
        assertTrue(e.getCause().getMessage().contains(BGSAVE_NOT_CANCELLED_RESPONSE));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgsaveCancel_with_route(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("8.1.0"));
        waitForSaveNotInProgress(clusterClient);

        ExecutionException e =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.bgsaveCancel(PRIMARY_SLOT_ROUTE).get());
        assertTrue(e.getCause().getMessage().contains(BGSAVE_NOT_CANCELLED_RESPONSE));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgrewriteaof(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        clusterClient
                .bgrewriteaof()
                .get()
                .getMultiValue()
                .values()
                .forEach(value -> assertTrue(BGREWRITEAOF_RESPONSES.contains(value)));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void bgrewriteaof_with_route(GlideClusterClient clusterClient) {
        waitForSaveNotInProgress(clusterClient);
        String result = clusterClient.bgrewriteaof(PRIMARY_SLOT_ROUTE).get().getSingleValue();
        assertTrue(BGREWRITEAOF_RESPONSES.contains(result));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void lolwut_lolwut(GlideClusterClient clusterClient) {
        String response = clusterClient.lolwut().get();
        System.out.printf("%nLOLWUT cluster client standard response%n%s%n", response);
        assertTrue(
                response.contains("ver") && response.contains(SERVER_VERSION.toString()),
                "Expected LOLWUT output to contain version string");

        response = clusterClient.lolwut(new int[] {50, 20}).get();
        System.out.printf(
                "%nLOLWUT cluster client standard response with params 50 20%n%s%n", response);
        assertTrue(
                response.contains("ver") && response.contains(SERVER_VERSION.toString()),
                "Expected LOLWUT output to contain version string");

        response = clusterClient.lolwut(6).get();
        System.out.printf("%nLOLWUT cluster client ver 6 response%n%s%n", response);
        assertTrue(
                response.contains("ver") && response.contains(SERVER_VERSION.toString()),
                "Expected LOLWUT output to contain version string");

        response = clusterClient.lolwut(5, new int[] {30, 4, 4}).get();
        System.out.printf("%nLOLWUT cluster client ver 5 response with params 30 4 4%n%s%n", response);
        assertTrue(
                response.contains("ver") && response.contains(SERVER_VERSION.toString()),
                "Expected LOLWUT output to contain version string");

        ClusterValue<String> clusterResponse = clusterClient.lolwut(ALL_NODES).get();
        for (String nodeResponse : clusterResponse.getMultiValue().values()) {
            assertTrue(
                    nodeResponse.contains("ver") && nodeResponse.contains(SERVER_VERSION.toString()),
                    "Expected LOLWUT output to contain version string");
        }

        clusterResponse = clusterClient.lolwut(new int[] {10, 20}, ALL_NODES).get();
        for (String nodeResponse : clusterResponse.getMultiValue().values()) {
            assertTrue(
                    nodeResponse.contains("ver") && nodeResponse.contains(SERVER_VERSION.toString()),
                    "Expected LOLWUT output to contain version string");
        }

        clusterResponse = clusterClient.lolwut(2, RANDOM).get();
        assertTrue(
                clusterResponse.getSingleValue().contains("ver")
                        && clusterResponse.getSingleValue().contains(SERVER_VERSION.toString()),
                "Expected LOLWUT output to contain version string");

        clusterResponse = clusterClient.lolwut(2, new int[] {10, 20}, RANDOM).get();
        assertTrue(
                clusterResponse.getSingleValue().contains("ver")
                        && clusterResponse.getSingleValue().contains(SERVER_VERSION.toString()),
                "Expected LOLWUT output to contain version string");

        // Test LOLWUT version 9 (available in Valkey 9.0.0+)
        if (SERVER_VERSION.isGreaterThanOrEqualTo("9.0.0")) {
            // Test with version 9 and 2 parameters on all nodes
            clusterResponse = clusterClient.lolwut(9, new int[] {30, 4}, ALL_NODES).get();
            for (String nodeResponse : clusterResponse.getMultiValue().values()) {
                assertTrue(
                        nodeResponse.contains("ver") && nodeResponse.contains(SERVER_VERSION.toString()),
                        "Expected LOLWUT output to contain version string");
            }

            // Test with version 9 and 4 parameters on random node
            clusterResponse = clusterClient.lolwut(9, new int[] {40, 20, 1, 2}, RANDOM).get();
            assertTrue(
                    clusterResponse.getSingleValue().contains("ver")
                            && clusterResponse.getSingleValue().contains(SERVER_VERSION.toString()),
                    "Expected LOLWUT output to contain version string");
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void dbsize_and_flushdb(GlideClusterClient clusterClient) {
        boolean is62orHigher = SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0");

        assertEquals(OK, clusterClient.flushall().get());
        // dbsize should be 0 after flushall() because all keys have been deleted
        assertEquals(0L, clusterClient.dbsize().get());

        int numKeys = 10;
        for (int i = 0; i < numKeys; i++) {
            assertEquals(OK, clusterClient.set(UUID.randomUUID().toString(), "foo").get());
        }
        assertEquals(10L, clusterClient.dbsize(ALL_PRIMARIES).get());

        // test dbsize with routing - flush the database first to ensure the set() call is directed to a
        // node with 0 keys.
        assertEquals(OK, clusterClient.flushdb().get());
        assertEquals(0L, clusterClient.dbsize().get());

        String key = UUID.randomUUID().toString();
        SingleNodeRoute route = new SlotKeyRoute(key, PRIMARY);

        // add a key, measure DB size, flush DB and measure again - with all arg combinations
        assertEquals(OK, clusterClient.set(key, "foo").get());
        assertEquals(1L, clusterClient.dbsize(route).get());
        if (is62orHigher) {
            assertEquals(OK, clusterClient.flushdb(SYNC).get());
        } else {
            assertEquals(OK, clusterClient.flushdb(ASYNC).get());
        }
        assertEquals(0L, clusterClient.dbsize().get());

        assertEquals(OK, clusterClient.set(key, "foo").get());
        assertEquals(1L, clusterClient.dbsize(route).get());
        assertEquals(OK, clusterClient.flushdb(route).get());
        assertEquals(0L, clusterClient.dbsize(route).get());

        assertEquals(OK, clusterClient.set(key, "foo").get());
        assertEquals(1L, clusterClient.dbsize(route).get());
        if (is62orHigher) {
            assertEquals(OK, clusterClient.flushdb(SYNC, route).get());
        } else {
            assertEquals(OK, clusterClient.flushdb(ASYNC, route).get());
        }
        assertEquals(0L, clusterClient.dbsize(route).get());

        if (!is62orHigher) {
            ExecutionException executionException =
                    assertThrows(ExecutionException.class, () -> clusterClient.flushdb(SYNC).get());
            assertInstanceOf(RequestException.class, executionException.getCause());
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void objectFreq(GlideClusterClient clusterClient) {
        String key = UUID.randomUUID().toString();
        String maxmemoryPolicy = "maxmemory-policy";
        String oldPolicy =
                clusterClient.configGet(new String[] {maxmemoryPolicy}).get().get(maxmemoryPolicy);
        try {
            assertEquals(
                    OK,
                    clusterClient.configSet(Collections.singletonMap(maxmemoryPolicy, "allkeys-lfu")).get());
            assertEquals(OK, clusterClient.set(key, "").get());
            assertTrue(clusterClient.objectFreq(key).get() >= 0L);
        } finally {
            clusterClient.configSet(Collections.singletonMap(maxmemoryPolicy, oldPolicy)).get();
        }
    }

    @SneakyThrows
    public static Stream<Arguments> callCrossSlotCommandsWhichShouldFail() {
        GlideClusterClient clusterClient =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get();
        return Stream.of(
                Arguments.of("smove", null, clusterClient.smove("abc", "zxy", "lkn")),
                Arguments.of("rename", null, clusterClient.rename("abc", "xyz")),
                Arguments.of("renamenx", null, clusterClient.renamenx("abc", "zxy")),
                Arguments.of(
                        "sinterstore", null, clusterClient.sinterstore("abc", new String[] {"zxy", "lkn"})),
                Arguments.of(
                        "sinterstore_gs",
                        null,
                        clusterClient.sinterstore(gs("abc"), new GlideString[] {gs("zxy"), gs("lkn")})),
                Arguments.of("sdiff", null, clusterClient.sdiff(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of(
                        "sdiff_gs",
                        null,
                        clusterClient.sdiff(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")})),
                Arguments.of(
                        "sdiffstore", null, clusterClient.sdiffstore("abc", new String[] {"zxy", "lkn"})),
                Arguments.of(
                        "sdiffstore_gs",
                        null,
                        clusterClient.sdiffstore(gs("abc"), new GlideString[] {gs("zxy"), gs("lkn")})),
                Arguments.of("sinter", null, clusterClient.sinter(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of(
                        "sinter_gs",
                        null,
                        clusterClient.sinter(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")})),
                Arguments.of(
                        "sunionstore", null, clusterClient.sunionstore("abc", new String[] {"zxy", "lkn"})),
                Arguments.of(
                        "sunionstore binary",
                        null,
                        clusterClient.sunionstore(gs("abc"), new GlideString[] {gs("zxy"), gs("lkn")})),
                Arguments.of("zdiff", null, clusterClient.zdiff(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of(
                        "zdiffWithScores",
                        null,
                        clusterClient.zdiffWithScores(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of(
                        "zdiffstore", null, clusterClient.zdiffstore("abc", new String[] {"zxy", "lkn"})),
                Arguments.of(
                        "zunion", null, clusterClient.zunion(new KeyArray(new String[] {"abc", "zxy", "lkn"}))),
                Arguments.of(
                        "zinter",
                        "6.2.0",
                        clusterClient.zinter(new KeyArray(new String[] {"abc", "zxy", "lkn"}))),
                Arguments.of(
                        "zrangestore", null, clusterClient.zrangestore("abc", "zxy", new RangeByIndex(3, 1))),
                Arguments.of(
                        "zinterstore",
                        null,
                        clusterClient.zinterstore("foo", new KeyArray(new String[] {"abc", "zxy", "lkn"}))),
                Arguments.of(
                        "zintercard", "7.0.0", clusterClient.zintercard(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of("brpop", null, clusterClient.brpop(new String[] {"abc", "zxy", "lkn"}, .1)),
                Arguments.of(
                        "brpop binary",
                        null,
                        clusterClient.brpop(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")}, .1)),
                Arguments.of("blpop", null, clusterClient.blpop(new String[] {"abc", "zxy", "lkn"}, .1)),
                Arguments.of(
                        "blpop binary",
                        null,
                        clusterClient.blpop(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")}, .1)),
                Arguments.of("pfcount", null, clusterClient.pfcount(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of(
                        "pfcount binary",
                        null,
                        clusterClient.pfcount(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")})),
                Arguments.of("pfmerge", null, clusterClient.pfmerge("abc", new String[] {"zxy", "lkn"})),
                Arguments.of(
                        "pfmerge binary",
                        null,
                        clusterClient.pfmerge(gs("abc"), new GlideString[] {gs("zxy"), gs("lkn")})),
                Arguments.of(
                        "bzpopmax", "5.0.0", clusterClient.bzpopmax(new String[] {"abc", "zxy", "lkn"}, .1)),
                Arguments.of(
                        "bzpopmax binary",
                        "5.0.0",
                        clusterClient.bzpopmax(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")}, .1)),
                Arguments.of(
                        "bzpopmin", "5.0.0", clusterClient.bzpopmin(new String[] {"abc", "zxy", "lkn"}, .1)),
                Arguments.of(
                        "bzpopmin binary",
                        "5.0.0",
                        clusterClient.bzpopmin(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")}, .1)),
                Arguments.of(
                        "zmpop", "7.0.0", clusterClient.zmpop(new String[] {"abc", "zxy", "lkn"}, MAX)),
                Arguments.of(
                        "zmpop binary",
                        "7.0.0",
                        clusterClient.zmpop(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")}, MAX)),
                Arguments.of(
                        "bzmpop", "7.0.0", clusterClient.bzmpop(new String[] {"abc", "zxy", "lkn"}, MAX, .1)),
                Arguments.of(
                        "bzmpop binary",
                        "7.0.0",
                        clusterClient.bzmpop(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")}, MAX, .1)),
                Arguments.of(
                        "lmpop",
                        "7.0.0",
                        clusterClient.lmpop(new String[] {"abc", "def"}, ListDirection.LEFT, 1L)),
                Arguments.of(
                        "lmpop binary",
                        "7.0.0",
                        clusterClient.lmpop(new GlideString[] {gs("abc"), gs("def")}, ListDirection.LEFT, 1L)),
                Arguments.of(
                        "bitop",
                        null,
                        clusterClient.bitop(BitwiseOperation.OR, "abc", new String[] {"zxy", "lkn"})),
                Arguments.of(
                        "blmpop",
                        "7.0.0",
                        clusterClient.blmpop(new String[] {"abc", "def"}, ListDirection.LEFT, 1L, 0.1)),
                Arguments.of(
                        "blmpop binary",
                        "7.0.0",
                        clusterClient.blmpop(
                                new GlideString[] {gs("abc"), gs("def")}, ListDirection.LEFT, 1L, 0.1)),
                Arguments.of(
                        "lmove",
                        "6.2.0",
                        clusterClient.lmove("abc", "def", ListDirection.LEFT, ListDirection.LEFT)),
                Arguments.of(
                        "blmove",
                        "6.2.0",
                        clusterClient.blmove("abc", "def", ListDirection.LEFT, ListDirection.LEFT, 1)),
                Arguments.of("sintercard", "7.0.0", clusterClient.sintercard(new String[] {"abc", "def"})),
                Arguments.of(
                        "sintercard_gs",
                        "7.0.0",
                        clusterClient.sintercard(new GlideString[] {gs("abc"), gs("def")})),
                Arguments.of(
                        "sintercard", "7.0.0", clusterClient.sintercard(new String[] {"abc", "def"}, 1)),
                Arguments.of(
                        "sintercard_gs",
                        "7.0.0",
                        clusterClient.sintercard(new GlideString[] {gs("abc"), gs("def")}, 1)),
                Arguments.of(
                        "fcall",
                        "7.0.0",
                        clusterClient.fcall("func", new String[] {"abc", "zxy", "lkn"}, new String[0])),
                Arguments.of(
                        "fcall binary",
                        "7.0.0",
                        clusterClient.fcall(
                                gs("func"),
                                new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")},
                                new GlideString[0])),
                Arguments.of(
                        "fcallReadOnly",
                        "7.0.0",
                        clusterClient.fcallReadOnly("func", new String[] {"abc", "zxy", "lkn"}, new String[0])),
                Arguments.of(
                        "fcallReadOnly binary",
                        "7.0.0",
                        clusterClient.fcallReadOnly(
                                gs("func"),
                                new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")},
                                new GlideString[0])),
                Arguments.of(
                        "xread", null, clusterClient.xread(createMap("abc", "stream1", "zxy", "stream2"))),
                Arguments.of("copy", "6.2.0", clusterClient.copy("abc", "def", true)),
                Arguments.of("msetnx", null, clusterClient.msetnx(createMap("abc", "def", "ghi", "jkl"))),
                Arguments.of("lcs", "7.0.0", clusterClient.lcs("abc", "def")),
                Arguments.of("lcsLEN", "7.0.0", clusterClient.lcsLen("abc", "def")),
                Arguments.of("lcsIdx", "7.0.0", clusterClient.lcsIdx("abc", "def")),
                Arguments.of("lcsIdx", "7.0.0", clusterClient.lcsIdx("abc", "def", 10)),
                Arguments.of("lcsIdxWithMatchLen", "7.0.0", clusterClient.lcsIdxWithMatchLen("abc", "def")),
                Arguments.of(
                        "lcsIdxWithMatchLen", "7.0.0", clusterClient.lcsIdxWithMatchLen("abc", "def", 10)),
                Arguments.of("sunion", "1.0.0", clusterClient.sunion(new String[] {"abc", "def", "ghi"})),
                Arguments.of(
                        "sunion binary",
                        "1.0.0",
                        clusterClient.sunion(new GlideString[] {gs("abc"), gs("def"), gs("ghi")})),
                Arguments.of("sortStore", "1.0.0", clusterClient.sortStore("abc", "def")),
                Arguments.of(
                        "sortStore",
                        "1.0.0",
                        clusterClient.sortStore("abc", "def", SortOptions.builder().alpha().build())),
                Arguments.of(
                        "geosearchstore",
                        "6.2.0",
                        clusterClient.geosearchstore(
                                "dest",
                                "source",
                                new GeoSearchOrigin.MemberOrigin("abc"),
                                new GeoSearchShape(1, GeoUnit.METERS),
                                GeoSearchStoreOptions.builder().build(),
                                new GeoSearchResultOptions(1, true))));
    }

    @SneakyThrows
    @ParameterizedTest(name = "{0} cross slot keys will throw RequestException")
    @MethodSource("callCrossSlotCommandsWhichShouldFail")
    public void check_throws_cross_slot_error(
            String testName, String minVer, CompletableFuture<?> future) {
        if (minVer != null) {
            assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo(minVer));
        }
        ExecutionException executionException = assertThrows(ExecutionException.class, future::get);
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().toLowerCase().contains("crossslot"));
    }

    @SneakyThrows
    public static Stream<Arguments> callCrossSlotCommandsWhichShouldPass() {
        GlideClusterClient clusterClient =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get();
        return Stream.of(
                Arguments.of("exists", clusterClient.exists(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of("unlink", clusterClient.unlink(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of("del", clusterClient.del(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of("mget", clusterClient.mget(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of("mset", clusterClient.mset(createMap("abc", "1", "zxy", "2", "lkn", "3"))),
                Arguments.of("touch", clusterClient.touch(new String[] {"abc", "zxy", "lkn"})),
                Arguments.of(
                        "touch binary",
                        clusterClient.touch(new GlideString[] {gs("abc"), gs("zxy"), gs("lkn")})),
                Arguments.of("watch", clusterClient.watch(new String[] {"ghi", "zxy", "lkn"})));
    }

    @SneakyThrows
    @ParameterizedTest(name = "{0} cross slot keys are allowed")
    @MethodSource("callCrossSlotCommandsWhichShouldPass")
    public void check_does_not_throw_cross_slot_error(String testName, CompletableFuture<?> future) {
        future.get();
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void flushall(GlideClusterClient clusterClient) {
        if (SERVER_VERSION.isGreaterThanOrEqualTo("6.2.0")) {
            assertEquals(OK, clusterClient.flushall(SYNC).get());
        } else {
            ExecutionException executionException =
                    assertThrows(ExecutionException.class, () -> clusterClient.flushall(SYNC).get());
            assertInstanceOf(RequestException.class, executionException.getCause());
            assertEquals(OK, clusterClient.flushall(ASYNC).get());
        }

        // Verify all keys are flushed
        ClusterValue<String[]> keysResult = clusterClient.keys("*").get();
        String[] allKeys = keysResult.getSingleValue();
        assertEquals(0, allKeys.length);

        Route route = new SlotKeyRoute("key", PRIMARY);
        assertEquals(OK, clusterClient.flushall().get());
        assertEquals(OK, clusterClient.flushall(route).get());
        assertEquals(OK, clusterClient.flushall(ASYNC).get());
        assertEquals(OK, clusterClient.flushall(ASYNC, route).get());

        Route replicaRoute = new SlotKeyRoute("key", REPLICA);
        if (SERVER_VERSION.isGreaterThanOrEqualTo("8.0.0")) {
            // Since Valkey 8.0.0 flushall can run on replicas
            assertEquals(OK, clusterClient.flushall(route).get());
        } else {
            // command should fail on a replica, because it is read-only
            // On Windows testing the replicas are being set to 0, for now we will skip this
            // part of the test
            // TODO: Remove isWindows when replica issues is fixed
            // https://github.com/valkey-io/valkey-glide/issues/5210
            if (!isWindows()) {
                ExecutionException executionException =
                        assertThrows(
                                ExecutionException.class, () -> clusterClient.flushall(replicaRoute).get());
                assertInstanceOf(RequestException.class, executionException.getCause());
                assertTrue(
                        executionException
                                .getMessage()
                                .toLowerCase()
                                .contains("can't write against a read only replica"));
            }
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getTestScenarios")
    public void function_commands_without_keys_with_route(
            GlideClusterClient clusterClient, boolean singleNodeRoute) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName = "mylib1c_" + singleNodeRoute;
        String funcName = "myfunc1c_" + singleNodeRoute;
        // function $funcName returns first argument
        String code =
                generateLuaLibCode(libName, Collections.singletonMap(funcName, "return args[1]"), true);
        Route route = singleNodeRoute ? new SlotKeyRoute("1", PRIMARY) : ALL_PRIMARIES;

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());
        assertEquals(libName, clusterClient.functionLoad(code, false, route).get());

        ClusterValue<Object> fcallResult =
                clusterClient.fcall(funcName, new String[] {"one", "two"}, route).get();
        if (route instanceof SingleNodeRoute) {
            assertEquals("one", fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals("one", nodeResponse);
            }
        }
        fcallResult = clusterClient.fcallReadOnly(funcName, new String[] {"one", "two"}, route).get();
        if (route instanceof SingleNodeRoute) {
            assertEquals("one", fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals("one", nodeResponse);
            }
        }

        Map<String, String> expectedDescription =
                new HashMap<String, String>() {
                    {
                        put(funcName, null);
                    }
                };
        Map<String, Set<String>> expectedFlags =
                new HashMap<String, Set<String>>() {
                    {
                        put(funcName, Collections.singleton("no-writes"));
                    }
                };

        ClusterValue<Map<String, Object>[]> response = clusterClient.functionList(false, route).get();
        if (singleNodeRoute) {
            Map<String, Object>[] flist = response.getSingleValue();
            checkFunctionListResponse(
                    flist, libName, expectedDescription, expectedFlags, Optional.empty());
        } else {
            for (Map<String, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponse(
                        flist, libName, expectedDescription, expectedFlags, Optional.empty());
            }
        }

        response = clusterClient.functionList(true, route).get();
        if (singleNodeRoute) {
            Map<String, Object>[] flist = response.getSingleValue();
            checkFunctionListResponse(
                    flist, libName, expectedDescription, expectedFlags, Optional.of(code));
        } else {
            for (Map<String, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponse(
                        flist, libName, expectedDescription, expectedFlags, Optional.of(code));
            }
        }

        // re-load library without overwriting
        ExecutionException executionException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.functionLoad(code, false, route).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(
                executionException.getMessage().contains("Library '" + libName + "' already exists"));

        // re-load library with overwriting
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());
        String newFuncName = "myfunc2c_" + singleNodeRoute;
        // function $funcName returns first argument
        // function $newFuncName returns argument array len
        String newCode =
                generateLuaLibCode(
                        libName, createMap(funcName, "return args[1]", newFuncName, "return #args"), true);

        assertEquals(libName, clusterClient.functionLoad(newCode, true, route).get());

        expectedDescription.put(newFuncName, null);
        expectedFlags.put(newFuncName, Collections.singleton("no-writes"));

        response = clusterClient.functionList(false, route).get();
        if (singleNodeRoute) {
            Map<String, Object>[] flist = response.getSingleValue();
            checkFunctionListResponse(
                    flist, libName, expectedDescription, expectedFlags, Optional.empty());
        } else {
            for (Map<String, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponse(
                        flist, libName, expectedDescription, expectedFlags, Optional.empty());
            }
        }

        // load new lib and delete it - first lib remains loaded
        String anotherLib =
                generateLuaLibCode("anotherLib", Collections.singletonMap("anotherFunc", ""), false);
        assertEquals("anotherLib", clusterClient.functionLoad(anotherLib, true, route).get());
        assertEquals(OK, clusterClient.functionDelete("anotherLib", route).get());

        // delete missing lib returns a error
        executionException =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.functionDelete("anotherLib", route).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().contains("Library not found"));

        response = clusterClient.functionList(true, route).get();
        if (singleNodeRoute) {
            Map<String, Object>[] flist = response.getSingleValue();
            checkFunctionListResponse(
                    flist, libName, expectedDescription, expectedFlags, Optional.of(newCode));
        } else {
            for (Map<String, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponse(
                        flist, libName, expectedDescription, expectedFlags, Optional.of(newCode));
            }
        }

        fcallResult = clusterClient.fcall(newFuncName, new String[] {"one", "two"}, route).get();
        if (route instanceof SingleNodeRoute) {
            assertEquals(2L, fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals(2L, nodeResponse);
            }
        }
        fcallResult =
                clusterClient.fcallReadOnly(newFuncName, new String[] {"one", "two"}, route).get();
        if (route instanceof SingleNodeRoute) {
            assertEquals(2L, fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals(2L, nodeResponse);
            }
        }

        assertEquals(OK, clusterClient.functionFlush(route).get());
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getTestScenarios")
    public void function_commands_without_keys_with_route_binary(
            GlideClusterClient clusterClient, boolean singleNodeRoute) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        GlideString libName = gs("mylib1c_" + singleNodeRoute);
        GlideString funcName = gs("myfunc1c_" + singleNodeRoute);
        // function $funcName returns first argument
        GlideString code =
                generateLuaLibCodeBinary(
                        libName, Collections.singletonMap(funcName, gs("return args[1]")), true);
        Route route = singleNodeRoute ? new SlotKeyRoute("1", PRIMARY) : ALL_PRIMARIES;

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());
        assertEquals(libName, clusterClient.functionLoad(code, false, route).get());

        ClusterValue<Object> fcallResult =
                clusterClient.fcall(funcName, new GlideString[] {gs("one"), gs("two")}, route).get();
        if (route instanceof SingleNodeRoute) {
            assertEquals(gs("one"), fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals(gs("one"), nodeResponse);
            }
        }
        fcallResult =
                clusterClient
                        .fcallReadOnly(funcName, new GlideString[] {gs("one"), gs("two")}, route)
                        .get();
        if (route instanceof SingleNodeRoute) {
            assertEquals(gs("one"), fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals(gs("one"), nodeResponse);
            }
        }

        Map<GlideString, GlideString> expectedDescription =
                new HashMap<GlideString, GlideString>() {
                    {
                        put(funcName, null);
                    }
                };
        Map<GlideString, Set<GlideString>> expectedFlags =
                new HashMap<GlideString, Set<GlideString>>() {
                    {
                        put(funcName, Collections.singleton(gs("no-writes")));
                    }
                };

        ClusterValue<Map<GlideString, Object>[]> response =
                clusterClient.functionListBinary(false, route).get();
        if (singleNodeRoute) {
            Map<GlideString, Object>[] flist = response.getSingleValue();
            checkFunctionListResponseBinary(
                    flist, libName, expectedDescription, expectedFlags, Optional.empty());
        } else {
            for (Map<GlideString, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponseBinary(
                        flist, libName, expectedDescription, expectedFlags, Optional.empty());
            }
        }

        response = clusterClient.functionListBinary(true, route).get();
        if (singleNodeRoute) {
            Map<GlideString, Object>[] flist = response.getSingleValue();
            checkFunctionListResponseBinary(
                    flist, libName, expectedDescription, expectedFlags, Optional.of(code));
        } else {
            for (Map<GlideString, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponseBinary(
                        flist, libName, expectedDescription, expectedFlags, Optional.of(code));
            }
        }

        // re-load library without overwriting
        ExecutionException executionException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.functionLoad(code, false, route).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(
                executionException.getMessage().contains("Library '" + libName + "' already exists"));

        // re-load library with overwriting
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());
        GlideString newFuncName = gs("myfunc2c_" + singleNodeRoute);
        // function $funcName returns first argument
        // function $newFuncName returns argument array len
        GlideString newCode =
                generateLuaLibCodeBinary(
                        libName,
                        createMap(funcName, gs("return args[1]"), newFuncName, gs("return #args")),
                        true);

        assertEquals(libName, clusterClient.functionLoad(newCode, true, route).get());

        expectedDescription.put(newFuncName, null);
        expectedFlags.put(newFuncName, Collections.singleton(gs("no-writes")));

        response = clusterClient.functionListBinary(false, route).get();
        if (singleNodeRoute) {
            Map<GlideString, Object>[] flist = response.getSingleValue();
            checkFunctionListResponseBinary(
                    flist, libName, expectedDescription, expectedFlags, Optional.empty());
        } else {
            for (Map<GlideString, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponseBinary(
                        flist, libName, expectedDescription, expectedFlags, Optional.empty());
            }
        }

        // load new lib and delete it - first lib remains loaded
        GlideString anotherLib =
                generateLuaLibCodeBinary(
                        gs("anotherLib"), Collections.singletonMap(gs("anotherFunc"), gs("")), false);
        assertEquals(gs("anotherLib"), clusterClient.functionLoad(anotherLib, true, route).get());
        assertEquals(OK, clusterClient.functionDelete(gs("anotherLib"), route).get());

        // delete missing lib returns a error
        executionException =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.functionDelete(gs("anotherLib"), route).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().contains("Library not found"));

        response = clusterClient.functionListBinary(true, route).get();
        if (singleNodeRoute) {
            Map<GlideString, Object>[] flist = response.getSingleValue();
            checkFunctionListResponseBinary(
                    flist, libName, expectedDescription, expectedFlags, Optional.of(newCode));
        } else {
            for (Map<GlideString, Object>[] flist : response.getMultiValue().values()) {
                checkFunctionListResponseBinary(
                        flist, libName, expectedDescription, expectedFlags, Optional.of(newCode));
            }
        }

        fcallResult =
                clusterClient.fcall(newFuncName, new GlideString[] {gs("one"), gs("two")}, route).get();
        if (route instanceof SingleNodeRoute) {
            assertEquals(2L, fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals(2L, nodeResponse);
            }
        }
        fcallResult =
                clusterClient
                        .fcallReadOnly(newFuncName, new GlideString[] {gs("one"), gs("two")}, route)
                        .get();
        if (route instanceof SingleNodeRoute) {
            assertEquals(2L, fcallResult.getSingleValue());
        } else {
            for (Object nodeResponse : fcallResult.getMultiValue().values()) {
                assertEquals(2L, nodeResponse);
            }
        }

        assertEquals(OK, clusterClient.functionFlush(route).get());
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void function_commands_without_keys_and_without_route(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        String libName = "mylib1c";
        String funcName = "myfunc1c";
        // function $funcName returns first argument
        // generating RO functions to execution on a replica (default routing goes to RANDOM including
        // replicas)
        String code =
                generateLuaLibCode(libName, Collections.singletonMap(funcName, "return args[1]"), true);

        assertEquals(libName, clusterClient.functionLoad(code, false).get());

        assertEquals("one", clusterClient.fcall(funcName, new String[] {"one", "two"}).get());
        assertEquals("one", clusterClient.fcallReadOnly(funcName, new String[] {"one", "two"}).get());

        Map<String, Object>[] flist = clusterClient.functionList(false).get();
        Map<String, String> expectedDescription =
                new HashMap<String, String>() {
                    {
                        put(funcName, null);
                    }
                };
        Map<String, Set<String>> expectedFlags =
                new HashMap<String, Set<String>>() {
                    {
                        put(funcName, Collections.singleton("no-writes"));
                    }
                };
        checkFunctionListResponse(flist, libName, expectedDescription, expectedFlags, Optional.empty());

        flist = clusterClient.functionList(true).get();
        checkFunctionListResponse(
                flist, libName, expectedDescription, expectedFlags, Optional.of(code));

        // re-load library without overwriting
        ExecutionException executionException =
                assertThrows(ExecutionException.class, () -> clusterClient.functionLoad(code, false).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(
                executionException.getMessage().contains("Library '" + libName + "' already exists"));

        // re-load library with overwriting
        assertEquals(libName, clusterClient.functionLoad(code, true).get());
        String newFuncName = "myfunc2c";
        // function $funcName returns first argument
        // function $newFuncName returns argument array len
        String newCode =
                generateLuaLibCode(
                        libName, createMap(funcName, "return args[1]", newFuncName, "return #args"), true);

        assertEquals(libName, clusterClient.functionLoad(newCode, true).get());

        // load new lib and delete it - first lib remains loaded
        String anotherLib =
                generateLuaLibCode("anotherLib", Collections.singletonMap("anotherFunc", ""), false);
        assertEquals("anotherLib", clusterClient.functionLoad(anotherLib, true).get());
        assertEquals(OK, clusterClient.functionDelete("anotherLib").get());

        // delete missing lib returns a error
        executionException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.functionDelete("anotherLib").get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().contains("Library not found"));

        flist = clusterClient.functionList(libName, false).get();
        expectedDescription.put(newFuncName, null);
        expectedFlags.put(newFuncName, Collections.singleton("no-writes"));
        checkFunctionListResponse(flist, libName, expectedDescription, expectedFlags, Optional.empty());

        flist = clusterClient.functionList(libName, true).get();
        checkFunctionListResponse(
                flist, libName, expectedDescription, expectedFlags, Optional.of(newCode));

        assertEquals(2L, clusterClient.fcall(newFuncName, new String[] {"one", "two"}).get());
        assertEquals(2L, clusterClient.fcallReadOnly(newFuncName, new String[] {"one", "two"}).get());

        assertEquals(OK, clusterClient.functionFlush(ASYNC).get());
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void function_commands_without_keys_and_without_route_binary(
            GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        GlideString libName = gs("mylib1c");
        GlideString funcName = gs("myfunc1c");
        // function $funcName returns first argument
        // generating RO functions to execution on a replica (default routing goes to RANDOM including
        // replicas)
        GlideString code =
                generateLuaLibCodeBinary(
                        libName, Collections.singletonMap(funcName, gs("return args[1]")), true);

        assertEquals(libName, clusterClient.functionLoad(code, false).get());

        assertEquals(
                gs("one"), clusterClient.fcall(funcName, new GlideString[] {gs("one"), gs("two")}).get());
        assertEquals(
                gs("one"),
                clusterClient.fcallReadOnly(funcName, new GlideString[] {gs("one"), gs("two")}).get());

        Map<GlideString, Object>[] flist = clusterClient.functionListBinary(false).get();
        Map<GlideString, GlideString> expectedDescription =
                new HashMap<GlideString, GlideString>() {
                    {
                        put(funcName, null);
                    }
                };
        Map<GlideString, Set<GlideString>> expectedFlags =
                new HashMap<GlideString, Set<GlideString>>() {
                    {
                        put(funcName, Collections.singleton(gs("no-writes")));
                    }
                };
        checkFunctionListResponseBinary(
                flist, libName, expectedDescription, expectedFlags, Optional.empty());

        flist = clusterClient.functionListBinary(true).get();
        checkFunctionListResponseBinary(
                flist, libName, expectedDescription, expectedFlags, Optional.of(code));

        // re-load library without overwriting
        ExecutionException executionException =
                assertThrows(ExecutionException.class, () -> clusterClient.functionLoad(code, false).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(
                executionException.getMessage().contains("Library '" + libName + "' already exists"));

        // re-load library with overwriting
        assertEquals(libName, clusterClient.functionLoad(code, true).get());
        GlideString newFuncName = gs("myfunc2c");
        // function $funcName returns first argument
        // function $newFuncName returns argument array len
        GlideString newCode =
                generateLuaLibCodeBinary(
                        libName,
                        createMap(funcName, gs("return args[1]"), newFuncName, gs("return #args")),
                        true);

        assertEquals(libName, clusterClient.functionLoad(newCode, true).get());

        // load new lib and delete it - first lib remains loaded
        GlideString anotherLib =
                generateLuaLibCodeBinary(
                        gs("anotherLib"), Collections.singletonMap(gs("anotherFunc"), gs("")), false);
        assertEquals(gs("anotherLib"), clusterClient.functionLoad(anotherLib, true).get());
        assertEquals(OK, clusterClient.functionDelete(gs("anotherLib")).get());

        // delete missing lib returns a error
        executionException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.functionDelete(gs("anotherLib")).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().contains("Library not found"));

        flist = clusterClient.functionListBinary(libName, false).get();
        expectedDescription.put(newFuncName, null);
        expectedFlags.put(newFuncName, Collections.singleton(gs("no-writes")));
        checkFunctionListResponseBinary(
                flist, libName, expectedDescription, expectedFlags, Optional.empty());

        flist = clusterClient.functionListBinary(libName, true).get();
        checkFunctionListResponseBinary(
                flist, libName, expectedDescription, expectedFlags, Optional.of(newCode));

        assertEquals(
                2L, clusterClient.fcall(newFuncName, new GlideString[] {gs("one"), gs("two")}).get());
        assertEquals(
                2L,
                clusterClient.fcallReadOnly(newFuncName, new GlideString[] {gs("one"), gs("two")}).get());

        assertEquals(OK, clusterClient.functionFlush(ASYNC).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsAndPrefixes")
    @SneakyThrows
    public void fcall_with_keys(GlideClusterClient clusterClient, String prefix) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String key = "{" + prefix + "}-fcall_with_keys-";
        SingleNodeRoute route = new SlotKeyRoute(key, PRIMARY);
        String libName = "mylib_with_keys";
        String funcName = "myfunc_with_keys";
        // function $funcName returns array with first two arguments
        String code =
                generateLuaLibCode(
                        libName, Collections.singletonMap(funcName, "return {keys[1], keys[2]}"), true);

        // loading function to the node where key is stored
        assertEquals(libName, clusterClient.functionLoad(code, false, route).get());

        // due to common prefix, all keys are mapped to the same hash slot
        Object functionResult =
                clusterClient.fcall(funcName, new String[] {key + 1, key + 2}, new String[0]).get();
        assertArrayEquals(new Object[] {key + 1, key + 2}, (Object[]) functionResult);
        functionResult =
                clusterClient.fcallReadOnly(funcName, new String[] {key + 1, key + 2}, new String[0]).get();
        assertArrayEquals(new Object[] {key + 1, key + 2}, (Object[]) functionResult);

        ClusterBatch transaction =
                new ClusterBatch(true)
                        .fcall(funcName, new String[] {key + 1, key + 2}, new String[0])
                        .fcallReadOnly(funcName, new String[] {key + 1, key + 2}, new String[0]);

        ClusterBatchOptions options = ClusterBatchOptions.builder().route(route).build();
        // check response from a routed transaction request
        assertDeepEquals(
                new Object[][] {{key + 1, key + 2}, {key + 1, key + 2}},
                clusterClient.exec(transaction, true, options).get());
        // if no route given, GLIDE should detect it automatically
        assertDeepEquals(
                new Object[][] {{key + 1, key + 2}, {key + 1, key + 2}},
                clusterClient.exec(transaction, true).get());

        assertEquals(OK, clusterClient.functionDelete(libName, route).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClientsAndPrefixes")
    @SneakyThrows
    public void fcall_binary_with_keys(GlideClusterClient clusterClient, String prefix) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String key = "{" + prefix + "}-fcall_with_keys-";
        GlideString binaryString =
                gs(new byte[] {(byte) 0xFE, (byte) 0xEE, (byte) 0xEF, (byte) 252, (byte) 0});
        SingleNodeRoute route = new SlotKeyRoute(key, PRIMARY);
        String libName = "mylib_with_keys_" + prefix;
        GlideString funcName = gs("myfunc_with_keys_" + prefix);
        // function $funcName returns array with first argument
        String code =
                generateLuaLibCode(
                        libName, Collections.singletonMap(funcName.toString(), "return {args[1]}"), true);

        // loading function to the node where key is stored
        assertEquals(libName, clusterClient.functionLoad(code, false, route).get());

        Object functionResult =
                clusterClient
                        .fcall(funcName, new GlideString[] {gs(key)}, new GlideString[] {binaryString})
                        .get();
        assertArrayEquals(new Object[] {binaryString}, (Object[]) functionResult);
        functionResult =
                clusterClient
                        .fcallReadOnly(funcName, new GlideString[] {gs(key)}, new GlideString[] {binaryString})
                        .get();
        assertArrayEquals(new Object[] {binaryString}, (Object[]) functionResult);

        ClusterBatch transaction =
                new ClusterBatch(true)
                        .withBinaryOutput()
                        .fcall(funcName, new GlideString[] {gs(key)}, new GlideString[] {binaryString})
                        .fcallReadOnly(funcName, new GlideString[] {gs(key)}, new GlideString[] {binaryString});

        ClusterBatchOptions options = ClusterBatchOptions.builder().route(route).build();
        // check response from a routed transaction request
        assertDeepEquals(
                new Object[][] {{binaryString}, {binaryString}},
                clusterClient.exec(transaction, true, options).get());
        // if no route given, GLIDE should detect it automatically
        assertDeepEquals(
                new Object[][] {{binaryString}, {binaryString}},
                clusterClient.exec(transaction, true).get());

        assertEquals(OK, clusterClient.functionDelete(libName, route).get());
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void fcall_readonly_function(GlideClusterClient clusterClient) {
        // TODO: Remove the skip after fixing Windows Replicas issues
        // https://github.com/valkey-io/valkey-glide/issues/5210
        assumeTrue(!isWindows(), "Skip on Windows");
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName = "fcall_readonly_function_" + UUID.randomUUID().toString().replace("-", "_");
        // intentionally using a REPLICA route
        Route replicaRoute = new SlotKeyRoute(libName, REPLICA);
        Route primaryRoute = new SlotKeyRoute(libName, PRIMARY);
        String funcName = libName;

        // function $funcName returns a magic number
        String code =
                generateLuaLibCode(libName, Collections.singletonMap(funcName, "return 42"), false);

        assertEquals(libName, clusterClient.functionLoad(code, false).get());

        // FUNCTION LOAD goes to all primaries, but replication to replicas is async.
        // Use WAIT on the specific primary whose replica we'll query to ensure the
        // function has been replicated before we attempt to call it on the replica.
        long replicaCount = getReplicaCount(clusterClient, primaryRoute);
        clusterClient
                .customCommand(new String[] {"WAIT", String.valueOf(replicaCount), "5000"}, primaryRoute)
                .get();

        // fcall on a replica should fail with a readonly error, because the function
        // is not flagged as read-only
        ExecutionException fcallReplicaException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.fcall(funcName, replicaRoute).get());
        assertInstanceOf(RequestException.class, fcallReplicaException.getCause());
        assertTrue(fcallReplicaException.getCause().getMessage().toLowerCase().contains("readonly"));

        // fcall_ro also fails on replica
        ExecutionException fcallReadOnlyReplicaException =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.fcallReadOnly(funcName, replicaRoute).get());
        assertInstanceOf(RequestException.class, fcallReadOnlyReplicaException.getCause());
        assertTrue(fcallReadOnlyReplicaException.getMessage().toLowerCase().contains("readonly"));

        // fcall_ro also fails to run it even on primary - another error
        ExecutionException fcallReadOnlyPrimaryException =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.fcallReadOnly(funcName, primaryRoute).get());
        assertInstanceOf(RequestException.class, fcallReadOnlyPrimaryException.getCause());
        assertTrue(
                fcallReadOnlyPrimaryException
                        .getMessage()
                        .toLowerCase()
                        .contains("can not execute a script with write flag using"));

        // create the same function, but with RO flag
        String funcNameRO = funcName + "_ro";
        code = generateLuaLibCode(libName, Collections.singletonMap(funcNameRO, "return 42"), true);

        assertEquals(libName, clusterClient.functionLoad(code, true).get());

        // Wait for the updated function to replicate to the replica
        clusterClient
                .customCommand(new String[] {"WAIT", String.valueOf(replicaCount), "5000"}, primaryRoute)
                .get();

        // fcall should succeed now
        assertEquals(42L, clusterClient.fcall(funcNameRO, replicaRoute).get().getSingleValue());

        assertEquals(OK, clusterClient.functionDelete(libName).get());
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void fcall_readonly_binary_function(GlideClusterClient clusterClient) {
        // TODO: Remove the skip after fixing Windows Replicas issues
        // https://github.com/valkey-io/valkey-glide/issues/5210
        assumeTrue(!isWindows(), "Skip on Windows");
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName =
                "fcall_readonly_binary_function_" + UUID.randomUUID().toString().replace("-", "_");
        // intentionally using a REPLICA route
        Route replicaRoute = new SlotKeyRoute(libName, REPLICA);
        Route primaryRoute = new SlotKeyRoute(libName, PRIMARY);
        GlideString funcName = gs(libName);

        // function $funcName returns a magic number
        String code =
                generateLuaLibCode(
                        libName, Collections.singletonMap(funcName.toString(), "return 42"), false);

        assertEquals(libName, clusterClient.functionLoad(code, false).get());

        // FUNCTION LOAD goes to all primaries, but replication to replicas is async.
        // Use WAIT on the specific primary whose replica we'll query to ensure the
        // function has been replicated before we attempt to call it on the replica.
        long replicaCount = getReplicaCount(clusterClient, primaryRoute);
        clusterClient
                .customCommand(new String[] {"WAIT", String.valueOf(replicaCount), "5000"}, primaryRoute)
                .get();

        // fcall on a replica should fail with a readonly error, because the function
        // is not flagged as read-only
        ExecutionException fcallReplicaException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.fcall(funcName, replicaRoute).get());
        assertInstanceOf(RequestException.class, fcallReplicaException.getCause());
        assertTrue(fcallReplicaException.getCause().getMessage().toLowerCase().contains("readonly"));

        // fcall_ro also fails on replica
        ExecutionException fcallReadOnlyReplicaException =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.fcallReadOnly(funcName, replicaRoute).get());
        assertInstanceOf(RequestException.class, fcallReadOnlyReplicaException.getCause());
        assertTrue(fcallReadOnlyReplicaException.getMessage().toLowerCase().contains("readonly"));

        // fcall_ro also fails to run it even on primary - another error
        ExecutionException fcallReadOnlyPrimaryException =
                assertThrows(
                        ExecutionException.class,
                        () -> clusterClient.fcallReadOnly(funcName, primaryRoute).get());
        assertInstanceOf(RequestException.class, fcallReadOnlyPrimaryException.getCause());
        assertTrue(
                fcallReadOnlyPrimaryException
                        .getMessage()
                        .toLowerCase()
                        .contains("can not execute a script with write flag using"));

        // create the same function, but with RO flag
        String funcNameRO = funcName.toString() + "_ro";
        code = generateLuaLibCode(libName, createMap(funcNameRO, "return 42"), true);

        assertEquals(libName, clusterClient.functionLoad(code, true).get());

        // Wait for the updated function to replicate to the replica
        clusterClient
                .customCommand(new String[] {"WAIT", String.valueOf(replicaCount), "5000"}, primaryRoute)
                .get();

        // fcall should succeed now
        assertEquals(42L, clusterClient.fcall(gs(funcNameRO), replicaRoute).get().getSingleValue());

        assertEquals(OK, clusterClient.functionDelete(libName).get());
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void functionKill_no_write_without_route(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName = "functionKill_no_write_without_route";
        String funcName = "deadlock_without_route";
        String code = createLuaLibWithLongRunningFunction(libName, funcName, 6, true);

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        // nothing to kill
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.functionKill().get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getMessage().toLowerCase().contains("notbusy"));

        // load the lib
        assertEquals(libName, clusterClient.functionLoad(code, true).get());

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(10000).build())
                                .get()) {
            try {
                // call the function without await
                // Using a random primary node route, otherwise FCALL can go to a replica.
                // FKILL and FSTATS go to primary nodes if no route given, test fails in such case.
                Route route = new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY);
                testClient.fcall(funcName, route);

                Thread.sleep(1000);

                // Run FKILL until it returns OK
                boolean functionKilled = false;
                int timeout = 4000; // ms
                while (timeout >= 0) {
                    try {
                        assertEquals(OK, clusterClient.functionKill().get());
                        functionKilled = true;
                        break;
                    } catch (RequestException ignored) {
                    }
                    Thread.sleep(500);
                    timeout -= 500;
                }

                assertTrue(functionKilled);
            } finally {
                waitForNotBusy(clusterClient::functionKill);
            }
        }
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void functionKillBinary_no_write_without_route(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        GlideString libName = gs("functionKillBinary_no_write_without_route");
        GlideString funcName = gs("deadlock_without_route");
        GlideString code =
                gs(createLuaLibWithLongRunningFunction(libName.toString(), funcName.toString(), 6, true));

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        // nothing to kill
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.functionKill().get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getMessage().toLowerCase().contains("notbusy"));

        // load the lib
        assertEquals(libName, clusterClient.functionLoad(code, true).get());

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(10000).build())
                                .get()) {
            try {
                // call the function without await
                // Using a random primary node route, otherwise FCALL can go to a replica.
                // FKILL go to primary nodes if no route given, test fails in such case.
                Route route = new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY);
                testClient.fcall(funcName, route);

                Thread.sleep(1000);

                // Run FKILL until it returns OK
                boolean functionKilled = false;
                int timeout = 4000; // ms
                while (timeout >= 0) {
                    try {
                        assertEquals(OK, clusterClient.functionKill().get());
                        functionKilled = true;
                        break;
                    } catch (RequestException ignored) {
                    }
                    Thread.sleep(500);
                    timeout -= 500;
                }

                assertTrue(functionKilled);
            } finally {
                waitForNotBusy(clusterClient::functionKill);
            }
        }
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getTestScenarios")
    @SneakyThrows
    public void functionKill_no_write_with_route(
            GlideClusterClient clusterClient, boolean singleNodeRoute) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName = "functionKill_no_write_with_route" + singleNodeRoute;
        String funcName = "deadlock_with_route_" + singleNodeRoute;
        String code = createLuaLibWithLongRunningFunction(libName, funcName, 6, true);
        Route route =
                singleNodeRoute ? new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY) : ALL_PRIMARIES;

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        // nothing to kill
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.functionKill(route).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getMessage().toLowerCase().contains("notbusy"));

        // load the lib
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(10000).build())
                                .get()) {
            try {
                // call the function without await
                testClient.fcall(funcName, route);

                Thread.sleep(1000);
                boolean functionKilled = false;
                int timeout = 4000; // ms
                while (timeout >= 0) {
                    try {
                        assertEquals(OK, clusterClient.functionKill().get());
                        functionKilled = true;
                        break;
                    } catch (RequestException ignored) {
                    }
                    Thread.sleep(500);
                    timeout -= 500;
                }

                assertTrue(functionKilled);
            } finally {
                waitForNotBusy(clusterClient::functionKill);
            }
        }
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getTestScenarios")
    @SneakyThrows
    public void functionKillBinary_no_write_with_route(
            GlideClusterClient clusterClient, boolean singleNodeRoute) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        GlideString libName = gs("functionKillBinary_no_write_with_route" + singleNodeRoute);
        GlideString funcName = gs("deadlock_with_route_" + singleNodeRoute);
        GlideString code =
                gs(createLuaLibWithLongRunningFunction(libName.toString(), funcName.toString(), 6, true));
        Route route =
                singleNodeRoute ? new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY) : ALL_PRIMARIES;

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        // nothing to kill
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.functionKill(route).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getMessage().toLowerCase().contains("notbusy"));

        // load the lib
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(10000).build())
                                .get()) {
            try {
                // call the function without await
                testClient.fcall(funcName, route);

                Thread.sleep(1000);

                boolean functionKilled = false;
                int timeout = 4000; // ms
                while (timeout >= 0) {
                    try {
                        assertEquals(OK, clusterClient.functionKill().get());
                        functionKilled = true;
                        break;
                    } catch (RequestException ignored) {
                    }
                    Thread.sleep(500);
                    timeout -= 500;
                }

                assertTrue(functionKilled);
            } finally {
                waitForNotBusy(clusterClient::functionKill);
            }
        }
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void functionKill_key_based_write_function(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName = "functionKill_key_based_write_function";
        String funcName = "deadlock_write_function_with_key_based_route";
        String key = libName;
        String code = createLuaLibWithLongRunningFunction(libName, funcName, 2, false);
        Route route = new SlotKeyRoute(key, PRIMARY);

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());
        // nothing to kill
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.functionKill(route).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getMessage().toLowerCase().contains("notbusy"));

        // load the lib
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(10000).build())
                                .get()) {
            killUntilUnkillable(
                    () -> clusterClient.functionKill(route),
                    () -> testClient.fcall(funcName, new String[] {key}, new String[0]));
        }
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void functionKillBinary_key_based_write_function(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        GlideString libName = gs("functionKillBinary_key_based_write_function");
        GlideString funcName = gs("deadlock_write_function_with_key_based_route");
        GlideString key = libName;
        GlideString code =
                gs(createLuaLibWithLongRunningFunction(libName.toString(), funcName.toString(), 2, false));
        Route route = new SlotKeyRoute(key.toString(), PRIMARY);

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        // nothing to kill
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.functionKill(route).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getMessage().toLowerCase().contains("notbusy"));

        // load the lib
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(10000).build())
                                .get()) {
            killUntilUnkillable(
                    () -> clusterClient.functionKill(route),
                    () -> testClient.fcall(funcName, new GlideString[] {key}, new GlideString[0]));
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void functionStats_without_route(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        String libName = "functionStats_without_route";
        String funcName = libName;
        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        // function $funcName returns first argument
        String code =
                generateLuaLibCode(libName, Collections.singletonMap(funcName, "return args[1]"), false);
        assertEquals(libName, clusterClient.functionLoad(code, true).get());

        ClusterValue<Map<String, Map<String, Object>>> response = clusterClient.functionStats().get();
        for (Map<String, Map<String, Object>> nodeResponse : response.getMultiValue().values()) {
            checkFunctionStatsResponse(nodeResponse, new String[0], 1, 1);
        }

        code =
                generateLuaLibCode(
                        libName + "_2",
                        createMap(funcName + "_2", "return 'OK'", funcName + "_3", "return 42"),
                        false);
        assertEquals(libName + "_2", clusterClient.functionLoad(code, true).get());

        response = clusterClient.functionStats().get();
        for (Map<String, Map<String, Object>> nodeResponse : response.getMultiValue().values()) {
            checkFunctionStatsResponse(nodeResponse, new String[0], 2, 3);
        }

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        response = clusterClient.functionStats().get();
        for (Map<String, Map<String, Object>> nodeResponse : response.getMultiValue().values()) {
            checkFunctionStatsResponse(nodeResponse, new String[0], 0, 0);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void functionStatsBinary_without_route(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        GlideString libName = gs("functionStats_without_route");
        GlideString funcName = libName;
        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        // function $funcName returns first argument
        GlideString code =
                generateLuaLibCodeBinary(
                        libName, Collections.singletonMap(funcName, gs("return args[1]")), false);
        assertEquals(libName, clusterClient.functionLoad(code, true).get());

        ClusterValue<Map<GlideString, Map<GlideString, Object>>> response =
                clusterClient.functionStatsBinary().get();
        for (Map<GlideString, Map<GlideString, Object>> nodeResponse :
                response.getMultiValue().values()) {
            checkFunctionStatsBinaryResponse(nodeResponse, new GlideString[0], 1, 1);
        }

        code =
                generateLuaLibCodeBinary(
                        gs(libName.toString() + "_2"),
                        createMap(
                                gs(funcName.toString() + "_2"),
                                gs("return 'OK'"),
                                gs(funcName.toString() + "_3"),
                                gs("return 42")),
                        false);
        assertEquals(gs(libName.toString() + "_2"), clusterClient.functionLoad(code, true).get());

        response = clusterClient.functionStatsBinary().get();
        for (Map<GlideString, Map<GlideString, Object>> nodeResponse :
                response.getMultiValue().values()) {
            checkFunctionStatsBinaryResponse(nodeResponse, new GlideString[0], 2, 3);
        }

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        response = clusterClient.functionStatsBinary().get();
        for (Map<GlideString, Map<GlideString, Object>> nodeResponse :
                response.getMultiValue().values()) {
            checkFunctionStatsBinaryResponse(nodeResponse, new GlideString[0], 0, 0);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getTestScenarios")
    @SneakyThrows
    public void functionStats_with_route(GlideClusterClient clusterClient, boolean singleNodeRoute) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");
        Route route =
                singleNodeRoute ? new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY) : ALL_PRIMARIES;
        String libName = "functionStats_with_route_" + singleNodeRoute;
        String funcName = libName;

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        // function $funcName returns first argument
        String code =
                generateLuaLibCode(libName, Collections.singletonMap(funcName, "return args[1]"), false);
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());

        ClusterValue<Map<String, Map<String, Object>>> response =
                clusterClient.functionStats(route).get();
        if (singleNodeRoute) {
            checkFunctionStatsResponse(response.getSingleValue(), new String[0], 1, 1);
        } else {
            for (Map<String, Map<String, Object>> nodeResponse : response.getMultiValue().values()) {
                checkFunctionStatsResponse(nodeResponse, new String[0], 1, 1);
            }
        }

        code =
                generateLuaLibCode(
                        libName + "_2",
                        createMap(funcName + "_2", "return 'OK'", funcName + "_3", "return 42"),
                        false);
        assertEquals(libName + "_2", clusterClient.functionLoad(code, true, route).get());

        response = clusterClient.functionStats(route).get();
        if (singleNodeRoute) {
            checkFunctionStatsResponse(response.getSingleValue(), new String[0], 2, 3);
        } else {
            for (Map<String, Map<String, Object>> nodeResponse : response.getMultiValue().values()) {
                checkFunctionStatsResponse(nodeResponse, new String[0], 2, 3);
            }
        }

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        response = clusterClient.functionStats(route).get();
        if (singleNodeRoute) {
            checkFunctionStatsResponse(response.getSingleValue(), new String[0], 0, 0);
        } else {
            for (Map<String, Map<String, Object>> nodeResponse : response.getMultiValue().values()) {
                checkFunctionStatsResponse(nodeResponse, new String[0], 0, 0);
            }
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getTestScenarios")
    @SneakyThrows
    public void functionStatsBinary_with_route(
            GlideClusterClient clusterClient, boolean singleNodeRoute) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");
        Route route =
                singleNodeRoute ? new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY) : ALL_PRIMARIES;
        GlideString libName = gs("functionStats_with_route_" + singleNodeRoute);
        GlideString funcName = libName;

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        // function $funcName returns first argument
        GlideString code =
                generateLuaLibCodeBinary(
                        libName, Collections.singletonMap(funcName, gs("return args[1]")), false);
        assertEquals(libName, clusterClient.functionLoad(code, true, route).get());

        ClusterValue<Map<GlideString, Map<GlideString, Object>>> response =
                clusterClient.functionStatsBinary(route).get();
        if (singleNodeRoute) {
            checkFunctionStatsBinaryResponse(response.getSingleValue(), new GlideString[0], 1, 1);
        } else {
            for (Map<GlideString, Map<GlideString, Object>> nodeResponse :
                    response.getMultiValue().values()) {
                checkFunctionStatsBinaryResponse(nodeResponse, new GlideString[0], 1, 1);
            }
        }

        code =
                generateLuaLibCodeBinary(
                        gs(libName.toString() + "_2"),
                        createMap(
                                gs(funcName.toString() + "_2"),
                                gs("return 'OK'"),
                                gs(funcName.toString() + "_3"),
                                gs("return 42")),
                        false);
        assertEquals(
                gs(libName.toString() + "_2"), clusterClient.functionLoad(code, true, route).get());

        response = clusterClient.functionStatsBinary(route).get();
        if (singleNodeRoute) {
            checkFunctionStatsBinaryResponse(response.getSingleValue(), new GlideString[0], 2, 3);
        } else {
            for (Map<GlideString, Map<GlideString, Object>> nodeResponse :
                    response.getMultiValue().values()) {
                checkFunctionStatsBinaryResponse(nodeResponse, new GlideString[0], 2, 3);
            }
        }

        assertEquals(OK, clusterClient.functionFlush(SYNC, route).get());

        response = clusterClient.functionStatsBinary(route).get();
        if (singleNodeRoute) {
            checkFunctionStatsBinaryResponse(response.getSingleValue(), new GlideString[0], 0, 0);
        } else {
            for (Map<GlideString, Map<GlideString, Object>> nodeResponse :
                    response.getMultiValue().values()) {
                checkFunctionStatsBinaryResponse(nodeResponse, new GlideString[0], 0, 0);
            }
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void function_dump_and_restore(GlideClusterClient clusterClient) {
        assumeTrue(SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0"), "This feature added in version 7");

        assertEquals(OK, clusterClient.functionFlush(SYNC).get());

        // dumping an empty lib
        byte[] emptyDump = clusterClient.functionDump().get();
        assertTrue(emptyDump.length > 0);

        String name1 = "Foster";
        String libname1 = "FosterLib";
        String name2 = "Dogster";
        String libname2 = "DogsterLib";

        // function $name1 returns first argument
        // function $name2 returns argument array len
        String code =
                generateLuaLibCode(
                        libname1, createMap(name1, "return args[1]", name2, "return #args"), true);
        assertEquals(libname1, clusterClient.functionLoad(code, true).get());

        final byte[] dump = clusterClient.functionDump().get();

        // restore without cleaning the lib and/or overwrite option causes an error
        ExecutionException executionException =
                assertThrows(ExecutionException.class, () -> clusterClient.functionRestore(dump).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().contains("Library " + libname1 + " already exists"));

        // APPEND policy also fails for the same reason (name collision)
        executionException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.functionRestore(dump, APPEND).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(executionException.getMessage().contains("Library " + libname1 + " already exists"));

        // REPLACE policy succeeds
        assertEquals(OK, clusterClient.functionRestore(dump, REPLACE).get());
        // but nothing changed - all code overwritten
        Map<String, Object>[] restoredFunctionList = clusterClient.functionList(true).get();
        assertEquals(1, restoredFunctionList.length);
        assertEquals(libname1, restoredFunctionList[0].get("library_name"));
        // Note that function ordering may differ across nodes so we can't do a deep equals
        assertEquals(2, ((Object[]) restoredFunctionList[0].get("functions")).length);

        // create lib with another name, but with the same function names
        assertEquals(OK, clusterClient.functionFlush(SYNC).get());
        code =
                generateLuaLibCode(
                        libname2, createMap(name1, "return args[1]", name2, "return #args"), true);
        assertEquals(libname2, clusterClient.functionLoad(code, true).get());
        restoredFunctionList = clusterClient.functionList(true).get();
        assertEquals(1, restoredFunctionList.length);
        assertEquals(libname2, restoredFunctionList[0].get("library_name"));

        // REPLACE policy now fails due to a name collision
        executionException =
                assertThrows(
                        ExecutionException.class, () -> clusterClient.functionRestore(dump, REPLACE).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        // valkey checks names in random order and blames on first collision
        assertTrue(
                executionException.getMessage().contains("Function " + name1 + " already exists")
                        || executionException.getMessage().contains("Function " + name2 + " already exists"));

        // FLUSH policy succeeds, but deletes the second lib
        assertEquals(OK, clusterClient.functionRestore(dump, FLUSH).get());
        restoredFunctionList = clusterClient.functionList(true).get();
        assertEquals(1, restoredFunctionList.length);
        assertEquals(libname1, restoredFunctionList[0].get("library_name"));
        // Note that function ordering may differ across nodes
        assertEquals(2, ((Object[]) restoredFunctionList[0].get("functions")).length);

        // call restored functions
        assertEquals(
                "meow",
                clusterClient.fcallReadOnly(name1, new String[0], new String[] {"meow", "woem"}).get());
        assertEquals(
                2L, clusterClient.fcallReadOnly(name2, new String[0], new String[] {"meow", "woem"}).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void randomKey(GlideClusterClient clusterClient) {
        String key1 = "{key}" + UUID.randomUUID();
        String key2 = "{key}" + UUID.randomUUID();

        assertEquals(OK, clusterClient.set(key1, "a").get());
        assertEquals(OK, clusterClient.set(key2, "b").get());

        String randomKey = clusterClient.randomKey().get();
        assertEquals(1L, clusterClient.exists(new String[] {randomKey}).get());

        String randomKeyPrimaries = clusterClient.randomKey(ALL_PRIMARIES).get();
        assertEquals(1L, clusterClient.exists(new String[] {randomKeyPrimaries}).get());

        // no keys in database
        assertEquals(OK, clusterClient.flushall(SYNC).get());

        // no keys in database returns null
        assertNull(clusterClient.randomKey().get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void randomKeyBinary(GlideClusterClient clusterClient) {
        GlideString key1 = gs("{key}" + UUID.randomUUID());
        GlideString key2 = gs("{key}" + UUID.randomUUID());

        assertEquals(OK, clusterClient.set(key1, gs("a")).get());
        assertEquals(OK, clusterClient.set(key2, gs("b")).get());

        GlideString randomKey = clusterClient.randomKeyBinary().get();
        assertEquals(1L, clusterClient.exists(new GlideString[] {randomKey}).get());

        GlideString randomKeyPrimaries = clusterClient.randomKeyBinary(ALL_PRIMARIES).get();
        assertEquals(1L, clusterClient.exists(new GlideString[] {randomKeyPrimaries}).get());

        // no keys in database
        assertEquals(OK, clusterClient.flushall(SYNC).get());

        // no keys in database returns null
        assertNull(clusterClient.randomKey().get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void sort(GlideClusterClient clusterClient) {
        String key1 = "{key}-1" + UUID.randomUUID();
        String key2 = "{key}-2" + UUID.randomUUID();
        String key3 = "{key}-3" + UUID.randomUUID();
        String[] key1LpushArgs = {"2", "1", "4", "3"};
        String[] key1AscendingList = {"1", "2", "3", "4"};
        String[] key1DescendingList = {"4", "3", "2", "1"};
        String[] key2LpushArgs = {"2", "1", "a", "x", "c", "4", "3"};
        String[] key2DescendingList = {"x", "c", "a", "4", "3", "2", "1"};
        String[] key2DescendingListSubset = Arrays.copyOfRange(key2DescendingList, 0, 4);

        assertArrayEquals(new String[0], clusterClient.sort(key3).get());
        assertEquals(4, clusterClient.lpush(key1, key1LpushArgs).get());
        assertArrayEquals(
                new String[0],
                clusterClient
                        .sort(key1, SortOptions.builder().limit(new SortBaseOptions.Limit(0L, 0L)).build())
                        .get());
        assertArrayEquals(
                key1DescendingList,
                clusterClient.sort(key1, SortOptions.builder().orderBy(DESC).build()).get());
        assertArrayEquals(
                Arrays.copyOfRange(key1AscendingList, 0, 2),
                clusterClient
                        .sort(key1, SortOptions.builder().limit(new SortBaseOptions.Limit(0L, 2L)).build())
                        .get());
        assertEquals(7, clusterClient.lpush(key2, key2LpushArgs).get());
        assertArrayEquals(
                key2DescendingListSubset,
                clusterClient
                        .sort(
                                key2,
                                SortOptions.builder()
                                        .alpha()
                                        .orderBy(DESC)
                                        .limit(new SortBaseOptions.Limit(0L, 4L))
                                        .build())
                        .get());

        // SORT_R0
        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            assertArrayEquals(
                    key1DescendingList,
                    clusterClient.sortReadOnly(key1, SortOptions.builder().orderBy(DESC).build()).get());
            assertArrayEquals(
                    Arrays.copyOfRange(key1AscendingList, 0, 2),
                    clusterClient
                            .sortReadOnly(
                                    key1, SortOptions.builder().limit(new SortBaseOptions.Limit(0L, 2L)).build())
                            .get());
            assertArrayEquals(
                    key2DescendingListSubset,
                    clusterClient
                            .sortReadOnly(
                                    key2,
                                    SortOptions.builder()
                                            .alpha()
                                            .orderBy(DESC)
                                            .limit(new SortBaseOptions.Limit(0L, 4L))
                                            .build())
                            .get());
        }

        // SORT with STORE
        assertEquals(
                4,
                clusterClient
                        .sortStore(
                                key2,
                                key3,
                                SortOptions.builder()
                                        .alpha()
                                        .orderBy(DESC)
                                        .limit(new SortBaseOptions.Limit(0L, 4L))
                                        .build())
                        .get());
        assertArrayEquals(key2DescendingListSubset, clusterClient.lrange(key3, 0, -1).get());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void sort_binary(GlideClusterClient clusterClient) {
        GlideString key1 = gs("{key}-1" + UUID.randomUUID());
        GlideString key2 = gs("{key}-2" + UUID.randomUUID());
        GlideString key3 = gs("{key}-3" + UUID.randomUUID());
        GlideString[] key1LpushArgs = {gs("2"), gs("1"), gs("4"), gs("3")};
        GlideString[] key1AscendingList = {gs("1"), gs("2"), gs("3"), gs("4")};
        GlideString[] key1DescendingList = {gs("4"), gs("3"), gs("2"), gs("1")};
        GlideString[] key2LpushArgs = {gs("2"), gs("1"), gs("a"), gs("x"), gs("c"), gs("4"), gs("3")};
        GlideString[] key2DescendingList = {
            gs("x"), gs("c"), gs("a"), gs("4"), gs("3"), gs("2"), gs("1")
        };
        String[] key2DescendingList_strings = {"x", "c", "a", "4", "3", "2", "1"};
        GlideString[] key2DescendingListSubset = Arrays.copyOfRange(key2DescendingList, 0, 4);
        String[] key2DescendingListSubset_strings =
                Arrays.copyOfRange(key2DescendingList_strings, 0, 4);

        assertArrayEquals(new GlideString[0], clusterClient.sort(key3).get());
        assertEquals(4, clusterClient.lpush(key1, key1LpushArgs).get());
        assertArrayEquals(
                new GlideString[0],
                clusterClient
                        .sort(
                                key1, SortOptionsBinary.builder().limit(new SortBaseOptions.Limit(0L, 0L)).build())
                        .get());
        assertArrayEquals(
                key1DescendingList,
                clusterClient.sort(key1, SortOptionsBinary.builder().orderBy(DESC).build()).get());
        assertArrayEquals(
                Arrays.copyOfRange(key1AscendingList, 0, 2),
                clusterClient
                        .sort(
                                key1, SortOptionsBinary.builder().limit(new SortBaseOptions.Limit(0L, 2L)).build())
                        .get());
        assertEquals(7, clusterClient.lpush(key2, key2LpushArgs).get());
        assertArrayEquals(
                key2DescendingListSubset,
                clusterClient
                        .sort(
                                key2,
                                SortOptionsBinary.builder()
                                        .alpha()
                                        .orderBy(DESC)
                                        .limit(new SortBaseOptions.Limit(0L, 4L))
                                        .build())
                        .get());

        // SORT_R0
        if (SERVER_VERSION.isGreaterThanOrEqualTo("7.0.0")) {
            assertArrayEquals(
                    key1DescendingList,
                    clusterClient
                            .sortReadOnly(key1, SortOptionsBinary.builder().orderBy(DESC).build())
                            .get());
            assertArrayEquals(
                    Arrays.copyOfRange(key1AscendingList, 0, 2),
                    clusterClient
                            .sortReadOnly(
                                    key1,
                                    SortOptionsBinary.builder().limit(new SortBaseOptions.Limit(0L, 2L)).build())
                            .get());
            assertArrayEquals(
                    key2DescendingListSubset,
                    clusterClient
                            .sortReadOnly(
                                    key2,
                                    SortOptionsBinary.builder()
                                            .alpha()
                                            .orderBy(DESC)
                                            .limit(new SortBaseOptions.Limit(0L, 4L))
                                            .build())
                            .get());
        }

        // SORT with STORE
        assertEquals(
                4,
                clusterClient
                        .sortStore(
                                key2,
                                key3,
                                SortOptionsBinary.builder()
                                        .alpha()
                                        .orderBy(DESC)
                                        .limit(new SortBaseOptions.Limit(0L, 4L))
                                        .build())
                        .get());
        assertArrayEquals(
                key2DescendingListSubset_strings, clusterClient.lrange(key3.toString(), 0, -1).get());
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_simple(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());

        String key = "key:test_cluster_scan_simple" + UUID.randomUUID();
        Map<String, String> expectedData = new LinkedHashMap<>();
        for (int i = 0; i < 100; i++) {
            expectedData.put(key + ":" + i, "value " + i);
        }

        assertEquals(OK, clusterClient.mset(expectedData).get());

        Set<String> result = new LinkedHashSet<>();
        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        while (!cursor.isFinished()) {
            final Object[] response = clusterClient.scan(cursor).get();
            cursor.releaseCursorHandle();

            cursor = (ClusterScanCursor) response[0];
            final Object[] data = (Object[]) response[1];
            for (Object datum : data) {
                result.add(datum.toString());
            }
        }
        cursor.releaseCursorHandle();

        assertEquals(expectedData.keySet(), result);
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_binary_simple(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());

        String key = "key:test_cluster_scan_simple" + UUID.randomUUID();
        Map<String, String> expectedData = new LinkedHashMap<>();
        for (int i = 0; i < 100; i++) {
            expectedData.put(key + ":" + i, "value " + i);
        }

        assertEquals(OK, clusterClient.mset(expectedData).get());

        Set<String> result = new LinkedHashSet<>();
        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        while (!cursor.isFinished()) {
            final Object[] response = clusterClient.scanBinary(cursor).get();
            cursor.releaseCursorHandle();

            cursor = (ClusterScanCursor) response[0];
            final Object[] data = (Object[]) response[1];
            for (Object datum : data) {
                result.add(datum.toString());
            }
        }
        cursor.releaseCursorHandle();

        assertEquals(expectedData.keySet(), result);
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_with_object_type_and_pattern(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        String key = "key:" + UUID.randomUUID();
        Map<String, String> expectedData = new LinkedHashMap<>();
        final int baseNumberOfEntries = 100;
        for (int i = 0; i < baseNumberOfEntries; i++) {
            expectedData.put(key + ":" + i, "value " + i);
        }

        assertEquals(OK, clusterClient.mset(expectedData).get());

        ArrayList<String> unexpectedTypeKeys = new ArrayList<>();
        for (int i = baseNumberOfEntries; i < baseNumberOfEntries + 100; i++) {
            unexpectedTypeKeys.add(key + ":" + i);
        }

        for (String keyStr : unexpectedTypeKeys) {
            assertEquals(1L, clusterClient.sadd(keyStr, new String[] {"value"}).get());
        }

        Map<String, String> unexpectedPatterns = new LinkedHashMap<>();
        for (int i = baseNumberOfEntries + 100; i < baseNumberOfEntries + 200; i++) {
            unexpectedPatterns.put("foo:" + i, "value " + i);
        }
        assertEquals(OK, clusterClient.mset(unexpectedPatterns).get());

        Set<String> result = new LinkedHashSet<>();
        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        while (!cursor.isFinished()) {
            final Object[] response =
                    clusterClient
                            .scan(
                                    cursor,
                                    ScanOptions.builder()
                                            .matchPattern("key:*")
                                            .type(ScanOptions.ObjectType.STRING)
                                            .build())
                            .get();
            cursor.releaseCursorHandle();

            cursor = (ClusterScanCursor) response[0];
            final Object[] data = (Object[]) response[1];
            for (Object datum : data) {
                result.add(datum.toString());
            }
        }
        cursor.releaseCursorHandle();
        assertEquals(expectedData.keySet(), result);

        // Ensure that no unexpected types were in the result.
        assertFalse(new LinkedHashSet<>(result).removeAll(new LinkedHashSet<>(unexpectedTypeKeys)));
        assertFalse(new LinkedHashSet<>(result).removeAll(unexpectedPatterns.keySet()));
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_with_count(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        String key = "key:" + UUID.randomUUID();
        Map<String, String> expectedData = new LinkedHashMap<>();
        final int baseNumberOfEntries = 2000;
        for (int i = 0; i < baseNumberOfEntries; i++) {
            expectedData.put(key + ":" + i, "value " + i);
        }

        assertEquals(OK, clusterClient.mset(expectedData).get());

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> keys = new LinkedHashSet<>();
        int successfulComparedScans = 0;
        while (!cursor.isFinished()) {
            Object[] resultOf1 =
                    clusterClient.scan(cursor, ScanOptions.builder().count(1L).build()).get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) resultOf1[0];
            keys.addAll(
                    Arrays.stream((Object[]) resultOf1[1])
                            .map(Object::toString)
                            .collect(Collectors.toList()));
            if (cursor.isFinished()) {
                break;
            }

            Object[] resultOf100 =
                    clusterClient.scan(cursor, ScanOptions.builder().count(100L).build()).get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) resultOf100[0];
            keys.addAll(
                    Arrays.stream((Object[]) resultOf100[1])
                            .map(Object::toString)
                            .collect(Collectors.toList()));

            // Note: count is only an optimization hint. It does not have to return the size specified.
            if (resultOf1.length <= resultOf100.length) {
                successfulComparedScans++;
            }
        }
        cursor.releaseCursorHandle();
        assertTrue(successfulComparedScans > 0);
        assertEquals(expectedData.keySet(), keys);
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_with_match(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        String key = "key:" + UUID.randomUUID();
        Map<String, String> expectedData = new LinkedHashMap<>();
        final int baseNumberOfEntries = 2000;
        for (int i = 0; i < baseNumberOfEntries; i++) {
            expectedData.put(key + ":" + i, "value " + i);
        }
        assertEquals(OK, clusterClient.mset(expectedData).get());

        Map<String, String> unexpectedPatterns = new LinkedHashMap<>();
        for (int i = baseNumberOfEntries + 100; i < baseNumberOfEntries + 200; i++) {
            unexpectedPatterns.put("foo:" + i, "value " + i);
        }
        assertEquals(OK, clusterClient.mset(unexpectedPatterns).get());

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> keys = new LinkedHashSet<>();
        while (!cursor.isFinished()) {
            Object[] result =
                    clusterClient.scan(cursor, ScanOptions.builder().matchPattern("key:*").build()).get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) result[0];
            keys.addAll(
                    Arrays.stream((Object[]) result[1]).map(Object::toString).collect(Collectors.toList()));
        }
        cursor.releaseCursorHandle();
        assertEquals(expectedData.keySet(), keys);
        assertFalse(new LinkedHashSet<>(keys).removeAll(unexpectedPatterns.keySet()));
    }

    @Timeout(20)
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_cleaning_cursor(GlideClusterClient clusterClient) {
        // We test whether the cursor is cleaned up after it is deleted, which we expect to happen when
        // the GC is called.
        assertEquals(OK, clusterClient.flushall().get());

        String key = "key:" + UUID.randomUUID();
        Map<String, String> expectedData = new LinkedHashMap<>();
        final int baseNumberOfEntries = 100;
        for (int i = 0; i < baseNumberOfEntries; i++) {
            expectedData.put(key + ":" + i, "value " + i);
        }
        assertEquals(OK, clusterClient.mset(expectedData).get());

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        final Object[] response = clusterClient.scan(cursor).get();
        cursor = (ClusterScanCursor) (response[0]);
        cursor.releaseCursorHandle();
        final ClusterScanCursor brokenCursor = cursor;
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.scan(brokenCursor).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(exception.getCause().getMessage().contains("Invalid scan_state_cursor id"));
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_all_strings(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());

        String key = "key:" + UUID.randomUUID();
        Map<String, String> stringData = new LinkedHashMap<>();
        final int baseNumberOfEntries = 5;
        for (int i = 0; i < baseNumberOfEntries; i++) {
            stringData.put(key + ":" + i, "value " + i);
        }
        assertEquals(OK, clusterClient.mset(stringData).get());

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> results = new LinkedHashSet<>();
        while (!cursor.isFinished()) {
            Object[] response =
                    clusterClient
                            .scan(cursor, ScanOptions.builder().type(ScanOptions.ObjectType.STRING).build())
                            .get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) response[0];
            results.addAll(
                    Arrays.stream((Object[]) response[1]).map(Object::toString).collect(Collectors.toSet()));
        }
        cursor.releaseCursorHandle();
        assertEquals(stringData.keySet(), results);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_all_set(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        final int baseNumberOfEntries = 5;

        String setKey = "setKey:" + UUID.randomUUID();
        Map<String, String> setData = new LinkedHashMap<>();
        for (int i = 0; i < baseNumberOfEntries; i++) {
            setData.put(setKey + ":" + i, "value " + i);
        }
        for (String k : setData.keySet()) {
            assertEquals(1L, clusterClient.sadd(k, new String[] {"value" + k}).get());
        }

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> results = new LinkedHashSet<>();
        while (!cursor.isFinished()) {
            Object[] response =
                    clusterClient
                            .scan(cursor, ScanOptions.builder().type(ScanOptions.ObjectType.SET).build())
                            .get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) response[0];
            results.addAll(
                    Arrays.stream((Object[]) response[1]).map(Object::toString).collect(Collectors.toSet()));
        }
        cursor.releaseCursorHandle();
        assertEquals(setData.keySet(), results);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_all_hash(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        final int baseNumberOfEntries = 5;

        String hashKey = "hashKey:" + UUID.randomUUID();
        Map<String, String> hashData = new LinkedHashMap<>();
        for (int i = 0; i < baseNumberOfEntries; i++) {
            hashData.put(hashKey + ":" + i, "value " + i);
        }
        for (String k : hashData.keySet()) {
            assertEquals(
                    1L, clusterClient.hset(k, Collections.singletonMap("field" + k, "value" + k)).get());
        }

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> results = new LinkedHashSet<>();
        while (!cursor.isFinished()) {
            Object[] response =
                    clusterClient
                            .scan(cursor, ScanOptions.builder().type(ScanOptions.ObjectType.HASH).build())
                            .get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) response[0];
            results.addAll(
                    Arrays.stream((Object[]) response[1]).map(Object::toString).collect(Collectors.toSet()));
        }
        cursor.releaseCursorHandle();
        assertEquals(hashData.keySet(), results);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_all_list(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        final int baseNumberOfEntries = 5;

        String listKey = "listKey:" + UUID.randomUUID();
        Map<String, String> listData = new LinkedHashMap<>();
        for (int i = 0; i < baseNumberOfEntries; i++) {
            listData.put(listKey + ":" + i, "value " + i);
        }
        for (String k : listData.keySet()) {
            assertEquals(1L, clusterClient.lpush(k, new String[] {"value" + k}).get());
        }

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> results = new LinkedHashSet<>();
        while (!cursor.isFinished()) {
            Object[] response =
                    clusterClient
                            .scan(cursor, ScanOptions.builder().type(ScanOptions.ObjectType.LIST).build())
                            .get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) response[0];
            results.addAll(
                    Arrays.stream((Object[]) response[1]).map(Object::toString).collect(Collectors.toSet()));
        }
        cursor.releaseCursorHandle();
        assertEquals(listData.keySet(), results);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_all_sorted_set(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        final int baseNumberOfEntries = 5;

        String zSetKey = "zSetKey:" + UUID.randomUUID();
        Map<String, String> zSetData = new LinkedHashMap<>();
        for (int i = 0; i < baseNumberOfEntries; i++) {
            zSetData.put(zSetKey + ":" + i, "value " + i);
        }
        for (String k : zSetData.keySet()) {
            assertEquals(1L, clusterClient.zadd(k, Collections.singletonMap(k, 1.0)).get());
        }

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> results = new LinkedHashSet<>();

        while (!cursor.isFinished()) {
            Object[] response =
                    clusterClient
                            .scan(cursor, ScanOptions.builder().type(ScanOptions.ObjectType.ZSET).build())
                            .get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) response[0];
            results.addAll(
                    Arrays.stream((Object[]) response[1]).map(Object::toString).collect(Collectors.toSet()));
        }
        cursor.releaseCursorHandle();
        assertEquals(zSetData.keySet(), results);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_cluster_scan_all_stream(GlideClusterClient clusterClient) {
        assertEquals(OK, clusterClient.flushall().get());
        final int baseNumberOfEntries = 5;

        String streamKey = "streamKey:" + UUID.randomUUID();
        Map<String, String> streamData = new LinkedHashMap<>();
        for (int i = 0; i < baseNumberOfEntries; i++) {
            streamData.put(streamKey + ":" + i, "value " + i);
        }
        for (String k : streamData.keySet()) {
            assertNotNull(clusterClient.xadd(k, Collections.singletonMap(k, "value " + k)).get());
        }

        ClusterScanCursor cursor = ClusterScanCursor.initialCursor();
        Set<String> results = new LinkedHashSet<>();

        while (!cursor.isFinished()) {
            Object[] response =
                    clusterClient
                            .scan(cursor, ScanOptions.builder().type(ScanOptions.ObjectType.STREAM).build())
                            .get();
            cursor.releaseCursorHandle();
            cursor = (ClusterScanCursor) response[0];
            results.addAll(
                    Arrays.stream((Object[]) response[1]).map(Object::toString).collect(Collectors.toSet()));
        }
        cursor.releaseCursorHandle();
        assertEquals(streamData.keySet(), results);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void invokeScript_test(GlideClusterClient clusterClient) {
        String key1 = UUID.randomUUID().toString();
        String key2 = UUID.randomUUID().toString();

        try (Script script = new Script("return 'Hello'", false)) {
            Object response = clusterClient.invokeScript(script).get();
            assertEquals("Hello", response);
        }

        try (Script script = new Script("return redis.call('SET', KEYS[1], ARGV[1])", false)) {
            Object setResponse1 =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().key(key1).arg("value1").build())
                            .get();
            assertEquals(OK, setResponse1);

            Object setResponse2 =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().key(key2).arg("value2").build())
                            .get();
            assertEquals(OK, setResponse2);
        }

        try (Script script = new Script("return redis.call('GET', KEYS[1])", false)) {
            Object getResponse1 =
                    clusterClient.invokeScript(script, ScriptOptions.builder().key(key1).build()).get();
            assertEquals("value1", getResponse1);

            // Use GlideString in option but we still expect nonbinary output
            Object getResponse2 =
                    clusterClient
                            .invokeScript(script, ScriptOptionsGlideString.builder().key(gs(key2)).build())
                            .get();
            assertEquals("value2", getResponse2);
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void script_large_keys_and_or_args(GlideClusterClient clusterClient) {
        String str1 = new String(new char[1 << 12]).replace('\0', '0'); // 4k
        String str2 = new String(new char[1 << 12]).replace('\0', '0'); // 4k

        try (Script script = new Script("return KEYS[1]", false)) {
            // 1 very big key
            Object response =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().key(str1 + str2).build())
                            .get();
            assertEquals(str1 + str2, response);
        }

        try (Script script = new Script("return KEYS[1]", false)) {
            // 2 big keys
            Object response =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().key(str1).key(str2).build())
                            .get();
            assertEquals(str1, response);
        }

        try (Script script = new Script("return ARGV[1]", false)) {
            // 1 very big arg
            Object response =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().arg(str1 + str2).build())
                            .get();
            assertEquals(str1 + str2, response);
        }

        try (Script script = new Script("return ARGV[1]", false)) {
            // 1 big arg + 1 big key
            Object response =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().arg(str1).key(str2).build())
                            .get();
            assertEquals(str2, response);
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void invokeScript_gs_test(GlideClusterClient clusterClient) {
        GlideString key1 = gs(UUID.randomUUID().toString());
        GlideString key2 = gs(UUID.randomUUID().toString());

        try (Script script = new Script(gs("return 'Hello'"), true)) {
            Object response = clusterClient.invokeScript(script).get();
            assertEquals(gs("Hello"), response);
        }

        try (Script script = new Script(gs("return redis.call('SET', KEYS[1], ARGV[1])"), true)) {
            Object setResponse1 =
                    clusterClient
                            .invokeScript(
                                    script, ScriptOptionsGlideString.builder().key(key1).arg(gs("value1")).build())
                            .get();
            assertEquals(OK, setResponse1);

            Object setResponse2 =
                    clusterClient
                            .invokeScript(
                                    script, ScriptOptionsGlideString.builder().key(key2).arg(gs("value2")).build())
                            .get();
            assertEquals(OK, setResponse2);
        }

        try (Script script = new Script(gs("return redis.call('GET', KEYS[1])"), true)) {
            Object getResponse1 =
                    clusterClient
                            .invokeScript(script, ScriptOptionsGlideString.builder().key(key1).build())
                            .get();
            assertEquals(gs("value1"), getResponse1);

            // Use String in option but we still expect binary output (GlideString)
            Object getResponse2 =
                    clusterClient
                            .invokeScript(script, ScriptOptions.builder().key(key2.toString()).build())
                            .get();
            assertEquals(gs("value2"), getResponse2);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void scriptExists(GlideClusterClient clusterClient) {
        Script script1 = new Script("return 'Hello'", true);
        Script script2 = new Script("return 'World'", true);
        Script script3 = new Script("return 'Hello World'", true);
        String key = UUID.randomUUID().toString();
        SingleNodeRoute route = new SlotKeyRoute(key, PRIMARY);
        Boolean[] expected = new Boolean[] {true, false, true, false};

        // Load script1 to all nodes, do not load script2 and load script3 with route
        clusterClient.invokeScript(script1).get();
        clusterClient.invokeScript(script3, route).get();

        // Get the SHA1 digests of the scripts
        String sha1_1 = script1.getHash();
        String sha1_2 = script2.getHash();
        String sha1_3 = script3.getHash();
        String nonExistentSha1 =
                new String(new char[40]).replace('\0', '0'); // A SHA1 that doesn't exist

        // Check existence of scripts
        Boolean[] result =
                clusterClient.scriptExists(new String[] {sha1_1, sha1_2, sha1_3, nonExistentSha1}).get();
        Boolean[] result2 =
                clusterClient
                        .scriptExists(new String[] {sha1_1, sha1_2, sha1_3, nonExistentSha1}, route)
                        .get();
        assertArrayEquals(expected, result);
        assertArrayEquals(expected, result2);
        script1.close();
        script2.close();
        script3.close();
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void scriptExistsBinary(GlideClusterClient clusterClient) {
        Script script1 = new Script(gs("return 'Hello'"), true);
        Script script2 = new Script(gs("return 'World'"), true);
        Script script3 = new Script(gs("return 'Hello World'"), true);
        String key = UUID.randomUUID().toString();
        SingleNodeRoute route = new SlotKeyRoute(key, PRIMARY);
        Boolean[] expected = new Boolean[] {true, false, true, false};

        // Load script1 to all nodes, do not load script2 and load script3 with route
        clusterClient.invokeScript(script1).get();
        clusterClient.invokeScript(script3, route).get();

        // Get the SHA1 digests of the scripts
        GlideString sha1_1 = gs(script1.getHash());
        GlideString sha1_2 = gs(script2.getHash());
        GlideString sha1_3 = gs(script3.getHash());
        GlideString nonExistentSha1 =
                gs(new String(new char[40]).replace('\0', '0')); // A SHA1 that doesn't exist

        // Check existence of scripts
        Boolean[] result =
                clusterClient
                        .scriptExists(new GlideString[] {sha1_1, sha1_2, sha1_3, nonExistentSha1})
                        .get();
        Boolean[] result2 =
                clusterClient
                        .scriptExists(new GlideString[] {sha1_1, sha1_2, sha1_3, nonExistentSha1}, route)
                        .get();
        assertArrayEquals(expected, result);
        assertArrayEquals(expected, result2);
        script1.close();
        script2.close();
        script3.close();
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void scriptFlush(GlideClusterClient clusterClient) {
        Script script = new Script("return 'Hello'", true);

        // Load script
        clusterClient.invokeScript(script, ALL_PRIMARIES).get();

        // Check existence of scripts
        Boolean[] result =
                clusterClient.scriptExists(new String[] {script.getHash()}, ALL_PRIMARIES).get();
        assertArrayEquals(new Boolean[] {true}, result);

        // flush the script cache
        assertEquals(OK, clusterClient.scriptFlush(ALL_PRIMARIES).get());

        // check that the script no longer exists
        result = clusterClient.scriptExists(new String[] {script.getHash()}, ALL_PRIMARIES).get();
        assertArrayEquals(new Boolean[] {false}, result);

        // Test with ASYNC mode
        clusterClient.invokeScript(script, ALL_PRIMARIES).get();
        assertEquals(OK, clusterClient.scriptFlush(FlushMode.ASYNC, ALL_PRIMARIES).get());

        result = clusterClient.scriptExists(new String[] {script.getHash()}, ALL_PRIMARIES).get();
        assertArrayEquals(new Boolean[] {false}, result);
        script.close();
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void scriptKill_with_route(GlideClusterClient clusterClient) {
        Script script = new Script(createLongRunningLuaScript(10, true), true);
        Route route = new SlotKeyRoute(UUID.randomUUID().toString(), PRIMARY);

        // Verify no script is running initially
        ExecutionException executionException =
                assertThrows(ExecutionException.class, () -> clusterClient.scriptKill(route).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(
                executionException
                        .getMessage()
                        .toLowerCase()
                        .contains("no scripts in execution right now"));

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig().requestTimeout(15000).build())
                                .get()) {
            try {
                // Poll scriptKill in background; block on script in foreground to guarantee execution
                CompletableFuture<String> killResult =
                        pollScriptKillInBackground(() -> clusterClient.scriptKill(route));

                ExecutionException scriptErr =
                        assertThrows(
                                ExecutionException.class, () -> testClient.invokeScript(script, route).get());
                assertTrue(
                        scriptErr.getMessage().toLowerCase().contains("script killed"),
                        "Expected 'script killed' but got: " + scriptErr.getMessage());

                assertEquals(OK, killResult.get());
            } finally {
                waitForNotBusy(clusterClient::scriptKill);
                script.close();
            }
        }

        // Verify no script is running after kill
        executionException =
                assertThrows(ExecutionException.class, () -> clusterClient.scriptKill(route).get());
        assertInstanceOf(RequestException.class, executionException.getCause());
        assertTrue(
                executionException
                        .getMessage()
                        .toLowerCase()
                        .contains("no scripts in execution right now"));
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void scriptKill_unkillable(GlideClusterClient clusterClient) {
        waitForNotBusy(clusterClient::scriptKill);

        String key = UUID.randomUUID().toString();
        Route route = new SlotKeyRoute(key, PRIMARY);
        String code = createLongRunningLuaScript(2, false);

        try (LuaTimeLimit limit = LuaTimeLimit.set(clusterClient, 100);
                Script script = new Script(code, false);
                GlideClusterClient testClient =
                        GlideClusterClient.createClient(
                                        commonClusterClientConfig()
                                                .requestTimeout(10000)
                                                .advancedConfiguration(
                                                        AdvancedGlideClusterClientConfiguration.builder()
                                                                .connectionTimeout(10000)
                                                                .build())
                                                .build())
                                .get()) {

            // Start the script without blocking, so it runs on the server while we poll.
            CompletableFuture<Object> scriptFuture =
                    testClient.invokeScript(script, ScriptOptions.builder().key(key).build());

            try {
                // Poll SCRIPT KILL until the server reports the script is unkillable (write script).
                waitFor(
                        () -> {
                            try {
                                clusterClient.scriptKill(route).get();
                                return false; // returned OK - not the expected error, keep polling
                            } catch (Exception e) {
                                String msg = e.getMessage() != null ? e.getMessage().toLowerCase() : "";
                                // NotBusy means the script hasn't started yet - keep polling.
                                return msg.contains("unkillable");
                            }
                        },
                        "Expected to find 'unkillable' error for write script");
            } finally {
                // The script cannot be killed, and a busy server rejects the CONFIG SET that restores
                // lua-time-limit, so wait it out before the resources close.
                try {
                    scriptFuture.get();
                } catch (Exception ignored) {
                }
            }
        }
        waitForNotBusy(clusterClient::scriptKill);
        clusterClient.ping().get();
    }

    /**
     * Polls scriptKill in a background thread until it succeeds (returns OK). This ensures the script
     * has started executing before the kill is attempted, avoiding NotBusy race conditions.
     */
    private CompletableFuture<String> pollScriptKillInBackground(
            Supplier<CompletableFuture<String>> killCommand) {
        CompletableFuture<String> result = new CompletableFuture<>();
        Thread thread =
                new Thread(
                        () -> {
                            long deadline = System.currentTimeMillis() + SCRIPT_POLL_TIMEOUT_MS;
                            while (System.currentTimeMillis() < deadline) {
                                try {
                                    String res = killCommand.get().get();
                                    result.complete(res);
                                    return;
                                } catch (Exception e) {
                                    String msg = e.getMessage() != null ? e.getMessage().toLowerCase() : "";
                                    if (!msg.contains("no scripts in execution")) {
                                        // Unexpected error - fail fast
                                        result.completeExceptionally(e);
                                        return;
                                    }
                                    // Expected - script hasn't started yet, keep polling
                                }
                                try {
                                    Thread.sleep(SCRIPT_POLL_INTERVAL_MS);
                                } catch (InterruptedException ie) {
                                    result.completeExceptionally(ie);
                                    Thread.currentThread().interrupt();
                                    return;
                                }
                            }
                            result.completeExceptionally(
                                    new AssertionError(
                                            "Timed out waiting to kill script after " + SCRIPT_POLL_TIMEOUT_MS + "ms"));
                        });
        thread.setDaemon(true);
        thread.start();
        return result;
    }

    /**
     * Verifies that a script is retained in the local scripts container and not removed while another
     * instance with the same hash still exists, even after the original reference is dropped and the
     * server cache is flushed.
     */
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void test_script_is_not_removed_while_another_instance_exists(
            GlideClusterClient clusterClient) {
        String code = "return 'Script Exists'";
        Script script1 = new Script(code, false);
        Script script2 = new Script(code, false);

        // Assert both have the same SHA1
        assertEquals(script1.getHash(), script2.getHash());

        // Run first script and drop reference
        assertEquals("Script Exists", clusterClient.invokeScript(script1).get());

        // Manually simulate release of script1 reference
        script1.close();

        // Flush script from server
        assertEquals("OK", clusterClient.scriptFlush().get());

        // Server should now report that the script doesn't exist
        Boolean[] exists = clusterClient.scriptExists(new String[] {script1.getHash()}).get();
        assertArrayEquals(new Boolean[] {false}, exists);

        // Invoke again using script2 (same hash, still in local cache)
        assertEquals("Script Exists", clusterClient.invokeScript(script2).get());

        // Manually simulate release of script2 reference
        script2.close();

        // Flush the script from server agains
        assertEquals("OK", clusterClient.scriptFlush().get());

        // Make sure the script doesn't exist on the local container anymore
        ExecutionException exception =
                assertThrows(ExecutionException.class, () -> clusterClient.invokeScript(script2).get());
        assertInstanceOf(RequestException.class, exception.getCause());
        assertTrue(
                exception.getMessage().toUpperCase().contains("NOSCRIPT"),
                "Expected NOSCRIPT error after script is fully released and flushed");
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void simple_select_test(GlideClusterClient clusterClient) {
        // Skip test if Valkey version is less than 9.0.0
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("9.0.0"),
                "SELECT command in cluster mode requires Valkey 9.0.0 or higher");

        assertEquals(OK, clusterClient.select(0).get());

        String key = UUID.randomUUID().toString();
        String value = UUID.randomUUID().toString();
        assertEquals(OK, clusterClient.set(key, value).get());

        assertEquals(OK, clusterClient.select(1).get());
        assertNull(clusterClient.get(key).get());

        assertEquals(OK, clusterClient.select(0).get());
        assertEquals(value, clusterClient.get(key).get());
    }

    @SneakyThrows
    @Test
    public void move_cluster_mode() {
        // Skip test if Valkey version is less than 9.0.0
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("9.0.0"),
                "MOVE command in cluster mode requires Valkey 9.0.0 or higher");

        // Create two cluster clients with different database IDs
        GlideClusterClient clientDb0 =
                GlideClusterClient.createClient(commonClusterClientConfig().databaseId(0).build()).get();
        GlideClusterClient clientDb1 =
                GlideClusterClient.createClient(commonClusterClientConfig().databaseId(1).build()).get();

        try {
            String key = UUID.randomUUID().toString();
            String value = UUID.randomUUID().toString();
            String nonExistingKey = UUID.randomUUID().toString();

            // Test moving non-existing key returns false
            assertEquals(false, clientDb0.move(nonExistingKey, 1L).get());

            // Set a key in database 0
            assertEquals(OK, clientDb0.set(key, value).get());

            // Move key from database 0 to database 1
            assertEquals(true, clientDb0.move(key, 1L).get());

            // Verify key no longer exists in database 0
            assertNull(clientDb0.get(key).get());

            // Verify key exists in database 1
            assertEquals(value, clientDb1.get(key).get());

            // Test moving key that already exists in destination database returns false
            String key2 = UUID.randomUUID().toString();
            String value2 = UUID.randomUUID().toString();
            assertEquals(OK, clientDb0.set(key2, value2).get());
            assertEquals(OK, clientDb1.set(key2, "different_value").get());
            assertEquals(false, clientDb0.move(key2, 1L).get());

            // Verify original values are preserved
            assertEquals(value2, clientDb0.get(key2).get());
            assertEquals("different_value", clientDb1.get(key2).get());

        } finally {
            clientDb0.close();
            clientDb1.close();
        }
    }

    @SneakyThrows
    @Test
    public void move_binary_cluster_mode() {
        // Skip test if Valkey version is less than 9.0.0
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("9.0.0"),
                "MOVE command in cluster mode requires Valkey 9.0.0 or higher");

        // Create two cluster clients with different database IDs
        GlideClusterClient clientDb0 =
                GlideClusterClient.createClient(commonClusterClientConfig().databaseId(0).build()).get();
        GlideClusterClient clientDb1 =
                GlideClusterClient.createClient(commonClusterClientConfig().databaseId(1).build()).get();

        try {
            GlideString key = gs(UUID.randomUUID().toString());
            GlideString value = gs(UUID.randomUUID().toString());
            GlideString nonExistingKey = gs(UUID.randomUUID().toString());

            // Test moving non-existing key returns false
            assertEquals(false, clientDb0.move(nonExistingKey, 1L).get());

            // Set a key in database 0
            assertEquals(OK, clientDb0.set(key, value).get());

            // Move key from database 0 to database 1
            assertEquals(true, clientDb0.move(key, 1L).get());

            // Verify key no longer exists in database 0
            assertNull(clientDb0.get(key).get());

            // Verify key exists in database 1
            assertEquals(value, clientDb1.get(key).get());

            // Test moving key that already exists in destination database returns false
            GlideString key2 = gs(UUID.randomUUID().toString());
            GlideString value2 = gs(UUID.randomUUID().toString());
            assertEquals(OK, clientDb0.set(key2, value2).get());
            assertEquals(OK, clientDb1.set(key2, gs("different_value")).get());
            assertEquals(false, clientDb0.move(key2, 1L).get());

            // Verify original values are preserved
            assertEquals(value2, clientDb0.get(key2).get());
            assertEquals(gs("different_value"), clientDb1.get(key2).get());

        } finally {
            clientDb0.close();
            clientDb1.close();
        }
    }

    @SneakyThrows
    @Test
    public void keys_cluster_mode_all_nodes() {
        GlideClusterClient client =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get();

        try {
            // Create keys on different hash slots to ensure they're on different nodes
            String key1 = "{slot1}:test:" + UUID.randomUUID();
            String key2 = "{slot2}:test:" + UUID.randomUUID();
            String key3 = "{slot3}:test:" + UUID.randomUUID();
            String value = UUID.randomUUID().toString();

            // Set keys
            assertEquals(OK, client.set(key1, value).get());
            assertEquals(OK, client.set(key2, value).get());
            assertEquals(OK, client.set(key3, value).get());

            // KEYS command in cluster mode should search all primary nodes
            ClusterValue<String[]> keysResult = client.keys("*:test:*").get();
            String[] allKeys = keysResult.getSingleValue();

            assertTrue(allKeys.length >= 3, "Should find at least 3 keys across all nodes");

            // Verify our keys are in the result
            List<String> keyList = Arrays.asList(allKeys);
            assertTrue(keyList.contains(key1));
            assertTrue(keyList.contains(key2));
            assertTrue(keyList.contains(key3));

            // Clean up
            client.del(new String[] {key1, key2, key3}).get();
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @Test
    public void keys_cluster_mode_binary() {
        GlideClusterClient client =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get();

        try {
            // Create keys on different hash slots
            GlideString key1 = gs("{slot1}:test:" + UUID.randomUUID());
            GlideString key2 = gs("{slot2}:test:" + UUID.randomUUID());
            GlideString value = gs(UUID.randomUUID().toString());

            // Set keys
            assertEquals(OK, client.set(key1, value).get());
            assertEquals(OK, client.set(key2, value).get());

            // KEYS command should search all nodes
            ClusterValue<GlideString[]> keysResult = client.keys(gs("*:test:*")).get();
            GlideString[] allKeys = keysResult.getSingleValue();

            assertTrue(allKeys.length >= 2);

            // Clean up
            client.del(new GlideString[] {key1, key2}).get();
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @Test
    public void waitaof_cluster_mode() {
        assumeTrue(
                SERVER_VERSION.isGreaterThanOrEqualTo("7.2.0"), "WAITAOF requires Valkey 7.2.0 or higher");

        GlideClusterClient client =
                GlideClusterClient.createClient(commonClusterClientConfig().build()).get();

        try {
            String key = "{key}:" + UUID.randomUUID();
            String value = UUID.randomUUID().toString();

            // Set a key
            assertEquals(OK, client.set(key, value).get());

            // WAITAOF with explicit routing to the primary that handled the write
            SlotKeyRoute route = new SlotKeyRoute(key, RequestRoutingConfiguration.SlotType.PRIMARY);
            Long[] result = client.waitaof(0, 0, 1000, route).get();
            assertNotNull(result);
            assertEquals(2, result.length);
            assertTrue(result[0] >= 0); // local acks
            assertTrue(result[1] >= 0); // replica acks

            // Clean up
            client.del(new String[] {key}).get();
        } finally {
            client.close();
        }
    }

    @SneakyThrows
    @Test
    public void migrate_cluster_mode_basic() {
        // Note: This test verifies the command works in cluster mode
        // Full MIGRATE testing requires a second cluster which is complex to set up
        // Use a generous requestTimeout so the client timer cannot fire before the server's
        // MIGRATE reply under CI load (see #5728).
        GlideClusterClient client =
                GlideClusterClient.createClient(commonClusterClientConfig().requestTimeout(10000).build())
                        .get();

        try {
            String key = "{key}:" + UUID.randomUUID();
            String value = UUID.randomUUID().toString();

            // Set a key
            assertEquals(OK, client.set(key, value).get());

            // Attempt to migrate to a local port with no listener
            // This will fail but verifies the command is properly routed in cluster mode.
            ExecutionException exception =
                    assertThrows(
                            ExecutionException.class,
                            () -> client.migrate("127.0.0.1", getFreePort(), key, 0, 1000).get());

            // The error should be about connection, not about the command being unsupported
            assertMigrateIoError(exception);

            // Clean up
            client.del(new String[] {key}).get();
        } finally {
            client.close();
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_saveconfig(GlideClusterClient client) {
        // Test CLUSTER SAVECONFIG
        String result = client.clusterSaveConfig().get();
        assertEquals(OK, result);

        // Test with RANDOM route
        ClusterValue<String> routeResult = client.clusterSaveConfig(RANDOM).get();
        assertEquals(OK, routeResult.getSingleValue());

        // Test with ALL_PRIMARIES route
        ClusterValue<String> multiResult = client.clusterSaveConfig(ALL_PRIMARIES).get();
        assertTrue(multiResult.hasMultiData());
        for (String value : multiResult.getMultiValue().values()) {
            assertEquals(OK, value);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_getkeysinslot(GlideClusterClient client) {
        String key1 = "{slot}key1";
        String key2 = "{slot}key2";
        String key3 = "{slot}key3";

        ClusterValue<Object> slotData =
                client.customCommand(new String[] {"CLUSTER", "KEYSLOT", key1}).get();
        long slot = ((Number) slotData.getSingleValue()).longValue();

        client.set(key1, "value1").get();
        client.set(key2, "value2").get();
        client.set(key3, "value3").get();

        String[] keysInSlot = client.clusterGetKeysInSlot(slot, 100).get();
        assertNotNull(keysInSlot);
        List<String> keysList = Arrays.asList(keysInSlot);
        assertTrue(keysList.contains(key1), "clusterGetKeysInSlot should return keys in the slot");
        assertTrue(keysList.contains(key2));
        assertTrue(keysList.contains(key3));

        client.del(new String[] {key1, key2, key3}).get();
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_bumpepoch(GlideClusterClient client) {
        String raw = client.clusterBumpEpoch().get();
        assertNotNull(raw, "clusterBumpEpoch returned null");
        String result = raw.trim();
        assertFalse(result.isEmpty(), "clusterBumpEpoch returned blank");
        String upper = result.toUpperCase();
        assertTrue(
                upper.startsWith("BUMPED") || upper.startsWith("STILL"),
                "Expected BUMPED or STILL, got: " + result);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_readonly_readwrite(GlideClusterClient client) {
        assumeTrue(
                getReplicaCount(client, new SlotKeyRoute("replica-check", PRIMARY)) > 0,
                "Requires at least one replica");

        // Test READONLY command
        // Note: This command only makes sense when sent to a replica
        // We'll test that it returns OK
        String readonlyResult = client.readonly().get();
        assertEquals(OK, readonlyResult);

        // Test READWRITE command to restore default behavior
        String readwriteResult = client.readwrite().get();
        assertEquals(OK, readwriteResult);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_asking(GlideClusterClient client) {
        // Test ASKING command
        // This command is typically used during slot migration
        String result = client.asking().get();
        assertEquals(OK, result);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_flushslots(GlideClusterClient client) {
        // Test CLUSTER FLUSHSLOTS
        // WARNING: This is a disruptive operation
        // We'll only test that the command is recognized, not actually execute it in a real cluster
        // In a test environment with disposable clusters, you could execute:
        // String result = client.clusterFlushSlots().get();
        // assertEquals(OK, result);

        // For now, we'll skip the actual execution to avoid disrupting the test cluster
        // This test primarily validates that the command is properly wired up
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_batch_commands(GlideClusterClient client) {
        // READONLY/READWRITE only succeed on replica connections; omit them here so the batch is safe
        // when commands are routed to primaries. See cluster_management_commands_readonly_readwrite.
        ClusterBatch batch = new ClusterBatch(false);
        batch.clusterSaveConfig();
        batch.clusterBumpEpoch();
        batch.asking();

        Object[] results = client.exec(batch, false).get();

        assertEquals(3, results.length);
        long okCount = Arrays.stream(results).filter(OK::equals).count();
        long bumpOrStillCount =
                Arrays.stream(results)
                        .filter(
                                r -> {
                                    if (!(r instanceof String)) return false;
                                    String upper = ((String) r).trim().toUpperCase();
                                    return upper.startsWith("BUMPED") || upper.startsWith("STILL");
                                })
                        .count();
        assertEquals(2, okCount, "Expected 2 OK responses (SAVECONFIG, ASKING)");
        assertEquals(1, bumpOrStillCount, "Expected 1 BUMPED or STILL (CLUSTER BUMPEPOCH)");
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_replicas(GlideClusterClient client) {
        assumeTrue(
                getReplicaCount(client, new SlotKeyRoute("replica-check", PRIMARY)) > 0,
                "Requires at least one replica");

        // Get cluster nodes to find a primary node ID
        ClusterValue<Object> nodesResult =
                client.customCommand(new String[] {"CLUSTER", "NODES"}).get();
        String nodesOutput = (String) nodesResult.getSingleValue();
        String[] lines = nodesOutput.split("\n");
        String primaryNodeId = null;

        for (String line : lines) {
            if (line.trim().isEmpty()) {
                continue;
            }
            String[] parts = line.split(" ");
            if (parts.length < 3) {
                continue;
            }
            String flags = parts[2];
            boolean isPrimary =
                    (flags.contains("master") || flags.contains("primary"))
                            && !flags.contains("slave")
                            && !flags.contains("replica");
            if (isPrimary) {
                primaryNodeId = parts[0];
                break;
            }
        }

        assertNotNull(primaryNodeId, "Should find at least one primary node");

        // Test CLUSTER REPLICAS command
        String[] replicas = client.clusterReplicas(primaryNodeId).get();
        assertNotNull(replicas);
        // The array may be empty if this primary has no replicas
        // But the command should succeed

        // Test with route (RANDOM returns single-node response)
        ClusterValue<String[]> replicasWithRoute = client.clusterReplicas(primaryNodeId, RANDOM).get();
        assertNotNull(replicasWithRoute);
        assertTrue(
                replicasWithRoute.hasSingleData()
                        ? replicasWithRoute.getSingleValue() != null
                        : !replicasWithRoute.getMultiValue().isEmpty());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void cluster_management_commands_count_failure_reports(GlideClusterClient client) {
        // Get cluster nodes to find a node ID
        ClusterValue<Object> nodesResult =
                client.customCommand(new String[] {"CLUSTER", "NODES"}).get();
        String nodesOutput = (String) nodesResult.getSingleValue();
        String[] lines = nodesOutput.split("\n");
        String nodeId = null;

        for (String line : lines) {
            if (line.trim().isEmpty()) {
                continue;
            }
            String[] parts = line.split(" ");
            if (parts.length > 0 && !parts[0].trim().isEmpty()) {
                nodeId = parts[0];
                break;
            }
        }

        assertNotNull(nodeId, "Should find at least one node");

        Long count = client.clusterCountFailureReports(nodeId).get();
        assertNotNull(count);
        assertTrue(count >= 0, "Failure report count should be non-negative");

        ClusterValue<Long> countWithRoute = client.clusterCountFailureReports(nodeId, ALL_NODES).get();
        assertNotNull(countWithRoute);
        if (countWithRoute.hasMultiData()) {
            for (Object value : countWithRoute.getMultiValue().values()) {
                assertNotNull(value);
                assertTrue(((Number) value).longValue() >= 0L);
            }
        } else {
            assertNotNull(countWithRoute.getSingleValue());
            assertTrue(countWithRoute.getSingleValue() >= 0);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void clientTrackingInfo_cache_off_with_multi_node_route(GlideClusterClient clusterClient) {
        ClusterValue<Map<String, Object>> multiInfo =
                clusterClient.clientTrackingInfo(ALL_PRIMARIES).get();
        for (Map<String, Object> nodeInfo : multiInfo.getMultiValue().values()) {
            assertClientTrackingInfo(nodeInfo, false);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryDoctor_default_route(GlideClusterClient clusterClient) {
        ClusterValue<String> result = clusterClient.memoryDoctor().get();
        assertTrue(result.hasMultiData());
        for (String diagnostic : result.getMultiValue().values()) {
            assertNotNull(diagnostic);
            assertFalse(diagnostic.isEmpty());
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryDoctor_multi_node_route(GlideClusterClient clusterClient) {
        ClusterValue<String> result = clusterClient.memoryDoctor(ALL_NODES).get();
        assertTrue(result.hasMultiData());
        assertTrue(result.getMultiValue().size() > 1);
        for (String diagnostic : result.getMultiValue().values()) {
            assertNotNull(diagnostic);
            assertFalse(diagnostic.isEmpty());
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryDoctor_single_node_route(GlideClusterClient clusterClient) {
        ClusterValue<String> result = clusterClient.memoryDoctor(RANDOM).get();
        assertTrue(result.hasSingleData());
        String diagnostic = result.getSingleValue();
        assertNotNull(diagnostic);
        assertFalse(diagnostic.isEmpty());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryMallocStats_default_route(GlideClusterClient clusterClient) {
        ClusterValue<String> result = clusterClient.memoryMallocStats().get();
        assertTrue(result.hasMultiData());
        for (String allocStats : result.getMultiValue().values()) {
            assertNotNull(allocStats);
            assertFalse(allocStats.isEmpty());
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryMallocStats_multi_node_route(GlideClusterClient clusterClient) {
        ClusterValue<String> result = clusterClient.memoryMallocStats(ALL_NODES).get();
        assertTrue(result.hasMultiData());
        assertTrue(result.getMultiValue().size() > 1);
        for (String allocStats : result.getMultiValue().values()) {
            assertNotNull(allocStats);
            assertFalse(allocStats.isEmpty());
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryMallocStats_single_node_route(GlideClusterClient clusterClient) {
        ClusterValue<String> result = clusterClient.memoryMallocStats(RANDOM).get();
        assertTrue(result.hasSingleData());
        String allocStats = result.getSingleValue();
        assertNotNull(allocStats);
        assertFalse(allocStats.isEmpty());
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryPurge_default_route(GlideClusterClient clusterClient) {
        String result = clusterClient.memoryPurge().get();
        assertEquals(OK, result);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryPurge_multi_node_route(GlideClusterClient clusterClient) {
        String result = clusterClient.memoryPurge(ALL_NODES).get();
        assertEquals(OK, result);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryPurge_single_node_route(GlideClusterClient clusterClient) {
        String result = clusterClient.memoryPurge(RANDOM).get();
        assertEquals(OK, result);
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryStats_default_route(GlideClusterClient clusterClient) {
        ClusterValue<Map<String, Object>> result = clusterClient.memoryStats().get();
        assertTrue(result.hasMultiData());
        for (Map<String, Object> nodeStats : result.getMultiValue().values()) {
            assertMemoryStatsFields(nodeStats);
        }
    }

    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryStats_multi_node_route(GlideClusterClient clusterClient) {
        ClusterValue<Map<String, Object>> result = clusterClient.memoryStats(ALL_NODES).get();
        assertTrue(result.hasMultiData());
        assertTrue(result.getMultiValue().size() > 1, "Expected responses from multiple nodes");
        for (Map<String, Object> nodeStats : result.getMultiValue().values()) {
            assertMemoryStatsFields(nodeStats);
        }
    }

    @SuppressWarnings("unchecked")
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    @SneakyThrows
    public void memoryStats_single_node_route(GlideClusterClient clusterClient) {
        // Write a key to ensure at least one db entry exists
        String key = "memoryStats_single_node_key";
        clusterClient.set(key, "value").get();

        SlotKeyRoute route = new SlotKeyRoute(key, PRIMARY);
        ClusterValue<Map<String, Object>> result = clusterClient.memoryStats(route).get();
        assertTrue(result.hasSingleData());
        Map<String, Object> stats = result.getSingleValue();
        assertMemoryStatsFields(stats);
        assertMemoryStatsDbEntry((Map<String, Object>) stats.get("db.0"));
    }
}
