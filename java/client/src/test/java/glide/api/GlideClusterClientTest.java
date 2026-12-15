/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api;

import static command_request.CommandRequestOuterClass.RequestType.Asking;
import static command_request.CommandRequestOuterClass.RequestType.ClientGetName;
import static command_request.CommandRequestOuterClass.RequestType.ClientId;
import static command_request.CommandRequestOuterClass.RequestType.ClientPause;
import static command_request.CommandRequestOuterClass.RequestType.ClientTrackingInfo;
import static command_request.CommandRequestOuterClass.RequestType.ClientUnpause;
import static command_request.CommandRequestOuterClass.RequestType.ClusterBumpEpoch;
import static command_request.CommandRequestOuterClass.RequestType.ClusterCountFailureReports;
import static command_request.CommandRequestOuterClass.RequestType.ClusterFailover;
import static command_request.CommandRequestOuterClass.RequestType.ClusterFlushSlots;
import static command_request.CommandRequestOuterClass.RequestType.ClusterForget;
import static command_request.CommandRequestOuterClass.RequestType.ClusterGetKeysInSlot;
import static command_request.CommandRequestOuterClass.RequestType.ClusterMeet;
import static command_request.CommandRequestOuterClass.RequestType.ClusterReplicas;
import static command_request.CommandRequestOuterClass.RequestType.ClusterReplicate;
import static command_request.CommandRequestOuterClass.RequestType.ClusterReset;
import static command_request.CommandRequestOuterClass.RequestType.ClusterSaveConfig;
import static command_request.CommandRequestOuterClass.RequestType.ClusterSetConfigEpoch;
import static command_request.CommandRequestOuterClass.RequestType.ClusterSetslot;
import static command_request.CommandRequestOuterClass.RequestType.ConfigGet;
import static command_request.CommandRequestOuterClass.RequestType.ConfigResetStat;
import static command_request.CommandRequestOuterClass.RequestType.ConfigRewrite;
import static command_request.CommandRequestOuterClass.RequestType.ConfigSet;
import static command_request.CommandRequestOuterClass.RequestType.DBSize;
import static command_request.CommandRequestOuterClass.RequestType.Echo;
import static command_request.CommandRequestOuterClass.RequestType.FCall;
import static command_request.CommandRequestOuterClass.RequestType.FCallReadOnly;
import static command_request.CommandRequestOuterClass.RequestType.FlushAll;
import static command_request.CommandRequestOuterClass.RequestType.FlushDB;
import static command_request.CommandRequestOuterClass.RequestType.FunctionDelete;
import static command_request.CommandRequestOuterClass.RequestType.FunctionDump;
import static command_request.CommandRequestOuterClass.RequestType.FunctionFlush;
import static command_request.CommandRequestOuterClass.RequestType.FunctionKill;
import static command_request.CommandRequestOuterClass.RequestType.FunctionList;
import static command_request.CommandRequestOuterClass.RequestType.FunctionLoad;
import static command_request.CommandRequestOuterClass.RequestType.FunctionRestore;
import static command_request.CommandRequestOuterClass.RequestType.FunctionStats;
import static command_request.CommandRequestOuterClass.RequestType.Info;
import static command_request.CommandRequestOuterClass.RequestType.LastSave;
import static command_request.CommandRequestOuterClass.RequestType.LatencyHistory;
import static command_request.CommandRequestOuterClass.RequestType.LatencyLatest;
import static command_request.CommandRequestOuterClass.RequestType.LatencyReset;
import static command_request.CommandRequestOuterClass.RequestType.Lolwut;
import static command_request.CommandRequestOuterClass.RequestType.MemoryDoctor;
import static command_request.CommandRequestOuterClass.RequestType.MemoryMallocStats;
import static command_request.CommandRequestOuterClass.RequestType.MemoryPurge;
import static command_request.CommandRequestOuterClass.RequestType.MemoryStats;
import static command_request.CommandRequestOuterClass.RequestType.Ping;
import static command_request.CommandRequestOuterClass.RequestType.PubSubShardChannels;
import static command_request.CommandRequestOuterClass.RequestType.PubSubShardNumSub;
import static command_request.CommandRequestOuterClass.RequestType.RandomKey;
import static command_request.CommandRequestOuterClass.RequestType.ReadOnly;
import static command_request.CommandRequestOuterClass.RequestType.ReadWrite;
import static command_request.CommandRequestOuterClass.RequestType.SPublish;
import static command_request.CommandRequestOuterClass.RequestType.SSubscribeBlocking;
import static command_request.CommandRequestOuterClass.RequestType.SUnsubscribeBlocking;
import static command_request.CommandRequestOuterClass.RequestType.ScriptExists;
import static command_request.CommandRequestOuterClass.RequestType.ScriptFlush;
import static command_request.CommandRequestOuterClass.RequestType.ScriptKill;
import static command_request.CommandRequestOuterClass.RequestType.Sort;
import static command_request.CommandRequestOuterClass.RequestType.SortReadOnly;
import static command_request.CommandRequestOuterClass.RequestType.Time;
import static command_request.CommandRequestOuterClass.RequestType.UnWatch;
import static glide.api.BaseClient.OK;
import static glide.api.commands.ServerManagementCommands.VERSION_VALKEY_API;
import static glide.api.models.GlideString.gs;
import static glide.api.models.commands.FlushMode.ASYNC;
import static glide.api.models.commands.FlushMode.SYNC;
import static glide.api.models.commands.SortBaseOptions.ALPHA_COMMAND_STRING;
import static glide.api.models.commands.SortBaseOptions.LIMIT_COMMAND_STRING;
import static glide.api.models.commands.SortBaseOptions.OrderBy.DESC;
import static glide.api.models.commands.SortBaseOptions.STORE_COMMAND_STRING;
import static glide.api.models.commands.function.FunctionListOptions.LIBRARY_NAME_VALKEY_API;
import static glide.api.models.commands.function.FunctionListOptions.WITH_CODE_VALKEY_API;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_NODES;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_PRIMARIES;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleSingleNodeRoute.RANDOM;
import static glide.utils.Java8Utils.createList;
import static glide.utils.Java8Utils.createMap;
import static glide.utils.Java8Utils.createSet;
import static org.junit.jupiter.api.Assertions.assertAll;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.eq;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.when;

import command_request.CommandRequestOuterClass.RequestType;
import glide.api.models.ClusterBatch;
import glide.api.models.ClusterValue;
import glide.api.models.GlideString;
import glide.api.models.NodeResult;
import glide.api.models.Script;
import glide.api.models.commands.ClientPauseMode;
import glide.api.models.commands.FlushMode;
import glide.api.models.commands.InfoOptions.Section;
import glide.api.models.commands.ScriptArgOptions;
import glide.api.models.commands.ScriptArgOptionsGlideString;
import glide.api.models.commands.ScriptOptions;
import glide.api.models.commands.ScriptOptionsGlideString;
import glide.api.models.commands.SortBaseOptions.Limit;
import glide.api.models.commands.SortOptions;
import glide.api.models.commands.SortOptionsBinary;
import glide.api.models.commands.batch.ClusterBatchOptions;
import glide.api.models.commands.batch.ClusterBatchRetryStrategy;
import glide.api.models.commands.cluster.ClusterFailoverOptions;
import glide.api.models.commands.cluster.ClusterResetOptions;
import glide.api.models.commands.cluster.ClusterSetSlotOptions;
import glide.api.models.commands.function.FunctionLoadOptions;
import glide.api.models.commands.function.FunctionRestorePolicy;
import glide.api.models.commands.scan.ClusterScanCursor;
import glide.api.models.commands.scan.ScanOptions;
import glide.api.models.configuration.RequestRoutingConfiguration.Route;
import glide.api.models.configuration.RequestRoutingConfiguration.SingleNodeRoute;
import glide.api.models.exceptions.GlideException;
import glide.api.models.exceptions.TimeoutException;
import glide.managers.CommandManager;
import glide.managers.GlideExceptionCheckedFunction;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;
import java.util.EnumSet;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Optional;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import lombok.SneakyThrows;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import org.mockito.Mockito;
import response.ResponseOuterClass.ConstantResponse;
import response.ResponseOuterClass.Response;

public class GlideClusterClientTest {

    GlideClusterClient service;

    CommandManager commandManager;

    private final String[] TEST_ARGS = new String[0];

    private static final Map<String, Object> TRACKING_INFO;

    static {
        TRACKING_INFO = new HashMap<>();
        TRACKING_INFO.put("flags", new HashSet<>(Collections.singletonList("off")));
        TRACKING_INFO.put("redirect", -1L);
        TRACKING_INFO.put("prefixes", new Object[0]);
    }

    @BeforeEach
    public void setUp() {
        commandManager = mock(CommandManager.class);
        service =
                new GlideClusterClient(new BaseClient.ClientBuilder(null, commandManager, null, null));
    }

    @Test
    @SneakyThrows
    public void custom_command_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        try (TestClient client = new TestClient(commandManager, "TEST")) {
            ClusterValue<Object> value = client.customCommand(TEST_ARGS).get();
            assertEquals("TEST", value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(TEST_ARGS).get();
            assertEquals(data, value.getMultiValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_binary_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        try (TestClient client = new TestClient(commandManager, "TEST")) {
            ClusterValue<Object> value = client.customCommand(new GlideString[0]).get();
            assertEquals("TEST", value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_binary_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(new GlideString[0]).get();
            assertEquals(data, value.getMultiValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_binary_returns_multi_binary_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(new GlideString[0]).get();
            assertEquals(data, value.getMultiValue());
        }
    }

    @Test
    @SneakyThrows
    // test checks that even a map returned as a single value when single node route is used
    public void custom_command_with_single_node_route_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(TEST_ARGS, RANDOM).get();
            assertEquals(data, value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_with_multi_node_route_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(TEST_ARGS, ALL_NODES).get();
            assertEquals(data, value.getMultiValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_returns_single_value_on_constant_response() {
        CommandManager commandManager =
                new TestCommandManager(
                        Response.newBuilder().setConstantResponse(ConstantResponse.OK).build());

        try (TestClient client = new TestClient(commandManager, "OK")) {
            ClusterValue<Object> value = client.customCommand(TEST_ARGS, ALL_NODES).get();
            assertEquals("OK", value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    // test checks that even a map returned as a single value when single node route is used
    public void custom_command_binary_with_single_node_route_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(new GlideString[0], RANDOM).get();
            assertEquals(data, value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_binary_with_multi_node_route_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<GlideString, GlideString> data =
                createMap(gs("key1"), gs("value1"), gs("key2"), gs("value2"));
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Object> value = client.customCommand(new GlideString[0], ALL_NODES).get();
            Map<?, ?> result = value.getMultiValue();
            assertEquals(2, result.size());
            assertTrue(result.containsValue(gs("value1")));
            assertTrue(result.containsValue(gs("value2")));
        }
    }

    @Test
    @SneakyThrows
    public void custom_command_binary_returns_single_value_on_constant_response() {
        CommandManager commandManager =
                new TestCommandManager(
                        Response.newBuilder().setConstantResponse(ConstantResponse.OK).build());

        try (TestClient client = new TestClient(commandManager, "OK")) {
            ClusterValue<Object> value = client.customCommand(new GlideString[0], ALL_NODES).get();
            assertEquals("OK", value.getSingleValue());
        }
    }

    private static class TestClient extends GlideClusterClient {

        private final Object object;

        public TestClient(CommandManager commandManager, Object objectToReturn) {
            super(new BaseClient.ClientBuilder(null, commandManager, null, null));
            object = objectToReturn;
        }

        @Override
        protected <T> T handleValkeyResponse(
                Class<T> classType, EnumSet<ResponseFlags> flags, Response response) {
            @SuppressWarnings("unchecked")
            T returnValue = (T) object;
            return returnValue;
        }

        @Override
        public void close() {}
    }

    private static class TestCommandManager extends CommandManager {

        private final Response response;

        public TestCommandManager(Response responseToReturn) {
            super(null);
            response = responseToReturn != null ? responseToReturn : Response.newBuilder().build();
        }

        @Override
        protected <T> CompletableFuture<T> submitCommandAsync(
                RequestType requestType,
                byte[][] args,
                Route route,
                boolean expectUtf8Response,
                GlideExceptionCheckedFunction<Response, T> responseHandler) {
            return CompletableFuture.supplyAsync(() -> responseHandler.apply(response));
        }

        @Override
        protected <T> CompletableFuture<T> submitBlockingCommandAsync(
                RequestType requestType,
                byte[][] args,
                Route route,
                boolean expectUtf8Response,
                GlideExceptionCheckedFunction<Response, T> responseHandler) {
            return CompletableFuture.supplyAsync(() -> responseHandler.apply(response));
        }
    }

    @SneakyThrows
    @ParameterizedTest
    @ValueSource(booleans = {true, false})
    public void exec(boolean isAtomic) {
        // setup
        Object[] value = new Object[] {"PONG", "PONG"};
        ClusterBatch batch = new ClusterBatch(isAtomic).ping().ping();

        CompletableFuture<Object[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Object[]>submitNewBatch(eq(batch), eq(false), eq(Optional.empty()), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object[]> response = service.exec(batch, false);
        Object[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertArrayEquals(value, payload);
    }

    @SneakyThrows
    @ParameterizedTest
    @ValueSource(booleans = {true, false})
    public void exec_with_options(boolean isAtomic) {
        // setup
        Object[] value = new Object[] {"PONG", "PONG"};
        ClusterBatch batch = new ClusterBatch(isAtomic).ping().ping();
        SingleNodeRoute route = RANDOM;

        ClusterBatchOptions.ClusterBatchOptionsBuilder builder =
                ClusterBatchOptions.builder().timeout(1000).route(route);
        if (!isAtomic) {
            ClusterBatchRetryStrategy strategy =
                    ClusterBatchRetryStrategy.builder()
                            .retryServerError(true)
                            .retryConnectionError(true)
                            .build();
            builder.retryStrategy(strategy);
        }
        ClusterBatchOptions options = builder.build();

        CompletableFuture<Object[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Object[]>submitNewBatch(
                        eq(batch), eq(false), eq(Optional.of(options)), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object[]> response = service.exec(batch, false, options);
        Object[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertArrayEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void ping_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete("PONG");

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Ping), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.ping();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals("PONG", payload);
    }

    @SneakyThrows
    @Test
    public void ping_with_message_returns_success() {
        // setup
        String message = "RETURN OF THE PONG";
        String[] arguments = new String[] {message};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(message);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Ping), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.ping(message);
        String pong = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, pong);
    }

    @SneakyThrows
    @Test
    public void ping_binary_with_message_returns_success() {
        // setup
        GlideString message = gs("RETURN OF THE PONG");
        GlideString[] arguments = new GlideString[] {message};
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(message);

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(eq(Ping), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.ping(message);
        GlideString pong = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, pong);
    }

    @SneakyThrows
    @Test
    public void ping_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete("PONG");

        Route route = ALL_NODES;

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Ping), eq(new String[0]), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.ping(route);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals("PONG", payload);
    }

    @SneakyThrows
    @Test
    public void ping_with_message_with_route_returns_success() {
        // setup
        String message = "RETURN OF THE PONG";
        String[] arguments = new String[] {message};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(message);

        Route route = ALL_PRIMARIES;

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Ping), eq(arguments), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.ping(message, route);
        String pong = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, pong);
    }

    @SneakyThrows
    @Test
    public void ping_binary_with_message_with_route_returns_success() {
        // setup
        GlideString message = gs("RETURN OF THE PONG");
        GlideString[] arguments = new GlideString[] {message};
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(message);

        Route route = ALL_PRIMARIES;

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(eq(Ping), eq(arguments), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.ping(message, route);
        GlideString pong = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, pong);
    }

    @SneakyThrows
    @Test
    public void echo_returns_success() {
        // setup
        String message = "Valkey GLIDE";
        String[] arguments = new String[] {message};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(message);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Echo), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.echo(message);
        String echo = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, echo);
    }

    @SneakyThrows
    @Test
    public void echo_binary_returns_success() {
        // setup
        GlideString message = gs("Valkey GLIDE");
        GlideString[] arguments = new GlideString[] {message};
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(message);

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(eq(Echo), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.echo(message);
        GlideString echo = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, echo);
    }

    @SneakyThrows
    @Test
    public void echo_with_route_returns_success() {
        // setup
        String message = "Valkey GLIDE";
        String[] arguments = new String[] {message};
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(message));

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Echo), eq(arguments), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.echo(message, RANDOM);
        String echo = response.get().getSingleValue();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, echo);
    }

    @SneakyThrows
    @Test
    public void echo_binary_with_route_returns_success() {
        // setup
        GlideString message = gs("Valkey GLIDE");
        GlideString[] arguments = new GlideString[] {message};
        CompletableFuture<ClusterValue<GlideString>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(message));

        // match on protobuf request
        when(commandManager.<ClusterValue<GlideString>>submitNewCommand(
                        eq(Echo), eq(arguments), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<GlideString>> response = service.echo(message, RANDOM);
        GlideString echo = response.get().getSingleValue();

        // verify
        assertEquals(testResponse, response);
        assertEquals(message, echo);
    }

    @SneakyThrows
    @Test
    public void info_returns_string() {
        // setup
        Map<String, String> testPayload = new HashMap<>();
        testPayload.put("addr1", "value1");
        testPayload.put("addr2", "value2");
        testPayload.put("addr3", "value3");
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.of(testPayload));
        when(commandManager.<ClusterValue<String>>submitNewCommand(eq(Info), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.info();

        // verify
        ClusterValue<String> clusterValue = response.get();
        assertTrue(clusterValue.hasMultiData());
        Map<String, String> payload = clusterValue.getMultiValue();
        assertEquals(testPayload, payload);
    }

    @SneakyThrows
    @Test
    public void infoWithPartialResults_sends_the_sections() {
        // setup
        Map<String, NodeResult> testPayload =
                NodeResult.ofMultiValue(createMap("addr1", "addr1 result"));
        String[] arguments = new String[] {"STATS"};
        when(commandManager.<Map<String, NodeResult>>submitNewCommandWithPartialResults(
                        eq(Info), eq(arguments), eq(null), any()))
                .thenReturn(CompletableFuture.completedFuture(testPayload));

        // exercise and verify
        assertSame(testPayload, service.infoWithPartialResults(new Section[] {Section.STATS}).get());
    }

    @SneakyThrows
    @Test
    public void infoWithPartialResults_without_sections_sends_no_sections() {
        // setup
        Map<String, NodeResult> primariesPayload =
                NodeResult.ofMultiValue(createMap("addr1", "addr1 result"));
        Map<String, NodeResult> allNodesPayload =
                NodeResult.ofMultiValue(createMap("addr2", "addr2 result"));
        when(commandManager.<Map<String, NodeResult>>submitNewCommandWithPartialResults(
                        eq(Info), eq(new String[0]), eq(null), any()))
                .thenReturn(CompletableFuture.completedFuture(primariesPayload));
        when(commandManager.<Map<String, NodeResult>>submitNewCommandWithPartialResults(
                        eq(Info), eq(new String[0]), eq(ALL_NODES), any()))
                .thenReturn(CompletableFuture.completedFuture(allNodesPayload));

        // exercise and verify
        assertSame(primariesPayload, service.infoWithPartialResults().get());
        assertSame(allNodesPayload, service.infoWithPartialResults(ALL_NODES).get());
    }

    @Test
    public void nodeResult_ofMultiValue_holds_each_reply_or_error_in_order() {
        TimeoutException timeout = new TimeoutException("timed out");
        Map<String, Object> nodes = new LinkedHashMap<>();
        nodes.put("addr2", timeout);
        nodes.put("addr1", "addr1 result");
        // Enough addresses, added in reverse, that a hash order would not match the native order.
        for (int i = 20; i > 2; i--) {
            nodes.put("addr" + i, "addr" + i + " result");
        }
        Map<String, NodeResult> results = NodeResult.ofMultiValue(nodes);
        assertArrayEquals(nodes.keySet().toArray(), results.keySet().toArray());

        NodeResult reply = results.get("addr1");
        assertInstanceOf(NodeResult.Reply.class, reply);
        assertEquals("addr1 result", ((NodeResult.Reply) reply).reply());
        assertFalse(reply.isError());
        assertEquals("addr1 result", reply.getReply());
        assertNull(reply.getError());
        assertEquals("reply addr1 result", reply.match(r -> "reply " + r, e -> "failure"));

        NodeResult error = results.get("addr2");
        assertInstanceOf(NodeResult.Failure.class, error);
        assertSame(timeout, ((NodeResult.Failure) error).error());
        assertTrue(error.isError());
        assertSame(timeout, error.getError());
        assertSame(timeout, error.match(r -> null, e -> e));
        // getReply() throws a new error of the same class, from the caller, caused by the stored one.
        TimeoutException thrown = assertThrows(TimeoutException.class, () -> error.getReply());
        assertEquals(TimeoutException.class, thrown.getClass());
        assertEquals(timeout.getMessage(), thrown.getMessage());
        assertSame(timeout, thrown.getCause());
        StackTraceElement caller =
                Arrays.stream(thrown.getStackTrace())
                        .filter(frame -> !frame.getClassName().equals(NodeResult.class.getName()))
                        .findFirst()
                        .get();
        assertEquals(GlideClusterClientTest.class.getName(), caller.getClassName());
        assertTrue(caller.getMethodName().contains("nodeResult_ofMultiValue"));
        // A GlideException subclass the client does not know is thrown as is, so its type is kept.
        GlideException unknown = new TimeoutException("unknown") {};
        NodeResult unknownFailure = NodeResult.ofMultiValue(createMap("addr1", unknown)).get("addr1");
        assertSame(unknown, assertThrows(TimeoutException.class, unknownFailure::getReply));

        IllegalStateException unexpected =
                assertThrows(
                        IllegalStateException.class,
                        () -> NodeResult.ofMultiValue(createMap("addr1", "addr1 result", "addr2", 5L)));
        assertTrue(unexpected.getMessage().contains("addr2"));
    }

    @SneakyThrows
    @Test
    public void info_with_route_returns_string() {
        // setup
        Map<String, String> testClusterValue =
                createMap("addr1", "addr1 result", "addr2", "addr2 result");
        Route route = ALL_NODES;
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.of(testClusterValue));
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Info), eq(new String[0]), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.info(route);

        // verify
        ClusterValue<String> clusterValue = response.get();
        assertTrue(clusterValue.hasMultiData());
        Map<String, String> clusterMap = clusterValue.getMultiValue();
        assertEquals("addr1 result", clusterMap.get("addr1"));
        assertEquals("addr2 result", clusterMap.get("addr2"));
    }

    @SneakyThrows
    @Test
    public void info_with_route_with_infoOptions_returns_string() {
        // setup
        String[] infoArguments = new String[] {"ALL", "DEFAULT"};
        Map<String, String> testClusterValue =
                createMap("addr1", "addr1 result", "addr2", "addr2 result");
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.of(testClusterValue));

        Route route = ALL_PRIMARIES;
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Info), eq(infoArguments), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        Section[] sections = {Section.ALL, Section.DEFAULT};
        CompletableFuture<ClusterValue<String>> response = service.info(sections, route);

        // verify
        assertEquals(testResponse.get(), response.get());
        ClusterValue<String> clusterValue = response.get();
        assertTrue(clusterValue.hasMultiData());
        Map<String, String> clusterMap = clusterValue.getMultiValue();
        assertEquals("addr1 result", clusterMap.get("addr1"));
        assertEquals("addr2 result", clusterMap.get("addr2"));
    }

    @Test
    @SneakyThrows
    public void info_with_single_node_route_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        String data = "info string";
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<String> value = client.info(RANDOM).get();
            assertAll(
                    () -> assertTrue(value.hasSingleData()),
                    () -> assertEquals(data, value.getSingleValue()));
        }
    }

    @Test
    @SneakyThrows
    public void info_with_multi_node_route_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<String> value = client.info(ALL_NODES).get();
            assertAll(
                    () -> assertTrue(value.hasMultiData()), () -> assertEquals(data, value.getMultiValue()));
        }
    }

    @Test
    @SneakyThrows
    public void info_with_options_and_single_node_route_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        String data = "info string";
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<String> value = client.info(new Section[0], RANDOM).get();
            assertAll(
                    () -> assertTrue(value.hasSingleData()),
                    () -> assertEquals(data, value.getSingleValue()));
        }
    }

    @Test
    @SneakyThrows
    public void info_with_options_and_multi_node_route_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("key1", "value1", "key2", "value2");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<String> value = client.info(new Section[0], ALL_NODES).get();
            assertAll(
                    () -> assertTrue(value.hasMultiData()), () -> assertEquals(data, value.getMultiValue()));
        }
    }

    @SneakyThrows
    @Test
    public void clientId_returns_success() {
        // setup
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(42L);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(ClientId), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.clientId();

        // verify
        assertEquals(testResponse, response);
        assertEquals(42L, response.get());
    }

    @Test
    @SneakyThrows
    public void clientId_with_multi_node_route_returns_success() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, Long> data = createMap("n1", 42L);
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Long> value = client.clientId(ALL_NODES).get();

            assertEquals(data, value.getMultiValue());
        }
    }

    @Test
    @SneakyThrows
    public void clientId_with_single_node_route_returns_success() {
        TestCommandManager commandManager = new TestCommandManager(null);

        try (TestClient client = new TestClient(commandManager, 42L)) {
            ClusterValue<Long> value = client.clientId(RANDOM).get();
            assertEquals(42, value.getSingleValue());
        }
    }

    @SneakyThrows
    @Test
    public void clientGetName_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete("TEST");

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ClientGetName), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientGetName();

        // verify
        assertEquals(testResponse, response);
        assertEquals("TEST", response.get());
    }

    @Test
    @SneakyThrows
    public void clientGetName_with_single_node_route_returns_success() {
        TestCommandManager commandManager = new TestCommandManager(null);

        try (TestClient client = new TestClient(commandManager, "TEST")) {
            ClusterValue<String> value = client.clientGetName(RANDOM).get();
            assertEquals("TEST", value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    public void clientGetName_with_multi_node_route_returns_success() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("n1", "TEST");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<String> value = client.clientGetName(ALL_NODES).get();
            assertEquals(data, value.getMultiValue());
        }
    }

    @SneakyThrows
    @Test
    public void clientTrackingInfo_returns_success() {
        // setup
        CompletableFuture<Map<String, Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(TRACKING_INFO);

        // match on protobuf request
        when(commandManager.<Map<String, Object>>submitNewCommand(
                        eq(ClientTrackingInfo), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<String, Object>> response = service.clientTrackingInfo();

        // verify
        assertEquals(testResponse, response);
    }

    @Test
    @SneakyThrows
    public void clientTrackingInfo_with_single_node_route_returns_success() {
        TestCommandManager commandManager = new TestCommandManager(null);

        try (TestClient client = new TestClient(commandManager, TRACKING_INFO)) {
            ClusterValue<Map<String, Object>> value = client.clientTrackingInfo(RANDOM).get();
            assertEquals(TRACKING_INFO, value.getSingleValue());
        }
    }

    @Test
    @SneakyThrows
    public void clientTrackingInfo_with_multi_node_route_returns_success() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, Map<String, Object>> data = createMap("n1", TRACKING_INFO);
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Map<String, Object>> value = client.clientTrackingInfo(ALL_NODES).get();
            assertEquals(data, value.getMultiValue());
        }
    }

    @SneakyThrows
    @Test
    public void configRewrite_without_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ConfigRewrite), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.configRewrite();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void configRewrite_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        Route route = ALL_NODES;

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ConfigRewrite), eq(new String[0]), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.configRewrite(route);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void configResetStat_without_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ConfigResetStat), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.configResetStat();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void configResetStat_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        Route route = ALL_NODES;

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ConfigResetStat), eq(new String[0]), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.configResetStat(route);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    // TODO copy/move tests from GlideClientTest which call super for coverage
    @SneakyThrows
    @Test
    public void configGet_returns_success() {
        // setup
        Map<String, String> testPayload = createMap("timeout", "1000");
        CompletableFuture<Map<String, String>> testResponse = new CompletableFuture<>();
        testResponse.complete(testPayload);

        // match on protobuf request
        when(commandManager.<Map<String, String>>submitNewCommand(
                        eq(ConfigGet), eq(new String[] {"timeout"}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<String, String>> response = service.configGet(new String[] {"timeout"});
        Map<String, String> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(testPayload, payload);
    }

    @Test
    @SneakyThrows
    // test checks that even a map returned as a single value when single node route is used
    public void configGet_with_single_node_route_returns_single_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, String> data = createMap("timeout", "1000", "maxmemory", "1GB");
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Map<String, String>> value = client.configGet(TEST_ARGS, RANDOM).get();
            assertAll(
                    () -> assertTrue(value.hasSingleData()),
                    () -> assertEquals(data, value.getSingleValue()));
        }
    }

    @Test
    @SneakyThrows
    public void configGet_with_multi_node_route_returns_multi_value() {
        TestCommandManager commandManager = new TestCommandManager(null);

        Map<String, Map<String, String>> data =
                createMap("node1", createMap("timeout", "1000", "maxmemory", "1GB"));
        try (TestClient client = new TestClient(commandManager, data)) {
            ClusterValue<Map<String, String>> value = client.configGet(TEST_ARGS, ALL_NODES).get();
            assertAll(
                    () -> assertTrue(value.hasMultiData()), () -> assertEquals(data, value.getMultiValue()));
        }
    }

    @SneakyThrows
    @Test
    public void configSet_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ConfigSet), eq(new String[] {"timeout", "1000"}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response =
                service.configSet(Collections.singletonMap("timeout", "1000"));

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, response.get());
    }

    @SneakyThrows
    @Test
    public void configSet_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ConfigSet), eq(new String[] {"value", "42"}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response =
                service.configSet(Collections.singletonMap("value", "42"), RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, response.get());
    }

    @SneakyThrows
    @Test
    public void time_returns_success() {
        // setup

        String[] payload = new String[] {"UnixTime", "ms"};
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(Time), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response = service.time();

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void time_returns_with_route_success() {
        // setup
        String[] payload = new String[] {"UnixTime", "ms"};
        CompletableFuture<ClusterValue<String[]>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(payload));

        // match on protobuf request
        when(commandManager.<ClusterValue<String[]>>submitNewCommand(
                        eq(Time), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String[]>> response = service.time(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get().getSingleValue());
    }

    @SneakyThrows
    @Test
    public void lastsave_returns_success() {
        // setup
        Long value = 42L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(LastSave), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.lastsave();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lastsave_returns_with_route_success() {
        // setup
        Long value = 42L;
        CompletableFuture<ClusterValue<Long>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(value));

        // match on protobuf request
        when(commandManager.<ClusterValue<Long>>submitNewCommand(
                        eq(LastSave), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Long>> response = service.lastsave(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get().getSingleValue());
    }

    @SneakyThrows
    @Test
    public void flushall_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FlushAll), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushall();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushall_with_mode_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(FlushAll), eq(new String[] {SYNC.toString()}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushall(SYNC);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushall_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(FlushAll), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushall(RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushall_with_route_and_mode_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(FlushAll), eq(new String[] {SYNC.toString()}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushall(SYNC, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientPause_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request — no-route variant defaults to ALL_PRIMARIES
        when(commandManager.<String>submitNewCommand(
                        eq(ClientPause), eq(new String[] {"1000"}), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientPause(1000);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientPause_with_write_mode_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientPause), eq(new String[] {"1000", "WRITE"}), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientPause(1000, ClientPauseMode.WRITE);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientPause_with_all_mode_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientPause), eq(new String[] {"1000", "ALL"}), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientPause(1000, ClientPauseMode.ALL);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientPause_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientPause), eq(new String[] {"1000"}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientPause(1000, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientPause_with_all_mode_and_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientPause), eq(new String[] {"1000", "ALL"}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientPause(1000, ClientPauseMode.ALL, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientPause_with_write_mode_and_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientPause), eq(new String[] {"1000", "WRITE"}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientPause(1000, ClientPauseMode.WRITE, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientUnpause_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientUnpause), eq(new String[0]), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientUnpause();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clientUnpause_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClientUnpause), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.clientUnpause(RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushdb_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FlushDB), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushdb();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushdb_with_mode_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(FlushDB), eq(new String[] {SYNC.toString()}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushdb(SYNC);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushdb_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FlushDB), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushdb(RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void flushdb_with_route_and_mode_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(FlushDB), eq(new String[] {SYNC.toString()}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.flushdb(SYNC, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void lolwut_returns_success() {
        // setup
        String value = "pewpew";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Lolwut), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.lolwut();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_params_returns_success() {
        // setup
        String value = "pewpew";
        String[] arguments = new String[] {"1", "2"};
        int[] params = new int[] {1, 2};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Lolwut), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.lolwut(params);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_version_returns_success() {
        // setup
        String value = "pewpew";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(Lolwut), eq(new String[] {VERSION_VALKEY_API, "42"}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.lolwut(42);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_version_and_params_returns_success() {
        // setup
        String value = "pewpew";
        String[] arguments = new String[] {VERSION_VALKEY_API, "42", "1", "2"};
        int[] params = new int[] {1, 2};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Lolwut), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.lolwut(42, params);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_route_returns_success() {
        // setup
        ClusterValue<String> value = ClusterValue.ofSingleValue("pewpew");
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Lolwut), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.lolwut(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_params_and_route_returns_success() {
        // setup
        ClusterValue<String> value = ClusterValue.ofSingleValue("pewpew");
        String[] arguments = new String[] {"1", "2"};
        int[] params = new int[] {1, 2};
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Lolwut), eq(arguments), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.lolwut(params, RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_version_and_route_returns_success() {
        // setup
        ClusterValue<String> value = ClusterValue.ofSingleValue("pewpew");
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Lolwut), eq(new String[] {VERSION_VALKEY_API, "42"}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.lolwut(42, RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void lolwut_with_version_and_params_and_route_returns_success() {
        // setup
        ClusterValue<String> value = ClusterValue.ofSingleValue("pewpew");
        String[] arguments = new String[] {VERSION_VALKEY_API, "42", "1", "2"};
        int[] params = new int[] {1, 2};
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(Lolwut), eq(arguments), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.lolwut(42, params, RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void dbsize_returns_success() {
        // setup
        Long value = 10L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(DBSize), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.dbsize();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void dbsize_with_route_returns_success() {
        // setup
        Long value = 10L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(
                        eq(DBSize), eq(new String[0]), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.dbsize(ALL_PRIMARIES);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void functionLoad_returns_success() {
        // setup
        String code = "The best code ever";
        String[] args = new String[] {code};
        String value = "42";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionLoad), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionLoad(code, false);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_binary_returns_success() {
        // setup
        GlideString code = gs("The best code ever");
        GlideString[] args = new GlideString[] {code};
        GlideString value = gs("42");
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(eq(FunctionLoad), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.functionLoad(code, false);
        GlideString payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_with_replace_returns_success() {
        // setup
        String code = "The best code ever";
        String[] args = new String[] {FunctionLoadOptions.REPLACE.toString(), code};
        String value = "42";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionLoad), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionLoad(code, true);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_with_replace_binary_returns_success() {
        // setup
        GlideString code = gs("The best code ever");
        GlideString[] args = new GlideString[] {gs(FunctionLoadOptions.REPLACE.toString()), code};
        GlideString value = gs("42");
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(eq(FunctionLoad), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.functionLoad(code, true);
        GlideString payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_with_route_returns_success() {
        // setup
        String code = "The best code ever";
        String[] args = new String[] {code};
        String value = "42";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionLoad), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionLoad(code, false, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_with_route_binary_returns_success() {
        // setup
        GlideString code = gs("The best code ever");
        GlideString[] args = new GlideString[] {code};
        GlideString value = gs("42");
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(
                        eq(FunctionLoad), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.functionLoad(code, false, RANDOM);
        GlideString payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_with_replace_with_route_returns_success() {
        // setup
        String code = "The best code ever";
        String[] args = new String[] {FunctionLoadOptions.REPLACE.toString(), code};
        String value = "42";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionLoad), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionLoad(code, true, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionLoad_with_replace_with_route_binary_returns_success() {
        // setup
        GlideString code = gs("The best code ever");
        GlideString[] args = new GlideString[] {gs(FunctionLoadOptions.REPLACE.toString()), code};
        GlideString value = gs("42");
        CompletableFuture<GlideString> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<GlideString>submitNewCommand(
                        eq(FunctionLoad), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString> response = service.functionLoad(code, true, RANDOM);
        GlideString payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionList_returns_success() {
        // setup
        String[] args = new String[0];
        @SuppressWarnings("unchecked")
        Map<String, Object>[] value = new Map[0];
        CompletableFuture<Map<String, Object>[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Map<String, Object>[]>submitNewCommand(eq(FunctionList), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<String, Object>[]> response = service.functionList(false);
        Map<String, Object>[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionList_binary_returns_success() {
        // setup
        GlideString[] args = new GlideString[0];
        @SuppressWarnings("unchecked")
        Map<GlideString, Object>[] value = new Map[0];
        CompletableFuture<Map<GlideString, Object>[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Map<GlideString, Object>[]>submitNewCommand(
                        eq(FunctionList), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<GlideString, Object>[]> response = service.functionListBinary(false);
        Map<GlideString, Object>[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionList_with_pattern_returns_success() {
        // setup
        String pattern = "*";
        String[] args = new String[] {LIBRARY_NAME_VALKEY_API, pattern, WITH_CODE_VALKEY_API};
        @SuppressWarnings("unchecked")
        Map<String, Object>[] value = new Map[0];
        CompletableFuture<Map<String, Object>[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Map<String, Object>[]>submitNewCommand(eq(FunctionList), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<String, Object>[]> response = service.functionList(pattern, true);
        Map<String, Object>[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionList_binary_with_pattern_returns_success() {
        // setup
        GlideString pattern = gs("*");
        GlideString[] args =
                new GlideString[] {gs(LIBRARY_NAME_VALKEY_API), pattern, gs(WITH_CODE_VALKEY_API)};
        @SuppressWarnings("unchecked")
        Map<GlideString, Object>[] value = new Map[0];
        CompletableFuture<Map<GlideString, Object>[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Map<GlideString, Object>[]>submitNewCommand(
                        eq(FunctionList), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<GlideString, Object>[]> response =
                service.functionListBinary(pattern, true);
        Map<GlideString, Object>[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionList_with_route_returns_success() {
        // setup
        String[] args = new String[] {WITH_CODE_VALKEY_API};
        @SuppressWarnings("unchecked")
        Map<String, Object>[] value = new Map[0];
        CompletableFuture<ClusterValue<Map<String, Object>[]>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(value));

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<String, Object>[]>>submitNewCommand(
                        eq(FunctionList), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<String, Object>[]>> response =
                service.functionList(true, RANDOM);
        ClusterValue<Map<String, Object>[]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload.getSingleValue());
    }

    @SneakyThrows
    @Test
    public void functionList_binary_with_route_returns_success() {
        // setup
        GlideString[] args = new GlideString[] {gs(WITH_CODE_VALKEY_API)};
        @SuppressWarnings("unchecked")
        Map<GlideString, Object>[] value = new Map[0];
        CompletableFuture<ClusterValue<Map<GlideString, Object>[]>> testResponse =
                new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(value));

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<GlideString, Object>[]>>submitNewCommand(
                        eq(FunctionList), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<GlideString, Object>[]>> response =
                service.functionListBinary(true, RANDOM);
        ClusterValue<Map<GlideString, Object>[]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload.getSingleValue());
    }

    @SneakyThrows
    @Test
    public void functionList_with_pattern_and_route_returns_success() {
        // setup
        String pattern = "*";
        String[] args = new String[] {LIBRARY_NAME_VALKEY_API, pattern};
        @SuppressWarnings("unchecked")
        Map<String, Object>[] value = new Map[0];
        CompletableFuture<ClusterValue<Map<String, Object>[]>> testResponse = new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(value));

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<String, Object>[]>>submitNewCommand(
                        eq(FunctionList), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<String, Object>[]>> response =
                service.functionList(pattern, false, RANDOM);
        ClusterValue<Map<String, Object>[]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload.getSingleValue());
    }

    @SneakyThrows
    @Test
    public void functionList_binary_with_pattern_and_route_returns_success() {
        // setup
        GlideString pattern = gs("*");
        GlideString[] args = new GlideString[] {gs(LIBRARY_NAME_VALKEY_API), pattern};
        @SuppressWarnings("unchecked")
        Map<GlideString, Object>[] value = new Map[0];
        CompletableFuture<ClusterValue<Map<GlideString, Object>[]>> testResponse =
                new CompletableFuture<>();
        testResponse.complete(ClusterValue.ofSingleValue(value));

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<GlideString, Object>[]>>submitNewCommand(
                        eq(FunctionList), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<GlideString, Object>[]>> response =
                service.functionListBinary(pattern, false, RANDOM);
        ClusterValue<Map<GlideString, Object>[]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload.getSingleValue());
    }

    @SneakyThrows
    @Test
    public void functionFlush_returns_success() {
        // setup
        String[] args = new String[0];
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionFlush), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionFlush();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionFlush_with_mode_returns_success() {
        // setup
        FlushMode mode = ASYNC;
        String[] args = new String[] {mode.toString()};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionFlush), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionFlush(mode);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionFlush_with_route_returns_success() {
        // setup
        String[] args = new String[0];
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionFlush), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionFlush(RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionFlush_with_mode_and_route_returns_success() {
        // setup
        FlushMode mode = ASYNC;
        String[] args = new String[] {mode.toString()};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionFlush), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionFlush(mode, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionDelete_returns_success() {
        // setup
        String libName = "GLIDE";
        String[] args = new String[] {libName};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionDelete), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionDelete(libName);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionDelete_binary_returns_success() {
        // setup
        GlideString libName = gs("GLIDE");
        GlideString[] args = new GlideString[] {libName};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionDelete), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionDelete(libName);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionDelete_with_route_returns_success() {
        // setup
        String libName = "GLIDE";
        String[] args = new String[] {libName};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionDelete), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionDelete(libName, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionDelete_with_route_binary_returns_success() {
        // setup
        GlideString libName = gs("GLIDE");
        GlideString[] args = new GlideString[] {libName};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionDelete), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionDelete(libName, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void unwatch_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(UnWatch), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.unwatch();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void unwatch_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(UnWatch), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.unwatch(RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_without_keys_and_without_args_returns_success() {
        // setup
        String function = "func";
        String[] args = new String[] {function, "0"};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCall), eq(args), any())).thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcall(function);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_binary_without_keys_and_without_args_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] args = new GlideString[] {function, gs("0")};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCall), eq(args), any())).thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcall(function);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_without_keys_and_without_args_but_with_route_returns_success() {
        // setup
        String function = "func";
        String[] args = new String[] {function, "0"};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCall), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response = service.fcall(function, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_binary_without_keys_and_without_args_but_with_route_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] args = new GlideString[] {function, gs("0")};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCall), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response = service.fcall(function, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_without_keys_returns_success() {
        // setup
        String function = "func";
        String[] arguments = new String[] {"1", "2"};
        String[] args = new String[] {function, "0", "1", "2"};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCall), eq(args), any())).thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcall(function, arguments);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_binary_without_keys_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] arguments = new GlideString[] {gs("1"), gs("2")};
        GlideString[] args = new GlideString[] {function, gs("0"), gs("1"), gs("2")};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCall), eq(args), any())).thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcall(function, arguments);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_without_keys_and_with_route_returns_success() {
        // setup
        String function = "func";
        String[] arguments = new String[] {"1", "2"};
        String[] args = new String[] {function, "0", "1", "2"};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCall), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response = service.fcall(function, arguments, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcall_bianry_without_keys_and_with_route_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] arguments = new GlideString[] {gs("1"), gs("2")};
        GlideString[] args = new GlideString[] {function, gs("0"), gs("1"), gs("2")};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCall), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response = service.fcall(function, arguments, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_without_keys_and_without_args_returns_success() {
        // setup
        String function = "func";
        String[] args = new String[] {function, "0"};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCallReadOnly), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcallReadOnly(function);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_binary_without_keys_and_without_args_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] args = new GlideString[] {function, gs("0")};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCallReadOnly), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcallReadOnly(function);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionKill_returns_success() {
        // setup
        String[] args = new String[0];
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionKill), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionKill();
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionKill_with_route_returns_success() {
        // setup
        String[] args = new String[0];
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionKill), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionKill(RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionStats_returns_success() {
        // setup
        String[] args = new String[0];
        ClusterValue<Map<String, Map<String, Object>>> value =
                ClusterValue.ofSingleValue(createMap("1", Collections.singletonMap("2", 2)));
        CompletableFuture<ClusterValue<Map<String, Map<String, Object>>>> testResponse =
                new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<String, Map<String, Object>>>>submitNewCommand(
                        eq(FunctionStats), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<String, Map<String, Object>>>> response =
                service.functionStats();
        ClusterValue<Map<String, Map<String, Object>>> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionStatsBinary_returns_success() {
        // setup
        GlideString[] args = new GlideString[0];
        ClusterValue<Map<GlideString, Map<GlideString, Object>>> value =
                ClusterValue.ofSingleValue(createMap(gs("1"), createMap(gs("2"), 2)));
        CompletableFuture<ClusterValue<Map<GlideString, Map<GlideString, Object>>>> testResponse =
                new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<GlideString, Map<GlideString, Object>>>>submitNewCommand(
                        eq(FunctionStats), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<GlideString, Map<GlideString, Object>>>> response =
                service.functionStatsBinary();
        ClusterValue<Map<GlideString, Map<GlideString, Object>>> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_without_keys_and_without_args_but_with_route_returns_success() {
        // setup
        String function = "func";
        String[] args = new String[] {function, "0"};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCallReadOnly), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response = service.fcallReadOnly(function, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_binary_without_keys_and_without_args_but_with_route_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] args = new GlideString[] {function, gs("0")};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCallReadOnly), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response = service.fcallReadOnly(function, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_without_keys_returns_success() {
        // setup
        String function = "func";
        String[] arguments = new String[] {"1", "2"};
        String[] args = new String[] {function, "0", "1", "2"};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCallReadOnly), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcallReadOnly(function, arguments);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_binary_without_keys_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] arguments = new GlideString[] {gs("1"), gs("2")};
        GlideString[] args = new GlideString[] {function, gs("0"), gs("1"), gs("2")};
        Object value = "42";
        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.submitNewCommand(eq(FCallReadOnly), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.fcallReadOnly(function, arguments);
        Object payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_without_keys_and_with_route_returns_success() {
        // setup
        String function = "func";
        String[] arguments = new String[] {"1", "2"};
        String[] args = new String[] {function, "0", "1", "2"};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCallReadOnly), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response =
                service.fcallReadOnly(function, arguments, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void fcallReadOnly_binary_without_keys_and_with_route_returns_success() {
        // setup
        GlideString function = gs("func");
        GlideString[] arguments = new GlideString[] {gs("1"), gs("2")};
        GlideString[] args = new GlideString[] {function, gs("0"), gs("1"), gs("2")};
        ClusterValue<Object> value = ClusterValue.ofSingleValue("42");
        CompletableFuture<ClusterValue<Object>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object>>submitNewCommand(
                        eq(FCallReadOnly), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object>> response =
                service.fcallReadOnly(function, arguments, RANDOM);
        ClusterValue<Object> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionStats_with_route_returns_success() {
        // setup
        String[] args = new String[0];
        ClusterValue<Map<String, Map<String, Object>>> value =
                ClusterValue.ofSingleValue(createMap("1", Collections.singletonMap("2", 2)));
        CompletableFuture<ClusterValue<Map<String, Map<String, Object>>>> testResponse =
                new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<String, Map<String, Object>>>>submitNewCommand(
                        eq(FunctionStats), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<String, Map<String, Object>>>> response =
                service.functionStats(RANDOM);
        ClusterValue<Map<String, Map<String, Object>>> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionStatsBinary_with_route_returns_success() {
        // setup
        GlideString[] args = new GlideString[0];
        ClusterValue<Map<GlideString, Map<GlideString, Object>>> value =
                ClusterValue.ofSingleValue(createMap(gs("1"), createMap(gs("2"), 2)));
        CompletableFuture<ClusterValue<Map<GlideString, Map<GlideString, Object>>>> testResponse =
                new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<GlideString, Map<GlideString, Object>>>>submitNewCommand(
                        eq(FunctionStats), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<GlideString, Map<GlideString, Object>>>> response =
                service.functionStatsBinary(RANDOM);
        ClusterValue<Map<GlideString, Map<GlideString, Object>>> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyHistory_returns_success() {
        // setup
        String event = "command";
        String[] args = new String[] {event};
        Object[][] entries =
                new Object[][] {new Object[] {1709062230L, 50L}, new Object[] {1709062231L, 42L}};
        ClusterValue<Object[][]> value = ClusterValue.ofMultiValue(createMap("node1:6379", entries));
        CompletableFuture<ClusterValue<Object[][]>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object[][]>>submitNewCommand(
                        eq(LatencyHistory), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object[][]>> response = service.latencyHistory(event);
        ClusterValue<Object[][]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyHistory_with_route_returns_success() {
        // setup
        String event = "command";
        String[] args = new String[] {event};
        Object[][] entries = new Object[][] {new Object[] {1709062230L, 50L}};
        ClusterValue<Object[][]> value = ClusterValue.ofSingleValue(entries);
        CompletableFuture<ClusterValue<Object[][]>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object[][]>>submitNewCommand(
                        eq(LatencyHistory), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object[][]>> response = service.latencyHistory(event, RANDOM);
        ClusterValue<Object[][]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyLatest_returns_success() {
        // setup
        String[] args = new String[0];
        Object[][] infos = new Object[][] {new Object[] {"command", 1709062230L, 50L, 100L, 150L, 2L}};
        ClusterValue<Object[][]> value = ClusterValue.ofMultiValue(createMap("node1:6379", infos));
        CompletableFuture<ClusterValue<Object[][]>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object[][]>>submitNewCommand(
                        eq(LatencyLatest), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object[][]>> response = service.latencyLatest();
        ClusterValue<Object[][]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyLatest_with_route_returns_success() {
        // setup
        String[] args = new String[0];
        Object[][] infos = new Object[][] {new Object[] {"command", 1709062230L, 50L, 100L, 150L, 2L}};
        ClusterValue<Object[][]> value = ClusterValue.ofSingleValue(infos);
        CompletableFuture<ClusterValue<Object[][]>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Object[][]>>submitNewCommand(
                        eq(LatencyLatest), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Object[][]>> response = service.latencyLatest(RANDOM);
        ClusterValue<Object[][]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyReset_returns_success() {
        // setup
        String[] args = new String[0];
        Long value = 4L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(LatencyReset), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.latencyReset();
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyReset_with_events_returns_success() {
        // setup
        String[] events = new String[] {"command"};
        Long value = 2L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(LatencyReset), eq(events), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.latencyReset(events);
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyReset_with_route_returns_success() {
        // setup
        String[] args = new String[0];
        Long value = 4L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(LatencyReset), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.latencyReset(RANDOM);
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void latencyReset_with_events_and_route_returns_success() {
        // setup
        String[] events = new String[] {"command"};
        Long value = 2L;
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(LatencyReset), eq(events), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.latencyReset(events, RANDOM);
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionDump_returns_success() {
        // setup
        byte[] value = new byte[] {42};
        CompletableFuture<byte[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<byte[]>submitNewCommand(eq(FunctionDump), eq(new GlideString[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<byte[]> response = service.functionDump();
        byte[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionDump_with_route_returns_success() {
        // setup
        ClusterValue<byte[]> value = ClusterValue.of(new byte[] {42});
        CompletableFuture<ClusterValue<byte[]>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<byte[]>>submitNewCommand(
                        eq(FunctionDump), eq(new GlideString[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<byte[]>> response = service.functionDump(RANDOM);
        ClusterValue<byte[]> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void functionRestore_returns_success() {
        // setup
        byte[] data = new byte[] {42};
        GlideString[] args = {gs(data)};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionRestore), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionRestore(data);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionRestore_with_policy_returns_success() {
        // setup
        byte[] data = new byte[] {42};
        GlideString[] args = {gs(data), gs(FunctionRestorePolicy.FLUSH.toString())};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionRestore), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionRestore(data, FunctionRestorePolicy.FLUSH);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionRestore_with_route_returns_success() {
        // setup
        byte[] data = new byte[] {42};
        GlideString[] args = {gs(data)};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionRestore), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.functionRestore(data, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void functionRestore_with_policy_and_route_returns_success() {
        // setup
        byte[] data = new byte[] {42};
        GlideString[] args = {gs(data), gs(FunctionRestorePolicy.FLUSH.toString())};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(FunctionRestore), eq(args), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response =
                service.functionRestore(data, FunctionRestorePolicy.FLUSH, RANDOM);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void randomKey_with_route() {
        // setup
        String key1 = "key1";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(key1);
        Route route = ALL_NODES;

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(RandomKey), eq(new String[0]), eq(route), any()))
                .thenReturn(testResponse);
        CompletableFuture<String> response = service.randomKey(route);

        // verify
        assertEquals(testResponse, response);
    }

    @SneakyThrows
    @Test
    public void randomKey() {
        // setup
        String key1 = "key1";
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(key1);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(RandomKey), eq(new String[0]), any()))
                .thenReturn(testResponse);
        CompletableFuture<String> response = service.randomKey();

        // verify
        assertEquals(testResponse, response);
    }

    @SneakyThrows
    @Test
    public void spublish_returns_success() {
        // setup
        String channel = "channel";
        String message = "message";
        String[] arguments = new String[] {channel, message};

        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(SPublish), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.publish(message, channel, true);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void pubsubShardChannels_returns_success() {
        // setup
        String[] arguments = new String[0];
        String[] value = new String[] {"ch1", "ch2"};

        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(PubSubShardChannels), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response = service.pubsubShardChannels();
        String[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void pubsubShardChannelsBinary_returns_success() {
        // setup
        GlideString[] arguments = new GlideString[0];
        GlideString[] value = new GlideString[] {gs("ch1"), gs("ch2")};

        CompletableFuture<GlideString[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<GlideString[]>submitNewCommand(
                        eq(PubSubShardChannels), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString[]> response = service.pubsubShardChannelsBinary();
        GlideString[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void pubsubShardChannels_with_pattern_returns_success() {
        // setup
        String pattern = "ch*";
        String[] arguments = new String[] {pattern};
        String[] value = new String[] {"ch1", "ch2"};

        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(PubSubShardChannels), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response = service.pubsubShardChannels(pattern);
        String[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void pubsubShardChannelsBinary_with_pattern_returns_success() {
        // setup
        GlideString pattern = gs("ch*");
        GlideString[] arguments = new GlideString[] {pattern};
        GlideString[] value = new GlideString[] {gs("ch1"), gs("ch2")};

        CompletableFuture<GlideString[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<GlideString[]>submitNewCommand(
                        eq(PubSubShardChannels), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString[]> response = service.pubsubShardChannels(pattern);
        GlideString[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void pubsubShardNumSub_returns_success() {
        // setup
        String[] arguments = new String[] {"ch1", "ch2"};
        Map<String, Long> value = Collections.emptyMap();

        CompletableFuture<Map<String, Long>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Map<String, Long>>submitNewCommand(
                        eq(PubSubShardNumSub), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<String, Long>> response = service.pubsubShardNumSub(arguments);
        Map<String, Long> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void pubsubShardNumSub_binary_returns_success() {
        // setup
        GlideString[] arguments = new GlideString[] {gs("ch1"), gs("ch2")};
        Map<GlideString, Long> value = Collections.emptyMap();

        CompletableFuture<Map<GlideString, Long>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Map<GlideString, Long>>submitNewCommand(
                        eq(PubSubShardNumSub), eq(arguments), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Map<GlideString, Long>> response = service.pubsubShardNumSub(arguments);
        Map<GlideString, Long> payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void sort_returns_success() {
        // setup
        String[] result = new String[] {"1", "2", "3"};
        String key = "key";
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(Sort), eq(new String[] {key}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response = service.sort(key);
        String[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sort_binary_returns_success() {
        // setup
        GlideString[] result = new GlideString[] {gs("1"), gs("2"), gs("3")};
        GlideString key = gs("key");
        CompletableFuture<GlideString[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<GlideString[]>submitNewCommand(
                        eq(Sort), eq(new GlideString[] {key}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString[]> response = service.sort(key);
        GlideString[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sort_with_options_returns_success() {
        // setup
        String[] result = new String[] {"1", "2", "3"};
        String key = "key";
        Long limitOffset = 0L;
        Long limitCount = 2L;
        String[] args =
                new String[] {
                    key,
                    LIMIT_COMMAND_STRING,
                    limitOffset.toString(),
                    limitCount.toString(),
                    DESC.toString(),
                    ALPHA_COMMAND_STRING
                };
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(Sort), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response =
                service.sort(
                        key,
                        SortOptions.builder()
                                .alpha()
                                .limit(new Limit(limitOffset, limitCount))
                                .orderBy(DESC)
                                .build());
        String[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sort_with_options_binary_returns_success() {
        // setup
        GlideString[] result = new GlideString[] {gs("1"), gs("2"), gs("3")};
        GlideString key = gs("key");
        Long limitOffset = 0L;
        Long limitCount = 2L;
        GlideString[] args =
                new GlideString[] {
                    key,
                    gs(LIMIT_COMMAND_STRING),
                    gs(limitOffset.toString()),
                    gs(limitCount.toString()),
                    gs(DESC.toString()),
                    gs(ALPHA_COMMAND_STRING)
                };
        CompletableFuture<GlideString[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<GlideString[]>submitNewCommand(eq(Sort), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString[]> response =
                service.sort(
                        key,
                        SortOptionsBinary.builder()
                                .alpha()
                                .limit(new Limit(limitOffset, limitCount))
                                .orderBy(DESC)
                                .build());
        GlideString[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortReadOnly_returns_success() {
        // setup
        String[] result = new String[] {"1", "2", "3"};
        String key = "key";
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(SortReadOnly), eq(new String[] {key}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response = service.sortReadOnly(key);
        String[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortReadOnly_binary_returns_success() {
        // setup
        GlideString[] result = new GlideString[] {gs("1"), gs("2"), gs("3")};
        GlideString key = gs("key");
        CompletableFuture<GlideString[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<GlideString[]>submitNewCommand(
                        eq(SortReadOnly), eq(new GlideString[] {key}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString[]> response = service.sortReadOnly(key);
        GlideString[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortReadOnly_with_options_returns_success() {
        // setup
        String[] result = new String[] {"1", "2", "3"};
        String key = "key";
        Long limitOffset = 0L;
        Long limitCount = 2L;
        String[] args =
                new String[] {
                    key,
                    LIMIT_COMMAND_STRING,
                    limitOffset.toString(),
                    limitCount.toString(),
                    DESC.toString(),
                    ALPHA_COMMAND_STRING
                };
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(eq(SortReadOnly), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String[]> response =
                service.sortReadOnly(
                        key,
                        SortOptions.builder()
                                .alpha()
                                .limit(new Limit(limitOffset, limitCount))
                                .orderBy(DESC)
                                .build());
        String[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortReadOnly_with_options_binary_returns_success() {
        // setup
        GlideString[] result = new GlideString[] {gs("1"), gs("2"), gs("3")};
        GlideString key = gs("key");
        Long limitOffset = 0L;
        Long limitCount = 2L;
        GlideString[] args =
                new GlideString[] {
                    key,
                    gs(LIMIT_COMMAND_STRING),
                    gs(limitOffset.toString()),
                    gs(limitCount.toString()),
                    gs(DESC.toString()),
                    gs(ALPHA_COMMAND_STRING)
                };
        CompletableFuture<GlideString[]> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<GlideString[]>submitNewCommand(eq(SortReadOnly), eq(args), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<GlideString[]> response =
                service.sortReadOnly(
                        key,
                        SortOptionsBinary.builder()
                                .alpha()
                                .limit(new Limit(limitOffset, limitCount))
                                .orderBy(DESC)
                                .build());
        GlideString[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortStore_returns_success() {
        // setup
        Long result = 5L;
        String key = "key";
        String destKey = "destKey";
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(
                        eq(Sort), eq(new String[] {key, STORE_COMMAND_STRING, destKey}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.sortStore(key, destKey);
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortStore_binary_returns_success() {
        // setup
        Long result = 5L;
        GlideString key = gs("key");
        GlideString destKey = gs("destKey");
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(
                        eq(Sort), eq(new GlideString[] {key, gs(STORE_COMMAND_STRING), destKey}), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response = service.sortStore(key, destKey);
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortStore_with_options_returns_success() {
        // setup
        Long result = 5L;
        String key = "key";
        String destKey = "destKey";
        Long limitOffset = 0L;
        Long limitCount = 2L;
        String[] args =
                new String[] {
                    key,
                    LIMIT_COMMAND_STRING,
                    limitOffset.toString(),
                    limitCount.toString(),
                    DESC.toString(),
                    ALPHA_COMMAND_STRING,
                    STORE_COMMAND_STRING,
                    destKey
                };
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(Sort), eq(args), any())).thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response =
                service.sortStore(
                        key,
                        destKey,
                        SortOptions.builder()
                                .alpha()
                                .limit(new Limit(limitOffset, limitCount))
                                .orderBy(DESC)
                                .build());
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void sortStore_with_options_binary_returns_success() {
        // setup
        Long result = 5L;
        GlideString key = gs("key");
        GlideString destKey = gs("destKey");
        Long limitOffset = 0L;
        Long limitCount = 2L;
        GlideString[] args =
                new GlideString[] {
                    key,
                    gs(LIMIT_COMMAND_STRING),
                    gs(limitOffset.toString()),
                    gs(limitCount.toString()),
                    gs(DESC.toString()),
                    gs(ALPHA_COMMAND_STRING),
                    gs(STORE_COMMAND_STRING),
                    destKey
                };
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(result);

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(eq(Sort), eq(args), any())).thenReturn(testResponse);

        // exercise
        CompletableFuture<Long> response =
                service.sortStore(
                        key,
                        destKey,
                        SortOptionsBinary.builder()
                                .alpha()
                                .limit(new Limit(limitOffset, limitCount))
                                .orderBy(DESC)
                                .build());
        Long payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(result, payload);
    }

    @SneakyThrows
    @Test
    public void scan_new_cursor() {
        CommandManager.ClusterScanCursorDetail mockCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockCursor.getCursorHandle()).thenReturn("1");

        final Object[] result = new Object[] {mockCursor.getCursorHandle(), new Object[] {"foo"}};
        final CompletableFuture<Object[]> testResponse = CompletableFuture.completedFuture(result);
        when(commandManager.<Object[]>submitClusterScan(
                        eq(ClusterScanCursor.INITIAL_CURSOR_INSTANCE),
                        eq(ScanOptions.builder().build()),
                        any()))
                .thenReturn(testResponse);

        final CompletableFuture<Object[]> actualResponse =
                service.scan(ClusterScanCursor.initialCursor());
        assertEquals(
                mockCursor.getCursorHandle(),
                ((CommandManager.ClusterScanCursorDetail) actualResponse.get()[0]).getCursorHandle());
    }

    @SneakyThrows
    @Test
    public void scan_existing_cursor() {
        CommandManager.ClusterScanCursorDetail mockCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockCursor.getCursorHandle()).thenReturn("1");

        CommandManager.ClusterScanCursorDetail mockResultCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockResultCursor.getCursorHandle()).thenReturn("2");

        final Object[] result = new Object[] {mockResultCursor.getCursorHandle(), new Object[] {"foo"}};
        final CompletableFuture<Object[]> testResponse = CompletableFuture.completedFuture(result);
        when(commandManager.<Object[]>submitClusterScan(
                        eq(mockCursor), eq(ScanOptions.builder().build()), any()))
                .thenReturn(testResponse);

        CompletableFuture<Object[]> actualResponse = service.scan(mockCursor);
        assertEquals(
                mockResultCursor.getCursorHandle(),
                ((CommandManager.ClusterScanCursorDetail) actualResponse.get()[0]).getCursorHandle());
    }

    @SneakyThrows
    @Test
    public void scan_binary_existing_cursor() {
        CommandManager.ClusterScanCursorDetail mockCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockCursor.getCursorHandle()).thenReturn("1");

        CommandManager.ClusterScanCursorDetail mockResultCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockResultCursor.getCursorHandle()).thenReturn("2");

        final Object[] result =
                new Object[] {mockResultCursor.getCursorHandle(), new Object[] {gs("foo")}};
        final CompletableFuture<Object[]> testResponse = CompletableFuture.completedFuture(result);
        when(commandManager.<Object[]>submitClusterScan(
                        eq(mockCursor), eq(ScanOptions.builder().build()), any()))
                .thenReturn(testResponse);

        CompletableFuture<Object[]> actualResponse = service.scan(mockCursor);
        Object[] payload = actualResponse.get();
        assertEquals(
                mockResultCursor.getCursorHandle(),
                ((CommandManager.ClusterScanCursorDetail) payload[0]).getCursorHandle());
        assertArrayEquals(new Object[] {gs("foo")}, (Object[]) payload[1]);
    }

    @SneakyThrows
    @Test
    public void scan_new_cursor_options() {
        CommandManager.ClusterScanCursorDetail mockCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockCursor.getCursorHandle()).thenReturn("1");

        final Object[] result = new Object[] {mockCursor.getCursorHandle(), new Object[] {"foo"}};
        final CompletableFuture<Object[]> testResponse = CompletableFuture.completedFuture(result);
        when(commandManager.<Object[]>submitClusterScan(
                        eq(ClusterScanCursor.INITIAL_CURSOR_INSTANCE),
                        eq(
                                ScanOptions.builder()
                                        .matchPattern("key:*")
                                        .count(10L)
                                        .type(ScanOptions.ObjectType.STRING)
                                        .build()),
                        any()))
                .thenReturn(testResponse);

        final CompletableFuture<Object[]> actualResponse =
                service.scan(
                        ClusterScanCursor.initialCursor(),
                        ScanOptions.builder()
                                .matchPattern("key:*")
                                .count(10L)
                                .type(ScanOptions.ObjectType.STRING)
                                .build());

        assertEquals(
                mockCursor.getCursorHandle(),
                ((CommandManager.ClusterScanCursorDetail) actualResponse.get()[0]).getCursorHandle());
    }

    @SneakyThrows
    @Test
    public void scan_existing_cursor_options() {
        CommandManager.ClusterScanCursorDetail mockCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockCursor.getCursorHandle()).thenReturn("1");

        CommandManager.ClusterScanCursorDetail mockResultCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockResultCursor.getCursorHandle()).thenReturn("2");

        final Object[] result = new Object[] {mockResultCursor.getCursorHandle(), new Object[] {"foo"}};
        final CompletableFuture<Object[]> testResponse = CompletableFuture.completedFuture(result);
        when(commandManager.<Object[]>submitClusterScan(
                        eq(mockCursor),
                        eq(
                                ScanOptions.builder()
                                        .matchPattern("key:*")
                                        .count(10L)
                                        .type(ScanOptions.ObjectType.STRING)
                                        .build()),
                        any()))
                .thenReturn(testResponse);

        CompletableFuture<Object[]> actualResponse =
                service.scan(
                        mockCursor,
                        ScanOptions.builder()
                                .matchPattern("key:*")
                                .count(10L)
                                .type(ScanOptions.ObjectType.STRING)
                                .build());
        assertEquals(
                mockResultCursor.getCursorHandle(),
                ((CommandManager.ClusterScanCursorDetail) actualResponse.get()[0]).getCursorHandle());
    }

    @SneakyThrows
    @Test
    public void scan_binary_existing_cursor_options() {
        CommandManager.ClusterScanCursorDetail mockCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockCursor.getCursorHandle()).thenReturn("1");

        CommandManager.ClusterScanCursorDetail mockResultCursor =
                Mockito.mock(CommandManager.ClusterScanCursorDetail.class);
        when(mockResultCursor.getCursorHandle()).thenReturn("2");

        final Object[] result =
                new Object[] {mockResultCursor.getCursorHandle(), new Object[] {gs("foo")}};
        final CompletableFuture<Object[]> testResponse = CompletableFuture.completedFuture(result);
        when(commandManager.<Object[]>submitClusterScan(
                        eq(mockCursor),
                        eq(
                                ScanOptions.builder()
                                        .matchPattern("key:*")
                                        .count(10L)
                                        .type(ScanOptions.ObjectType.STRING)
                                        .build()),
                        any()))
                .thenReturn(testResponse);

        CompletableFuture<Object[]> actualResponse =
                service.scan(
                        mockCursor,
                        ScanOptions.builder()
                                .matchPattern("key:*")
                                .count(10L)
                                .type(ScanOptions.ObjectType.STRING)
                                .build());
        Object[] payload = actualResponse.get();
        assertEquals(
                mockResultCursor.getCursorHandle(),
                ((CommandManager.ClusterScanCursorDetail) payload[0]).getCursorHandle());
        assertArrayEquals(new Object[] {gs("foo")}, (Object[]) payload[1]);
    }

    @SneakyThrows
    @Test
    public void invokeScript_returns_success() {
        // setup
        Script script = mock(Script.class);
        String hash = UUID.randomUUID().toString();
        when(script.getHash()).thenReturn(hash);
        String payload = "hello";

        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.submitScript(eq(script), eq(createList()), eq(createList()), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.invokeScript(script);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void invokeScript_with_ScriptOptions_returns_success() {
        // setup
        Script script = mock(Script.class);
        String hash = UUID.randomUUID().toString();
        when(script.getHash()).thenReturn(hash);
        String payload = "hello";

        ScriptOptions options =
                ScriptOptions.builder().key("key1").key("key2").arg("arg1").arg("arg2").build();

        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.submitScript(
                        eq(script),
                        eq(createList(gs("key1"), gs("key2"))),
                        eq(createList(gs("arg1"), gs("arg2"))),
                        any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.invokeScript(script, options);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void invokeScript_with_ScriptOptionsGlideString_returns_success() {
        // setup
        Script script = mock(Script.class);
        String hash = UUID.randomUUID().toString();
        when(script.getHash()).thenReturn(hash);
        GlideString payload = gs("hello");

        ScriptOptionsGlideString options =
                ScriptOptionsGlideString.builder()
                        .key(gs("key1"))
                        .key(gs("key2"))
                        .arg(gs("arg1"))
                        .arg(gs("arg2"))
                        .build();

        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.submitScript(
                        eq(script),
                        eq(createList(gs("key1"), gs("key2"))),
                        eq(createList(gs("arg1"), gs("arg2"))),
                        any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.invokeScript(script, options);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void invokeScript_with_route_returns_success() {
        // setup
        Script script = mock(Script.class);
        String hash = UUID.randomUUID().toString();
        when(script.getHash()).thenReturn(hash);
        String payload = "hello";
        SingleNodeRoute route = RANDOM;

        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.submitScript(eq(script), eq(createList()), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.invokeScript(script, route);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void invokeScript_with_route_args_returns_success() {
        // setup
        Script script = mock(Script.class);
        String hash = UUID.randomUUID().toString();
        when(script.getHash()).thenReturn(hash);
        String payload = "hello";
        SingleNodeRoute route = RANDOM;

        ScriptArgOptions options = ScriptArgOptions.builder().arg("arg1").arg("arg2").build();

        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.submitScript(
                        eq(script), eq(createList(gs("arg1"), gs("arg2"))), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.invokeScript(script, options, route);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void invokeScriptBinary_with_route_args_returns_success() {
        // setup
        Script script = mock(Script.class);
        String hash = UUID.randomUUID().toString();
        when(script.getHash()).thenReturn(hash);
        GlideString payload = gs("hello");
        SingleNodeRoute route = RANDOM;

        ScriptArgOptionsGlideString options =
                ScriptArgOptionsGlideString.builder().arg(gs("arg1")).arg(gs("arg2")).build();

        CompletableFuture<Object> testResponse = new CompletableFuture<>();
        testResponse.complete(payload);

        // match on protobuf request
        when(commandManager.submitScript(
                        eq(script), eq(createList(gs("arg1"), gs("arg2"))), eq(route), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Object> response = service.invokeScript(script, options, route);

        // verify
        assertEquals(testResponse, response);
        assertEquals(payload, response.get());
    }

    @SneakyThrows
    @Test
    public void scriptExists_returns_success() {
        // setup
        String hash = UUID.randomUUID().toString();
        String[] sha1s = {hash};
        Boolean[] value = {true};

        CompletableFuture<Boolean[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Boolean[]>submitNewCommand(eq(ScriptExists), eq(sha1s), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Boolean[]> response = service.scriptExists(sha1s);
        Boolean[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void scriptExists_with_route_returns_success() {
        // setup
        String hash = UUID.randomUUID().toString();
        String[] sha1s = {hash};
        Boolean[] value = {true};

        CompletableFuture<Boolean[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Boolean[]>submitNewCommand(eq(ScriptExists), eq(sha1s), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Boolean[]> response = service.scriptExists(sha1s, RANDOM);
        Boolean[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void scriptExists_binary_returns_success() {
        // setup
        GlideString hash = gs(UUID.randomUUID().toString());
        GlideString[] sha1s = {hash};
        Boolean[] value = {true};

        CompletableFuture<Boolean[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Boolean[]>submitNewCommand(eq(ScriptExists), eq(sha1s), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Boolean[]> response = service.scriptExists(sha1s);
        Boolean[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void scriptExists_binary_with_route_returns_success() {
        // setup
        GlideString hash = gs(UUID.randomUUID().toString());
        GlideString[] sha1s = {hash};
        Boolean[] value = {true};

        CompletableFuture<Boolean[]> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<Boolean[]>submitNewCommand(eq(ScriptExists), eq(sha1s), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Boolean[]> response = service.scriptExists(sha1s, RANDOM);
        Boolean[] payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, payload);
    }

    @SneakyThrows
    @Test
    public void scriptFlush_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ScriptFlush), eq(new String[0]), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.scriptFlush(ALL_PRIMARIES);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void scriptFlush_with_mode_and_route_returns_success() {
        // setup
        String[] args = new String[] {ASYNC.toString()};
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ScriptFlush), eq(args), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.scriptFlush(ASYNC, ALL_PRIMARIES);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void scriptKill_with_route_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ScriptKill), eq(new String[0]), eq(ALL_PRIMARIES), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.scriptKill(ALL_PRIMARIES);
        String payload = response.get();

        // verify
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void ssubscribe_returns_success() {
        // setup
        CompletableFuture<Void> testResponse = new CompletableFuture<>();
        testResponse.complete(null);

        // match on protobuf request
        when(commandManager.<Void>submitNewCommand(eq(SSubscribeBlocking), any(String[].class), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Void> response = service.ssubscribe(createSet("channel1", "channel2"), 5000);

        // verify
        assertNull(response.get());
    }

    @SneakyThrows
    @Test
    public void sunsubscribe_blocking_returns_success() {
        // setup
        CompletableFuture<Void> testResponse = new CompletableFuture<>();
        testResponse.complete(null);

        // match on protobuf request
        when(commandManager.<Void>submitNewCommand(
                        eq(SUnsubscribeBlocking), any(String[].class), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Void> response = service.sunsubscribe(createSet("channel1"), 1000);

        // verify
        assertNull(response.get());
    }

    @SneakyThrows
    @Test
    public void clusterMeet_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterMeet), eq(new String[] {"192.168.1.100", "6379"}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterMeet(host, port) and block for result
        CompletableFuture<String> response = service.clusterMeet("192.168.1.100", 6379);
        String payload = response.get();

        // verify: returned future is the mocked one and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterMeet_with_route_returns_success() {
        // setup
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        ClusterValue<String> mockValue = ClusterValue.ofSingleValue(OK);
        testResponse.complete(mockValue);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(ClusterMeet), eq(new String[] {"192.168.1.100", "6379"}), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise: call clusterMeet(host, port, route) with RANDOM route
        CompletableFuture<ClusterValue<String>> response =
                service.clusterMeet("192.168.1.100", 6379, RANDOM);

        // verify: returned future matches mock and single value is OK
        assertEquals(testResponse, response);
        assertEquals(OK, response.get().getSingleValue());
    }

    @SneakyThrows
    @Test
    public void clusterForget_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);
        String nodeId = "1234567890abcdef1234567890abcdef12345678";

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterForget), eq(new String[] {nodeId}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterForget(nodeId) and block for result
        CompletableFuture<String> response = service.clusterForget(nodeId);
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterReplicate_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);
        String nodeId = "1234567890abcdef1234567890abcdef12345678";

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterReplicate), eq(new String[] {nodeId}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterReplicate(nodeId) and block for result
        CompletableFuture<String> response = service.clusterReplicate(nodeId);
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterReplicas_returns_success() {
        // setup
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        String[] replicas = new String[] {"replica1", "replica2"};
        testResponse.complete(replicas);
        String nodeId = "1234567890abcdef1234567890abcdef12345678";

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(
                        eq(ClusterReplicas), eq(new String[] {nodeId}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterReplicas(nodeId) and block for result
        CompletableFuture<String[]> response = service.clusterReplicas(nodeId);

        // verify: returned replica list matches mock
        assertArrayEquals(replicas, response.get());
    }

    @SneakyThrows
    @Test
    public void clusterCountFailureReports_returns_success() {
        // setup
        CompletableFuture<Long> testResponse = new CompletableFuture<>();
        testResponse.complete(5L);
        String nodeId = "1234567890abcdef1234567890abcdef12345678";

        // match on protobuf request
        when(commandManager.<Long>submitNewCommand(
                        eq(ClusterCountFailureReports), eq(new String[] {nodeId}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterCountFailureReports(nodeId) and block for result
        CompletableFuture<Long> response = service.clusterCountFailureReports(nodeId);

        // verify: returned failure report count is 5
        assertEquals(5L, response.get());
    }

    @SneakyThrows
    @Test
    public void clusterFailover_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ClusterFailover), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call clusterFailover() with no options and block for result
        CompletableFuture<String> response = service.clusterFailover();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterFailover_with_options_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterFailover), eq(new String[] {"FORCE"}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterFailover(FORCE) and block for result
        CompletableFuture<String> response = service.clusterFailover(ClusterFailoverOptions.FORCE);
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterSetSlot_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);
        String nodeId = "1234567890abcdef1234567890abcdef12345678";

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterSetslot), eq(new String[] {"1234", "MIGRATING", nodeId}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterSetSlot(slot, migrating(nodeId)) and block for result
        CompletableFuture<String> response =
                service.clusterSetSlot(1234, ClusterSetSlotOptions.migrating(nodeId));
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterBumpEpoch_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete("BUMPED");

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ClusterBumpEpoch), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call clusterBumpEpoch() and block for result
        CompletableFuture<String> response = service.clusterBumpEpoch();
        String payload = response.get();

        // verify: returned future matches mock and payload is BUMPED
        assertEquals(testResponse, response);
        assertEquals("BUMPED", payload);
    }

    @SneakyThrows
    @Test
    public void clusterSetConfigEpoch_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterSetConfigEpoch), eq(new String[] {"123"}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterSetConfigEpoch(123) and block for result
        CompletableFuture<String> response = service.clusterSetConfigEpoch(123);
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterFlushSlots_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ClusterFlushSlots), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call clusterFlushSlots() and block for result
        CompletableFuture<String> response = service.clusterFlushSlots();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterReset_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ClusterReset), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call clusterReset() with no options and block for result
        CompletableFuture<String> response = service.clusterReset();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterReset_with_options_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(ClusterReset), eq(new String[] {"SOFT"}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterReset(SOFT) and block for result
        CompletableFuture<String> response = service.clusterReset(ClusterResetOptions.SOFT);
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void readonly_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ReadOnly), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call readonly() and block for result
        CompletableFuture<String> response = service.readonly();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void readwrite_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ReadWrite), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call readwrite() and block for result
        CompletableFuture<String> response = service.readwrite();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void asking_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(Asking), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call asking() and block for result
        CompletableFuture<String> response = service.asking();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterSaveConfig_returns_success() {
        // setup
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(OK);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(ClusterSaveConfig), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise: call clusterSaveConfig() and block for result
        CompletableFuture<String> response = service.clusterSaveConfig();
        String payload = response.get();

        // verify: returned future matches mock and payload is OK
        assertEquals(testResponse, response);
        assertEquals(OK, payload);
    }

    @SneakyThrows
    @Test
    public void clusterSaveConfig_with_route_returns_success() {
        // setup
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        ClusterValue<String> mockValue = ClusterValue.ofSingleValue(OK);
        testResponse.complete(mockValue);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(ClusterSaveConfig), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise: call clusterSaveConfig(RANDOM) and block for result
        CompletableFuture<ClusterValue<String>> response = service.clusterSaveConfig(RANDOM);

        // verify: returned future matches mock and single value is OK
        assertEquals(testResponse, response);
        assertEquals(OK, response.get().getSingleValue());
    }

    @SneakyThrows
    @Test
    public void clusterGetKeysInSlot_returns_success() {
        // setup
        CompletableFuture<String[]> testResponse = new CompletableFuture<>();
        String[] keys = new String[] {"key1", "key2", "key3"};
        testResponse.complete(keys);

        // match on protobuf request
        when(commandManager.<String[]>submitNewCommand(
                        eq(ClusterGetKeysInSlot), eq(new String[] {"1234", "10"}), any()))
                .thenReturn(testResponse);

        // exercise: call clusterGetKeysInSlot(slot, count) and block for result
        CompletableFuture<String[]> response = service.clusterGetKeysInSlot(1234, 10);

        // verify: returned key array matches mock
        assertArrayEquals(keys, response.get());
    }

    @SneakyThrows
    @Test
    public void sunsubscribe_lazy_returns_success() {
        // setup
        CompletableFuture<Void> testResponse = new CompletableFuture<>();
        testResponse.complete(null);

        // match on protobuf request
        when(commandManager.<Void>submitNewCommand(
                        eq(command_request.CommandRequestOuterClass.RequestType.SUnsubscribe),
                        any(String[].class),
                        any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<Void> response = service.sunsubscribeLazy(createSet("channel1"));

        // verify
        assertNull(response.get());
    }

    // TODO #6166: Move to shared tests.
    @SneakyThrows
    @Test
    public void memoryDoctor_returns_success() {
        // setup
        ClusterValue<String> value =
                ClusterValue.ofMultiValue(createMap("node1:6379", "No memory issues detected"));
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(MemoryDoctor), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.memoryDoctor();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void memoryDoctor_with_route_returns_success() {
        // setup
        ClusterValue<String> value = ClusterValue.ofSingleValue("No memory issues detected");
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(MemoryDoctor), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.memoryDoctor(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void memoryMallocStats_returns_success() {
        // setup
        ClusterValue<String> value =
                ClusterValue.ofMultiValue(createMap("node1:6379", "jemalloc stats"));
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(MemoryMallocStats), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.memoryMallocStats();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void memoryMallocStats_with_route_returns_success() {
        // setup
        ClusterValue<String> value = ClusterValue.ofSingleValue("jemalloc stats");
        CompletableFuture<ClusterValue<String>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<String>>submitNewCommand(
                        eq(MemoryMallocStats), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<String>> response = service.memoryMallocStats(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void memoryPurge_returns_success() {
        // setup
        String value = OK;
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(eq(MemoryPurge), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.memoryPurge();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SneakyThrows
    @Test
    public void memoryPurge_with_route_returns_success() {
        // setup
        String value = OK;
        CompletableFuture<String> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<String>submitNewCommand(
                        eq(MemoryPurge), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<String> response = service.memoryPurge(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SuppressWarnings("unchecked")
    @SneakyThrows
    @Test
    public void memoryStats_returns_success() {
        // setup
        Map<String, Object> statsMap = createMap("peak.allocated", 1024L, "total.allocated", 512L);
        ClusterValue<Map<String, Object>> value =
                ClusterValue.ofMultiValue(createMap("node1:6379", statsMap));
        CompletableFuture<ClusterValue<Map<String, Object>>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<String, Object>>>submitNewCommand(
                        eq(MemoryStats), eq(new String[0]), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<String, Object>>> response = service.memoryStats();

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @SuppressWarnings("unchecked")
    @SneakyThrows
    @Test
    public void memoryStats_with_route_returns_success() {
        // setup
        Map<String, Object> statsMap = createMap("peak.allocated", 1024L, "total.allocated", 512L);
        ClusterValue<Map<String, Object>> value = ClusterValue.ofSingleValue(statsMap);
        CompletableFuture<ClusterValue<Map<String, Object>>> testResponse = new CompletableFuture<>();
        testResponse.complete(value);

        // match on protobuf request
        when(commandManager.<ClusterValue<Map<String, Object>>>submitNewCommand(
                        eq(MemoryStats), eq(new String[0]), eq(RANDOM), any()))
                .thenReturn(testResponse);

        // exercise
        CompletableFuture<ClusterValue<Map<String, Object>>> response = service.memoryStats(RANDOM);

        // verify
        assertEquals(testResponse, response);
        assertEquals(value, response.get());
    }

    @Test
    public void slotForKey_handles_empty_hash_tag() throws Exception {
        java.lang.reflect.Method m =
                GlideClusterClient.class.getDeclaredMethod("slotForKey", byte[].class);
        m.setAccessible(true);

        // An empty hash tag ("{}") must not consume a later '}'. The first '}' after
        // the first '{' closes the tag; an empty tag hashes the whole key. Slot values
        // are the server's CLUSTER KEYSLOT results.
        assertEquals(15441, m.invoke(null, (Object) "{}user}:1".getBytes(StandardCharsets.UTF_8)));
        assertEquals(13650, m.invoke(null, (Object) "{}{a}".getBytes(StandardCharsets.UTF_8)));
        // Non-empty tag and no tag are unaffected.
        assertEquals(5061, m.invoke(null, (Object) "foo{bar}baz".getBytes(StandardCharsets.UTF_8)));
        assertEquals(8106, m.invoke(null, (Object) "{user1}".getBytes(StandardCharsets.UTF_8)));
        // First '}' closes the tag ("{bar"); a '{' with no closing '}' hashes the whole key.
        assertEquals(4015, m.invoke(null, (Object) "foo{{bar}}zap".getBytes(StandardCharsets.UTF_8)));
        assertEquals(4092, m.invoke(null, (Object) "{".getBytes(StandardCharsets.UTF_8)));
    }
}
