/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api;

import static command_request.CommandRequestOuterClass.RequestType.Asking;
import static command_request.CommandRequestOuterClass.RequestType.BgRewriteAof;
import static command_request.CommandRequestOuterClass.RequestType.BgSave;
import static command_request.CommandRequestOuterClass.RequestType.ClientGetName;
import static command_request.CommandRequestOuterClass.RequestType.ClientId;
import static command_request.CommandRequestOuterClass.RequestType.ClientPause;
import static command_request.CommandRequestOuterClass.RequestType.ClientTrackingInfo;
import static command_request.CommandRequestOuterClass.RequestType.ClientUnpause;
import static command_request.CommandRequestOuterClass.RequestType.ClusterAddSlots;
import static command_request.CommandRequestOuterClass.RequestType.ClusterAddSlotsRange;
import static command_request.CommandRequestOuterClass.RequestType.ClusterBumpEpoch;
import static command_request.CommandRequestOuterClass.RequestType.ClusterCountFailureReports;
import static command_request.CommandRequestOuterClass.RequestType.ClusterCountKeysInSlot;
import static command_request.CommandRequestOuterClass.RequestType.ClusterDelSlots;
import static command_request.CommandRequestOuterClass.RequestType.ClusterDelSlotsRange;
import static command_request.CommandRequestOuterClass.RequestType.ClusterFailover;
import static command_request.CommandRequestOuterClass.RequestType.ClusterFlushSlots;
import static command_request.CommandRequestOuterClass.RequestType.ClusterForget;
import static command_request.CommandRequestOuterClass.RequestType.ClusterGetKeysInSlot;
import static command_request.CommandRequestOuterClass.RequestType.ClusterInfo;
import static command_request.CommandRequestOuterClass.RequestType.ClusterKeySlot;
import static command_request.CommandRequestOuterClass.RequestType.ClusterLinks;
import static command_request.CommandRequestOuterClass.RequestType.ClusterMeet;
import static command_request.CommandRequestOuterClass.RequestType.ClusterMyId;
import static command_request.CommandRequestOuterClass.RequestType.ClusterMyShardId;
import static command_request.CommandRequestOuterClass.RequestType.ClusterNodes;
import static command_request.CommandRequestOuterClass.RequestType.ClusterReplicas;
import static command_request.CommandRequestOuterClass.RequestType.ClusterReplicate;
import static command_request.CommandRequestOuterClass.RequestType.ClusterReset;
import static command_request.CommandRequestOuterClass.RequestType.ClusterSaveConfig;
import static command_request.CommandRequestOuterClass.RequestType.ClusterSetConfigEpoch;
import static command_request.CommandRequestOuterClass.RequestType.ClusterSetslot;
import static command_request.CommandRequestOuterClass.RequestType.ClusterShards;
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
import static command_request.CommandRequestOuterClass.RequestType.GetSubscriptions;
import static command_request.CommandRequestOuterClass.RequestType.Info;
import static command_request.CommandRequestOuterClass.RequestType.Keys;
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
import static command_request.CommandRequestOuterClass.RequestType.Reset;
import static command_request.CommandRequestOuterClass.RequestType.SPublish;
import static command_request.CommandRequestOuterClass.RequestType.SSubscribe;
import static command_request.CommandRequestOuterClass.RequestType.SSubscribeBlocking;
import static command_request.CommandRequestOuterClass.RequestType.SUnsubscribe;
import static command_request.CommandRequestOuterClass.RequestType.SUnsubscribeBlocking;
import static command_request.CommandRequestOuterClass.RequestType.Save;
import static command_request.CommandRequestOuterClass.RequestType.ScriptExists;
import static command_request.CommandRequestOuterClass.RequestType.ScriptFlush;
import static command_request.CommandRequestOuterClass.RequestType.ScriptKill;
import static command_request.CommandRequestOuterClass.RequestType.Select;
import static command_request.CommandRequestOuterClass.RequestType.Time;
import static command_request.CommandRequestOuterClass.RequestType.UnWatch;
import static command_request.CommandRequestOuterClass.RequestType.Wait;
import static command_request.CommandRequestOuterClass.RequestType.WaitAof;
import static glide.api.commands.ServerManagementCommands.VERSION_VALKEY_API;
import static glide.api.models.GlideString.gs;
import static glide.api.models.commands.function.FunctionListOptions.LIBRARY_NAME_VALKEY_API;
import static glide.api.models.commands.function.FunctionListOptions.WITH_CODE_VALKEY_API;
import static glide.api.models.commands.function.FunctionLoadOptions.REPLACE;
import static glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute.ALL_PRIMARIES;
import static glide.internal.ValkeyKeywords.CANCEL;
import static glide.internal.ValkeyKeywords.SCHEDULE;
import static glide.utils.ArrayTransformUtils.castArray;
import static glide.utils.ArrayTransformUtils.castMapOfArrays;
import static glide.utils.ArrayTransformUtils.concatenateArrays;
import static glide.utils.ArrayTransformUtils.convertMapToKeyValueStringArray;

import glide.api.commands.ClusterAdminCommands;
import glide.api.commands.ClusterManagementClusterCommands;
import glide.api.commands.ClusterOperationsCommands;
import glide.api.commands.ConnectionControlCommands;
import glide.api.commands.ConnectionManagementClusterCommands;
import glide.api.commands.GenericClusterCommands;
import glide.api.commands.NodeManagementCommands;
import glide.api.commands.PubSubClusterCommands;
import glide.api.commands.ScriptingAndFunctionsClusterCommands;
import glide.api.commands.ServerManagementClusterCommands;
import glide.api.commands.TransactionsClusterCommands;
import glide.api.logging.Logger;
import glide.api.models.ClusterBatch;
import glide.api.models.ClusterTransaction;
import glide.api.models.ClusterValue;
import glide.api.models.GlideString;
import glide.api.models.NodeResult;
import glide.api.models.Script;
import glide.api.models.commands.ClientPauseMode;
import glide.api.models.commands.FlushMode;
import glide.api.models.commands.InfoOptions.Section;
import glide.api.models.commands.ScriptArgOptions;
import glide.api.models.commands.ScriptArgOptionsGlideString;
import glide.api.models.commands.batch.ClusterBatchOptions;
import glide.api.models.commands.cluster.ClusterFailoverOptions;
import glide.api.models.commands.cluster.ClusterResetOptions;
import glide.api.models.commands.cluster.ClusterSetSlotOptions;
import glide.api.models.commands.function.FunctionRestorePolicy;
import glide.api.models.commands.scan.ClusterScanCursor;
import glide.api.models.commands.scan.ScanOptions;
import glide.api.models.configuration.BackoffStrategy;
import glide.api.models.configuration.BaseClientConfiguration;
import glide.api.models.configuration.ClusterSubscriptionConfiguration;
import glide.api.models.configuration.GlideClusterClientConfiguration;
import glide.api.models.configuration.PubSubState;
import glide.api.models.configuration.PubSubStateImpl;
import glide.api.models.configuration.RequestRoutingConfiguration.MultiNodeRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.Route;
import glide.api.models.configuration.RequestRoutingConfiguration.SimpleSingleNodeRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SingleNodeRoute;
import glide.api.models.configuration.ServerCredentials;
import glide.ffi.resolvers.ClusterScanCursorResolver;
import glide.managers.CommandManager;
import glide.utils.ArgsBuilder;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;
import java.util.EnumSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import lombok.NonNull;
import response.ResponseOuterClass.Response;

/**
 * Client used for connection to cluster servers.<br>
 * Use {@link #createClient} to request a client.
 *
 * @see For full documentation refer to <a
 *     href="https://glide.valkey.io/how-to/client-initialization/#cluster">Valkey GLIDE
 *     Documentation</a>.
 */
public class GlideClusterClient extends BaseClient
        implements ClusterAdminCommands,
                ClusterOperationsCommands,
                ConnectionControlCommands,
                ConnectionManagementClusterCommands,
                GenericClusterCommands,
                NodeManagementCommands,
                PubSubClusterCommands,
                ScriptingAndFunctionsClusterCommands,
                ServerManagementClusterCommands,
                TransactionsClusterCommands,
                ClusterManagementClusterCommands {

    /** Constructor using ClientParams from BaseClient. */
    protected GlideClusterClient(ClientBuilder builder) {
        super(builder);
    }

    /**
     * Creates a new {@link GlideClusterClient} instance and establishes connections to a Valkey
     * Cluster.
     *
     * @param config The configuration options for the client, including cluster addresses,
     *     authentication credentials, TLS settings, periodic checks, and Pub/Sub subscriptions.
     * @return A Future that resolves to a connected {@link GlideClusterClient} instance.
     * @remarks Use this static method to create and connect a {@link GlideClusterClient} to a Valkey
     *     Cluster. The client will automatically handle connection establishment, including cluster
     *     topology discovery and handling of authentication and TLS configurations.
     *     <ul>
     *       <li><b>Cluster Topology Discovery</b>: The client will automatically discover the cluster
     *           topology based on the seed addresses provided.
     *       <li><b>Authentication</b>: If {@link ServerCredentials} are provided, the client will
     *           attempt to authenticate using the specified username and password.
     *       <li><b>TLS</b>: If {@link
     *           BaseClientConfiguration.BaseClientConfigurationBuilder#useTLS(boolean)} is set to
     *           <code>true</code>, the client will establish secure connections using TLS.
     *       <li><b>Pub/Sub Subscriptions</b>: Any channels or patterns specified in {@link
     *           ClusterSubscriptionConfiguration} will be subscribed to upon connection.
     *       <li><b>Reconnection Strategy</b>: The {@link BackoffStrategy} settings define how the
     *           client will attempt to reconnect in case of disconnections.
     *     </ul>
     *
     * @example
     *     <pre>{@code
     * GlideClusterClientConfiguration config =
     *     GlideClusterClientConfiguration.builder()
     *         .address(node1address)
     *         .address(node2address)
     *         .useTLS(true)
     *         .readFrom(ReadFrom.PREFER_REPLICA)
     *         .credentials(credentialsConfiguration)
     *         .requestTimeout(2000)
     *         .clientName("GLIDE")
     *         .subscriptionConfiguration(
     *             ClusterSubscriptionConfiguration.builder()
     *                 .subscription(EXACT, "notifications")
     *                 .subscription(EXACT, "news")
     *                 .subscription(SHARDED, "data")
     *                 .callback(callback)
     *                 .build())
     *         .inflightRequestsLimit(1000)
     *         .build();
     * GlideClusterClient client = GlideClusterClient.createClient(config).get();
     * }</pre>
     */
    public static CompletableFuture<GlideClusterClient> createClient(
            @NonNull GlideClusterClientConfiguration config) {
        return BaseClient.createClient(config, GlideClusterClient::new);
    }

    /**
     * Acquire an isolated scope (dedicated connection) for operations requiring per-connection server
     * state (WATCH/MULTI/EXEC, CLIENT TRACKING, blocking commands).
     *
     * <p>In cluster mode, the scope connection is opened to the primary node for the relevant slot.
     * The scope is pinned to a single slot after the first keyed command.
     *
     * @param timeout maximum time to wait for a scope to become available
     * @param routingKey the key whose hash slot determines which node the scope connects to, and
     *     against which the scope's first keyed command is validated (a command for a different slot
     *     is rejected locally with CROSSSLOT). May be null, in which case the scope starts
     *     unconstrained (slot 0 selects only the initial connection target): the first keyed command
     *     may target any slot and pins the scope to it, after which later keyed commands for a
     *     different slot receive CROSSSLOT.
     * @return a Future resolving to an {@link glide.api.models.scope.IsolatedScope}
     */
    public CompletableFuture<glide.api.models.scope.IsolatedScope> scopedConnection(
            @NonNull java.time.Duration timeout, String routingKey) {
        long clientId = connectionManager.getNativeClientHandle();
        byte[] connBytes = connectionManager.getConnectionRequestBytes();
        if (connBytes == null) {
            CompletableFuture<glide.api.models.scope.IsolatedScope> f = new CompletableFuture<>();
            f.completeExceptionally(new IllegalStateException("Client not connected"));
            return f;
        }

        // A routing key is optional; when absent, a cluster scope stays
        // unconstrained (any primary) rather than being pinned to a slot. Presence
        // is carried in a separate flag so slot 0 is a real value, not "unset".
        boolean hasRoutingSlot = routingKey != null;
        int routingSlot = hasRoutingSlot ? slotForKey(routingKey.getBytes(StandardCharsets.UTF_8)) : 0;

        CompletableFuture<Object> future = new CompletableFuture<>();
        long callbackId = glide.internal.AsyncRegistry.register(future, 0, clientId, 0);
        int rc =
                glide.ffi.resolvers.GlideScopeResolver.glideScopeAcquire(
                        clientId, connBytes, hasRoutingSlot, routingSlot, timeout.toMillis(), callbackId);
        if (rc != 0) {
            future.completeExceptionally(
                    new IllegalArgumentException("Invalid connection request bytes"));
        }
        // The core keeps waiting after the caller cancels. Give back a scope it is
        // later granted, or its slot stays in use until the client closes.
        CompletableFuture<glide.api.models.scope.IsolatedScope> result = new CompletableFuture<>();
        future.whenComplete(
                (scopeId, err) -> {
                    if (err != null) {
                        result.completeExceptionally(err);
                        return;
                    }
                    glide.api.models.scope.IsolatedScope scope =
                            new glide.api.models.scope.IsolatedScope((Long) scopeId, clientId);
                    if (!result.complete(scope)) {
                        scope.close();
                    }
                });
        return result;
    }

    /** Convenience overload — no routing key, so the scope is unconstrained. */
    public CompletableFuture<glide.api.models.scope.IsolatedScope> scopedConnection(
            @NonNull java.time.Duration timeout) {
        return scopedConnection(timeout, null);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> customCommand(@NonNull String[] args) {
        // TODO if a command returns a map as a single value, ClusterValue misleads user
        return commandManager.submitCustomCommand(
                args, response -> ClusterValue.of(handleObjectOrNullResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> customCommand(@NonNull GlideString[] args) {
        // TODO if a command returns a map as a single value, ClusterValue misleads user
        return commandManager.submitCustomCommand(
                args, response -> ClusterValue.of(handleBinaryObjectOrNullResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> customCommand(
            @NonNull String[] args, @NonNull Route route) {
        return commandManager.submitCustomCommand(
                args, route, response -> handleCustomCommandResponse(route, response));
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> customCommand(
            @NonNull GlideString[] args, @NonNull Route route) {
        return commandManager.submitCustomCommand(
                args, route, response -> handleCustomCommandBinaryResponse(route, response));
    }

    @SuppressWarnings("unchecked")
    protected ClusterValue<Object> handleCustomCommandResponse(Route route, Response response) {
        if (route instanceof SingleNodeRoute) {
            return ClusterValue.ofSingleValue(handleObjectOrNullResponse(response));
        }
        if (response.hasConstantResponse()) {
            return ClusterValue.ofSingleValue(handleStringResponse(response));
        }
        Object data =
                handleValkeyResponse(Object.class, EnumSet.of(ResponseFlags.ENCODING_UTF8), response);
        if (data instanceof Map) {
            return ClusterValue.ofMultiValue((Map<String, Object>) data);
        }
        return ClusterValue.ofSingleValue(data);
    }

    @SuppressWarnings("unchecked")
    protected ClusterValue<Object> handleCustomCommandBinaryResponse(Route route, Response response) {
        if (route instanceof SingleNodeRoute) {
            return ClusterValue.ofSingleValue(handleBinaryObjectOrNullResponse(response));
        }
        if (response.hasConstantResponse()) {
            return ClusterValue.ofSingleValue(handleStringResponse(response));
        }
        Object data = handleValkeyResponse(Object.class, EnumSet.noneOf(ResponseFlags.class), response);
        if (data instanceof Map) {
            return ClusterValue.ofMultiValueBinary((Map<GlideString, Object>) data);
        }
        return ClusterValue.ofSingleValue(data);
    }

    @Deprecated
    @Override
    public CompletableFuture<Object[]> exec(@NonNull ClusterTransaction transaction) {
        if (transaction.isBinaryOutput()) {
            return commandManager.submitNewBatch(
                    transaction, true, Optional.empty(), this::handleArrayOrNullResponseBinary);
        } else {
            return commandManager.submitNewBatch(
                    transaction, true, Optional.empty(), this::handleArrayOrNullResponse);
        }
    }

    @Deprecated
    @Override
    public CompletableFuture<Object[]> exec(
            @NonNull ClusterTransaction transaction, @NonNull SingleNodeRoute route) {
        ClusterBatchOptions options = ClusterBatchOptions.builder().route(route).build();
        if (transaction.isBinaryOutput()) {
            return commandManager.submitNewBatch(
                    transaction, true, Optional.of(options), this::handleArrayOrNullResponseBinary);
        } else {
            return commandManager.submitNewBatch(
                    transaction, true, Optional.of(options), this::handleArrayOrNullResponse);
        }
    }

    @Override
    public CompletableFuture<Object[]> exec(@NonNull ClusterBatch batch, boolean raiseOnError) {
        if (batch.isBinaryOutput()) {
            return commandManager.submitNewBatch(
                    batch, raiseOnError, Optional.empty(), this::handleArrayOrNullResponseBinary);
        } else {
            return commandManager.submitNewBatch(
                    batch, raiseOnError, Optional.empty(), this::handleArrayOrNullResponse);
        }
    }

    @Override
    public CompletableFuture<Object[]> exec(
            @NonNull ClusterBatch batch, boolean raiseOnError, @NonNull ClusterBatchOptions options) {
        if (batch.isBinaryOutput()) {
            return commandManager.submitNewBatch(
                    batch, raiseOnError, Optional.of(options), this::handleArrayOrNullResponseBinary);
        } else {
            return commandManager.submitNewBatch(
                    batch, raiseOnError, Optional.of(options), this::handleArrayOrNullResponse);
        }
    }

    @Override
    public CompletableFuture<String> ping() {
        return commandManager.submitNewCommand(Ping, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> ping(@NonNull String message) {
        return commandManager.submitNewCommand(
                Ping, new String[] {message}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<GlideString> ping(@NonNull GlideString message) {
        return commandManager.submitNewCommand(
                Ping, new GlideString[] {message}, this::handleGlideStringResponse);
    }

    @Override
    public CompletableFuture<String> ping(@NonNull Route route) {
        return commandManager.submitNewCommand(
                Ping, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> ping(@NonNull String message, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Ping, new String[] {message}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<GlideString> ping(@NonNull GlideString message, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Ping, new GlideString[] {message}, route, this::handleGlideStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> info() {
        return commandManager.submitNewCommand(
                Info, EMPTY_STRING_ARRAY, response -> ClusterValue.of(handleMapResponse(response)));
    }

    public CompletableFuture<ClusterValue<String>> info(@NonNull Route route) {
        return commandManager.submitNewCommand(
                Info,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> info(@NonNull Section[] sections) {
        return commandManager.submitNewCommand(
                Info,
                Stream.of(sections).map(Enum::toString).toArray(String[]::new),
                response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> select(long index) {
        return commandManager.submitNewCommand(
                Select, new String[] {Long.toString(index)}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clientPause(long timeout) {
        return clientPause(timeout, ALL_PRIMARIES);
    }

    @Override
    public CompletableFuture<String> clientPause(long timeout, @NonNull ClientPauseMode mode) {
        return clientPause(timeout, mode, ALL_PRIMARIES);
    }

    @Override
    public CompletableFuture<String> clientPause(long timeout, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ClientPause, new String[] {Long.toString(timeout)}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clientPause(
            long timeout, @NonNull ClientPauseMode mode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ClientPause,
                new String[] {Long.toString(timeout), mode.getValkeyApi()},
                route,
                this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clientUnpause() {
        return clientUnpause(ALL_PRIMARIES);
    }

    @Override
    public CompletableFuture<String> clientUnpause(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClientUnpause, new String[0], route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> reset() {
        return commandManager.submitNewCommand(Reset, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> info(
            @NonNull Section[] sections, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Info,
                Stream.of(sections).map(Enum::toString).toArray(String[]::new),
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Map<String, NodeResult>> infoWithPartialResults() {
        return infoWithPartialResults(new Section[0]);
    }

    @Override
    public CompletableFuture<Map<String, NodeResult>> infoWithPartialResults(
            @NonNull MultiNodeRoute route) {
        return infoWithPartialResults(new Section[0], route);
    }

    @Override
    public CompletableFuture<Map<String, NodeResult>> infoWithPartialResults(
            @NonNull Section[] sections) {
        return commandManager.submitNewCommandWithPartialResults(
                Info,
                Stream.of(sections).map(Enum::toString).toArray(String[]::new),
                null,
                response -> NodeResult.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Map<String, NodeResult>> infoWithPartialResults(
            @NonNull Section[] sections, @NonNull MultiNodeRoute route) {
        return commandManager.submitNewCommandWithPartialResults(
                Info,
                Stream.of(sections).map(Enum::toString).toArray(String[]::new),
                route,
                response -> NodeResult.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Long> clientId() {
        return commandManager.submitNewCommand(ClientId, EMPTY_STRING_ARRAY, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Long>> clientId(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClientId,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleLongResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clientGetName() {
        return commandManager.submitNewCommand(
                ClientGetName, EMPTY_STRING_ARRAY, this::handleStringOrNullResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clientGetName(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClientGetName,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringOrNullResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Map<String, Object>> clientTrackingInfo() {
        return commandManager.submitNewCommand(
                ClientTrackingInfo, EMPTY_STRING_ARRAY, this::handleMapResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Object>>> clientTrackingInfo(
            @NonNull Route route) {
        return commandManager.submitNewCommand(
                ClientTrackingInfo,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleMapResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> configRewrite() {
        return commandManager.submitNewCommand(
                ConfigRewrite, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> configRewrite(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ConfigRewrite, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> configResetStat() {
        return commandManager.submitNewCommand(
                ConfigResetStat, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> configResetStat(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ConfigResetStat, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<Map<String, String>> configGet(@NonNull String[] parameters) {
        return commandManager.submitNewCommand(ConfigGet, parameters, this::handleMapResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, String>>> configGet(
            @NonNull String[] parameters, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ConfigGet,
                parameters,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleMapResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> configSet(@NonNull Map<String, String> parameters) {
        return commandManager.submitNewCommand(
                ConfigSet, convertMapToKeyValueStringArray(parameters), this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> configSet(
            @NonNull Map<String, String> parameters, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ConfigSet, convertMapToKeyValueStringArray(parameters), route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> echo(@NonNull String message) {
        return commandManager.submitNewCommand(
                Echo, new String[] {message}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<GlideString> echo(@NonNull GlideString message) {
        return commandManager.submitNewCommand(
                Echo, new GlideString[] {message}, this::handleGlideStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> echo(
            @NonNull String message, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Echo,
                new String[] {message},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<GlideString>> echo(
            @NonNull GlideString message, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Echo,
                new GlideString[] {message},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleGlideStringResponse(response))
                                : ClusterValue.ofMultiValueBinary(handleBinaryStringMapResponse(response)));
    }

    @Override
    public CompletableFuture<String[]> time() {
        return commandManager.submitNewCommand(
                Time,
                EMPTY_STRING_ARRAY,
                response -> castArray(handleArrayResponse(response), String.class));
    }

    @Override
    public CompletableFuture<ClusterValue<String[]>> time(@NonNull Route route) {
        return commandManager.submitNewCommand(
                Time,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(castArray(handleArrayResponse(response), String.class))
                                : ClusterValue.ofMultiValue(
                                        castMapOfArrays(handleMapResponse(response), String.class)));
    }

    @Override
    public CompletableFuture<Long> lastsave() {
        return commandManager.submitNewCommand(LastSave, EMPTY_STRING_ARRAY, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Long>> lastsave(@NonNull Route route) {
        return commandManager.submitNewCommand(
                LastSave,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleLongResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Object[][]>> latencyHistory(@NonNull String event) {
        return commandManager.submitNewCommand(
                LatencyHistory, new String[] {event}, this::handleArrayofArraysClusterResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object[][]>> latencyHistory(
            @NonNull String event, @NonNull Route route) {
        return commandManager.submitNewCommand(
                LatencyHistory, new String[] {event}, route, this::handleArrayofArraysClusterResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object[][]>> latencyLatest() {
        return commandManager.submitNewCommand(
                LatencyLatest, EMPTY_STRING_ARRAY, this::handleArrayofArraysClusterResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object[][]>> latencyLatest(@NonNull Route route) {
        return commandManager.submitNewCommand(
                LatencyLatest, EMPTY_STRING_ARRAY, route, this::handleArrayofArraysClusterResponse);
    }

    @Override
    public CompletableFuture<Long> latencyReset() {
        return commandManager.submitNewCommand(
                LatencyReset, EMPTY_STRING_ARRAY, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long> latencyReset(@NonNull String[] events) {
        return commandManager.submitNewCommand(LatencyReset, events, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long> latencyReset(@NonNull Route route) {
        return commandManager.submitNewCommand(
                LatencyReset, EMPTY_STRING_ARRAY, route, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long> latencyReset(@NonNull String[] events, @NonNull Route route) {
        return commandManager.submitNewCommand(LatencyReset, events, route, this::handleLongResponse);
    }

    /**
     * Process a cluster response that contains an array of arrays.
     *
     * @param response The raw response from the server.
     * @return A cluster value containing array(s) of arrays.
     */
    @SuppressWarnings("unchecked")
    private ClusterValue<Object[][]> handleArrayofArraysClusterResponse(Response response) {
        Object data = handleObjectOrNullResponse(response);

        if (data instanceof Map) {
            Map<String, Object[][]> parsed = new LinkedHashMap<>();
            for (Map.Entry<String, Object> entry : ((Map<String, Object>) data).entrySet()) {
                parsed.put(entry.getKey(), castArray((Object[]) entry.getValue(), Object[].class));
            }

            return ClusterValue.ofMultiValue(parsed);
        }

        return ClusterValue.ofSingleValue(castArray((Object[]) data, Object[].class));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> memoryDoctor() {
        return commandManager.submitNewCommand(
                MemoryDoctor, EMPTY_STRING_ARRAY, response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> memoryDoctor(@NonNull Route route) {
        return commandManager.submitNewCommand(
                MemoryDoctor,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> memoryMallocStats() {
        return commandManager.submitNewCommand(
                MemoryMallocStats,
                EMPTY_STRING_ARRAY,
                response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> memoryMallocStats(@NonNull Route route) {
        return commandManager.submitNewCommand(
                MemoryMallocStats,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> memoryPurge() {
        return commandManager.submitNewCommand(
                MemoryPurge, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> memoryPurge(@NonNull Route route) {
        return commandManager.submitNewCommand(
                MemoryPurge, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Object>>> memoryStats() {
        return commandManager.submitNewCommand(
                MemoryStats, EMPTY_STRING_ARRAY, response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Object>>> memoryStats(@NonNull Route route) {
        return commandManager.submitNewCommand(
                MemoryStats,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleMapResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> save() {
        return commandManager.submitNewCommand(Save, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> save(@NonNull Route route) {
        return commandManager.submitNewCommand(
                Save, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgsave() {
        return commandManager.submitNewCommand(
                BgSave, EMPTY_STRING_ARRAY, response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgsave(@NonNull Route route) {
        return commandManager.submitNewCommand(
                BgSave,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgsaveSchedule() {
        return commandManager.submitNewCommand(
                BgSave, new String[] {SCHEDULE}, response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgsaveSchedule(@NonNull Route route) {
        return commandManager.submitNewCommand(
                BgSave,
                new String[] {SCHEDULE},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgsaveCancel() {
        return commandManager.submitNewCommand(
                BgSave, new String[] {CANCEL}, response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgsaveCancel(@NonNull Route route) {
        return commandManager.submitNewCommand(
                BgSave,
                new String[] {CANCEL},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgrewriteaof() {
        return commandManager.submitNewCommand(
                BgRewriteAof, EMPTY_STRING_ARRAY, response -> ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> bgrewriteaof(@NonNull Route route) {
        return commandManager.submitNewCommand(
                BgRewriteAof,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> flushall() {
        return commandManager.submitNewCommand(
                FlushAll, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushall(@NonNull FlushMode mode) {
        return commandManager.submitNewCommand(
                FlushAll, new String[] {mode.toString()}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushall(@NonNull Route route) {
        return commandManager.submitNewCommand(
                FlushAll, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushall(@NonNull FlushMode mode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FlushAll, new String[] {mode.toString()}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushdb() {
        return commandManager.submitNewCommand(FlushDB, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushdb(@NonNull FlushMode mode) {
        return commandManager.submitNewCommand(
                FlushDB, new String[] {mode.toString()}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushdb(@NonNull Route route) {
        return commandManager.submitNewCommand(
                FlushDB, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> flushdb(@NonNull FlushMode mode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FlushDB, new String[] {mode.toString()}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> lolwut() {
        return commandManager.submitNewCommand(Lolwut, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> lolwut(int @NonNull [] parameters) {
        String[] arguments =
                Arrays.stream(parameters).mapToObj(Integer::toString).toArray(String[]::new);
        return commandManager.submitNewCommand(Lolwut, arguments, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> lolwut(int version) {
        return commandManager.submitNewCommand(
                Lolwut,
                new String[] {VERSION_VALKEY_API, Integer.toString(version)},
                this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> lolwut(int version, int @NonNull [] parameters) {
        String[] arguments =
                concatenateArrays(
                        new String[] {VERSION_VALKEY_API, Integer.toString(version)},
                        Arrays.stream(parameters).mapToObj(Integer::toString).toArray(String[]::new));
        return commandManager.submitNewCommand(Lolwut, arguments, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> lolwut(@NonNull Route route) {
        return commandManager.submitNewCommand(
                Lolwut,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> lolwut(
            int @NonNull [] parameters, @NonNull Route route) {
        String[] arguments =
                Arrays.stream(parameters).mapToObj(Integer::toString).toArray(String[]::new);
        return commandManager.submitNewCommand(
                Lolwut,
                arguments,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> lolwut(int version, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Lolwut,
                new String[] {VERSION_VALKEY_API, Integer.toString(version)},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<String>> lolwut(
            int version, int @NonNull [] parameters, @NonNull Route route) {
        String[] arguments =
                concatenateArrays(
                        new String[] {VERSION_VALKEY_API, Integer.toString(version)},
                        Arrays.stream(parameters).mapToObj(Integer::toString).toArray(String[]::new));
        return commandManager.submitNewCommand(
                Lolwut,
                arguments,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleStringResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Long> dbsize() {
        return commandManager.submitNewCommand(DBSize, EMPTY_STRING_ARRAY, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long> dbsize(@NonNull Route route) {
        return commandManager.submitNewCommand(
                DBSize, EMPTY_STRING_ARRAY, route, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<String> functionLoad(@NonNull String libraryCode, boolean replace) {
        String[] arguments =
                replace ? new String[] {REPLACE.toString(), libraryCode} : new String[] {libraryCode};
        return commandManager.submitNewCommand(FunctionLoad, arguments, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<GlideString> functionLoad(
            @NonNull GlideString libraryCode, boolean replace) {
        GlideString[] arguments =
                replace
                        ? new GlideString[] {gs(REPLACE.toString()), libraryCode}
                        : new GlideString[] {libraryCode};
        return commandManager.submitNewCommand(
                FunctionLoad, arguments, this::handleGlideStringResponse);
    }

    @Override
    public CompletableFuture<String> functionLoad(
            @NonNull String libraryCode, boolean replace, @NonNull Route route) {
        String[] arguments =
                replace ? new String[] {REPLACE.toString(), libraryCode} : new String[] {libraryCode};
        return commandManager.submitNewCommand(
                FunctionLoad, arguments, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<GlideString> functionLoad(
            @NonNull GlideString libraryCode, boolean replace, @NonNull Route route) {
        GlideString[] arguments =
                replace
                        ? new GlideString[] {gs(REPLACE.toString()), libraryCode}
                        : new GlideString[] {libraryCode};
        return commandManager.submitNewCommand(
                FunctionLoad, arguments, route, this::handleGlideStringResponse);
    }

    /** Process a <code>FUNCTION LIST</code> cluster response. */
    protected ClusterValue<Map<String, Object>[]> handleFunctionListResponse(
            Response response, Route route) {
        if (route instanceof SingleNodeRoute) {
            Map<String, Object>[] data = handleFunctionListResponse(handleArrayResponse(response));
            return ClusterValue.ofSingleValue(data);
        } else {
            // each `Object` is a `Map<String, Object>[]` actually
            Map<String, Object> info = handleMapResponse(response);
            Map<String, Map<String, Object>[]> data = new LinkedHashMap<>();
            for (Map.Entry<String, Object> nodeInfo : info.entrySet()) {
                data.put(nodeInfo.getKey(), handleFunctionListResponse((Object[]) nodeInfo.getValue()));
            }
            return ClusterValue.ofMultiValue(data);
        }
    }

    /** Process a <code>FUNCTION LIST</code> cluster response. */
    protected ClusterValue<Map<GlideString, Object>[]> handleFunctionListResponseBinary(
            Response response, Route route) {
        if (route instanceof SingleNodeRoute) {
            Map<GlideString, Object>[] data =
                    handleFunctionListResponseBinary(handleArrayResponseBinary(response));
            return ClusterValue.ofSingleValue(data);
        } else {
            // each `Object` is a `Map<GlideString, Object>[]` actually
            Map<GlideString, Object> info = handleBinaryStringMapResponse(response);
            Map<GlideString, Map<GlideString, Object>[]> data = new LinkedHashMap<>();
            for (Map.Entry<GlideString, Object> nodeInfo : info.entrySet()) {
                data.put(
                        nodeInfo.getKey(), handleFunctionListResponseBinary((Object[]) nodeInfo.getValue()));
            }
            return ClusterValue.ofMultiValueBinary(data);
        }
    }

    @Override
    public CompletableFuture<Map<String, Object>[]> functionList(boolean withCode) {
        return commandManager.submitNewCommand(
                FunctionList,
                withCode ? new String[] {WITH_CODE_VALKEY_API} : EMPTY_STRING_ARRAY,
                response -> handleFunctionListResponse(handleArrayResponse(response)));
    }

    @Override
    public CompletableFuture<Map<GlideString, Object>[]> functionListBinary(boolean withCode) {
        return commandManager.submitNewCommand(
                FunctionList,
                new ArgsBuilder().addIf(WITH_CODE_VALKEY_API, withCode).toArray(),
                response -> handleFunctionListResponseBinary(handleArrayResponseBinary(response)));
    }

    @Override
    public CompletableFuture<Map<String, Object>[]> functionList(
            @NonNull String libNamePattern, boolean withCode) {
        return commandManager.submitNewCommand(
                FunctionList,
                withCode
                        ? new String[] {LIBRARY_NAME_VALKEY_API, libNamePattern, WITH_CODE_VALKEY_API}
                        : new String[] {LIBRARY_NAME_VALKEY_API, libNamePattern},
                response -> handleFunctionListResponse(handleArrayResponse(response)));
    }

    @Override
    public CompletableFuture<Map<GlideString, Object>[]> functionListBinary(
            @NonNull GlideString libNamePattern, boolean withCode) {
        return commandManager.submitNewCommand(
                FunctionList,
                new ArgsBuilder()
                        .add(LIBRARY_NAME_VALKEY_API)
                        .add(libNamePattern)
                        .addIf(WITH_CODE_VALKEY_API, withCode)
                        .toArray(),
                response -> handleFunctionListResponseBinary(handleArrayResponseBinary(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Object>[]>> functionList(
            boolean withCode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionList,
                withCode ? new String[] {WITH_CODE_VALKEY_API} : EMPTY_STRING_ARRAY,
                route,
                response -> handleFunctionListResponse(response, route));
    }

    public CompletableFuture<ClusterValue<Map<GlideString, Object>[]>> functionListBinary(
            boolean withCode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionList,
                new ArgsBuilder().addIf(WITH_CODE_VALKEY_API, withCode).toArray(),
                route,
                response -> handleFunctionListResponseBinary(response, route));
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Object>[]>> functionList(
            @NonNull String libNamePattern, boolean withCode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionList,
                withCode
                        ? new String[] {LIBRARY_NAME_VALKEY_API, libNamePattern, WITH_CODE_VALKEY_API}
                        : new String[] {LIBRARY_NAME_VALKEY_API, libNamePattern},
                route,
                response -> handleFunctionListResponse(response, route));
    }

    public CompletableFuture<ClusterValue<Map<GlideString, Object>[]>> functionListBinary(
            @NonNull GlideString libNamePattern, boolean withCode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionList,
                new ArgsBuilder()
                        .add(LIBRARY_NAME_VALKEY_API)
                        .add(libNamePattern)
                        .addIf(WITH_CODE_VALKEY_API, withCode)
                        .toArray(),
                route,
                response -> handleFunctionListResponseBinary(response, route));
    }

    @Override
    public CompletableFuture<String> functionFlush() {
        return commandManager.submitNewCommand(
                FunctionFlush, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionFlush(@NonNull FlushMode mode) {
        return commandManager.submitNewCommand(
                FunctionFlush, new String[] {mode.toString()}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionFlush(@NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionFlush, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionFlush(@NonNull FlushMode mode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionFlush, new String[] {mode.toString()}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionDelete(@NonNull String libName) {
        return commandManager.submitNewCommand(
                FunctionDelete, new String[] {libName}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionDelete(@NonNull GlideString libName) {
        return commandManager.submitNewCommand(
                FunctionDelete, new GlideString[] {libName}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionDelete(@NonNull String libName, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionDelete, new String[] {libName}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionDelete(
            @NonNull GlideString libName, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionDelete, new GlideString[] {libName}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<byte[]> functionDump() {
        return commandManager.submitNewCommand(
                FunctionDump, BaseClient.EMPTY_GLIDE_STRING_ARRAY, this::handleBytesOrNullResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<byte[]>> functionDump(@NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionDump,
                BaseClient.EMPTY_GLIDE_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleBytesOrNullResponse(response))
                                : ClusterValue.ofMultiValueBinary(handleBinaryStringMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> functionRestore(byte @NonNull [] payload) {
        return commandManager.submitNewCommand(
                FunctionRestore, new GlideString[] {gs(payload)}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionRestore(
            byte @NonNull [] payload, @NonNull FunctionRestorePolicy policy) {
        return commandManager.submitNewCommand(
                FunctionRestore,
                new GlideString[] {gs(payload), gs(policy.toString())},
                this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionRestore(byte @NonNull [] payload, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionRestore, new GlideString[] {gs(payload)}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionRestore(
            byte @NonNull [] payload, @NonNull FunctionRestorePolicy policy, @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionRestore,
                new GlideString[] {gs(payload), gs(policy.toString())},
                route,
                this::handleStringResponse);
    }

    @Override
    public CompletableFuture<Object> fcall(@NonNull String function) {
        return fcall(function, EMPTY_STRING_ARRAY);
    }

    @Override
    public CompletableFuture<Object> fcall(@NonNull GlideString function) {
        return fcall(function, BaseClient.EMPTY_GLIDE_STRING_ARRAY);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcall(
            @NonNull String function, @NonNull Route route) {
        return fcall(function, EMPTY_STRING_ARRAY, route);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcall(
            @NonNull GlideString function, @NonNull Route route) {
        return fcall(function, BaseClient.EMPTY_GLIDE_STRING_ARRAY, route);
    }

    @Override
    public CompletableFuture<Object> fcall(@NonNull String function, @NonNull String[] arguments) {
        String[] args = concatenateArrays(new String[] {function, "0"}, arguments); // 0 - key count
        return commandManager.submitNewCommand(FCall, args, this::handleObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<Object> fcall(
            @NonNull GlideString function, @NonNull GlideString[] arguments) {
        GlideString[] args =
                concatenateArrays(new GlideString[] {function, gs("0")}, arguments); // 0 - key count
        return commandManager.submitNewCommand(FCall, args, this::handleBinaryObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcall(
            @NonNull String function, @NonNull String[] arguments, @NonNull Route route) {
        String[] args = concatenateArrays(new String[] {function, "0"}, arguments); // 0 - key count
        return commandManager.submitNewCommand(
                FCall,
                args,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleObjectOrNullResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcall(
            @NonNull GlideString function, @NonNull GlideString[] arguments, @NonNull Route route) {
        GlideString[] args =
                concatenateArrays(new GlideString[] {function, gs("0")}, arguments); // 0 - key count
        return commandManager.submitNewCommand(
                FCall,
                args,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleBinaryObjectOrNullResponse(response))
                                : ClusterValue.ofMultiValueBinary(handleBinaryStringMapResponse(response)));
    }

    @Override
    public CompletableFuture<Object> fcallReadOnly(@NonNull String function) {
        return fcallReadOnly(function, EMPTY_STRING_ARRAY);
    }

    @Override
    public CompletableFuture<Object> fcallReadOnly(@NonNull GlideString function) {
        return fcallReadOnly(function, BaseClient.EMPTY_GLIDE_STRING_ARRAY);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcallReadOnly(
            @NonNull String function, @NonNull Route route) {
        return fcallReadOnly(function, EMPTY_STRING_ARRAY, route);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcallReadOnly(
            @NonNull GlideString function, @NonNull Route route) {
        return fcallReadOnly(function, BaseClient.EMPTY_GLIDE_STRING_ARRAY, route);
    }

    @Override
    public CompletableFuture<Object> fcallReadOnly(
            @NonNull String function, @NonNull String[] arguments) {
        String[] args = concatenateArrays(new String[] {function, "0"}, arguments); // 0 - key count
        return commandManager.submitNewCommand(FCallReadOnly, args, this::handleObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<Object> fcallReadOnly(
            @NonNull GlideString function, @NonNull GlideString[] arguments) {
        GlideString[] args =
                concatenateArrays(new GlideString[] {function, gs("0")}, arguments); // 0 - key count
        return commandManager.submitNewCommand(
                FCallReadOnly, args, this::handleBinaryObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcallReadOnly(
            @NonNull String function, @NonNull String[] arguments, @NonNull Route route) {
        String[] args = concatenateArrays(new String[] {function, "0"}, arguments); // 0 - key count
        return commandManager.submitNewCommand(
                FCallReadOnly,
                args,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleObjectOrNullResponse(response))
                                : ClusterValue.ofMultiValue(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<ClusterValue<Object>> fcallReadOnly(
            @NonNull GlideString function, @NonNull GlideString[] arguments, @NonNull Route route) {
        GlideString[] args =
                concatenateArrays(new GlideString[] {function, gs("0")}, arguments); // 0 - key count
        return commandManager.submitNewCommand(
                FCallReadOnly,
                args,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(handleBinaryObjectOrNullResponse(response))
                                : ClusterValue.ofMultiValueBinary(handleBinaryStringMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> functionKill() {
        return commandManager.submitNewCommand(
                FunctionKill, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> functionKill(@NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionKill, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<Object> invokeScript(@NonNull Script script, @NonNull Route route) {
        if (script.getBinaryOutput()) {
            return commandManager.submitScript(
                    script, Collections.emptyList(), route, this::handleBinaryObjectOrNullResponse);
        } else {
            return commandManager.submitScript(
                    script, Collections.emptyList(), route, this::handleObjectOrNullResponse);
        }
    }

    @Override
    public CompletableFuture<Object> invokeScript(
            @NonNull Script script, @NonNull ScriptArgOptions options, @NonNull Route route) {
        return commandManager.submitScript(
                script,
                options.getArgs().stream().map(GlideString::gs).collect(Collectors.toList()),
                route,
                script.getBinaryOutput()
                        ? this::handleBinaryObjectOrNullResponse
                        : this::handleObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<Object> invokeScript(
            @NonNull Script script, @NonNull ScriptArgOptionsGlideString options, @NonNull Route route) {
        return commandManager.submitScript(
                script,
                options.getArgs(),
                route,
                script.getBinaryOutput()
                        ? this::handleBinaryObjectOrNullResponse
                        : this::handleObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<Object> invokeScriptReadOnly(
            @NonNull Script script, @NonNull Route route) {
        return invokeScriptReadOnly(script, Collections.emptyList(), route);
    }

    @Override
    public CompletableFuture<Object> invokeScriptReadOnly(
            @NonNull Script script, @NonNull ScriptArgOptions options, @NonNull Route route) {
        return invokeScriptReadOnly(
                script,
                options.getArgs().stream().map(GlideString::gs).collect(Collectors.toList()),
                route);
    }

    @Override
    public CompletableFuture<Object> invokeScriptReadOnly(
            @NonNull Script script, @NonNull ScriptArgOptionsGlideString options, @NonNull Route route) {
        return invokeScriptReadOnly(script, options.getArgs(), route);
    }

    private CompletableFuture<Object> invokeScriptReadOnly(
            Script script, List<GlideString> args, Route route) {
        return commandManager.submitScript(
                script,
                args,
                route,
                true,
                script.getBinaryOutput()
                        ? this::handleBinaryObjectOrNullResponse
                        : this::handleObjectOrNullResponse);
    }

    @Override
    public CompletableFuture<Boolean[]> scriptExists(@NonNull String[] sha1s) {
        return commandManager.submitNewCommand(
                ScriptExists, sha1s, response -> castArray(handleArrayResponse(response), Boolean.class));
    }

    @Override
    public CompletableFuture<Boolean[]> scriptExists(@NonNull GlideString[] sha1s) {
        return commandManager.submitNewCommand(
                ScriptExists, sha1s, response -> castArray(handleArrayResponse(response), Boolean.class));
    }

    @Override
    public CompletableFuture<Boolean[]> scriptExists(@NonNull String[] sha1s, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ScriptExists,
                sha1s,
                route,
                response -> castArray(handleArrayResponse(response), Boolean.class));
    }

    @Override
    public CompletableFuture<Boolean[]> scriptExists(
            @NonNull GlideString[] sha1s, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ScriptExists,
                sha1s,
                route,
                response -> castArray(handleArrayResponse(response), Boolean.class));
    }

    @Override
    public CompletableFuture<String> scriptFlush() {
        return commandManager.submitNewCommand(
                ScriptFlush, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> scriptFlush(@NonNull FlushMode flushMode) {
        return commandManager.submitNewCommand(
                ScriptFlush, new String[] {flushMode.toString()}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> scriptFlush(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ScriptFlush, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> scriptFlush(@NonNull FlushMode flushMode, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ScriptFlush, new String[] {flushMode.toString()}, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> scriptKill() {
        return commandManager.submitNewCommand(
                ScriptKill, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> scriptKill(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ScriptKill, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Map<String, Object>>>> functionStats() {
        return commandManager.submitNewCommand(
                FunctionStats,
                EMPTY_STRING_ARRAY,
                response -> handleFunctionStatsResponse(response, false));
    }

    @Override
    public CompletableFuture<ClusterValue<Map<GlideString, Map<GlideString, Object>>>>
            functionStatsBinary() {
        return commandManager.submitNewCommand(
                FunctionStats,
                BaseClient.EMPTY_GLIDE_STRING_ARRAY,
                response -> handleFunctionStatsBinaryResponse(response, false));
    }

    @Override
    public CompletableFuture<ClusterValue<Map<String, Map<String, Object>>>> functionStats(
            @NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionStats,
                EMPTY_STRING_ARRAY,
                route,
                response -> handleFunctionStatsResponse(response, route instanceof SingleNodeRoute));
    }

    @Override
    public CompletableFuture<ClusterValue<Map<GlideString, Map<GlideString, Object>>>>
            functionStatsBinary(@NonNull Route route) {
        return commandManager.submitNewCommand(
                FunctionStats,
                new GlideString[0],
                route,
                response -> handleFunctionStatsBinaryResponse(response, route instanceof SingleNodeRoute));
    }

    public CompletableFuture<String> publish(
            @NonNull String message, @NonNull String channel, boolean sharded) {
        if (!sharded) {
            return publish(message, channel);
        }

        return commandManager.submitNewCommand(
                SPublish,
                new String[] {channel, message},
                response -> {
                    // Check, but ignore the number - it is never valid. A GLIDE bug/limitation TODO
                    handleLongResponse(response);
                    return OK;
                });
    }

    @Override
    public CompletableFuture<String> publish(
            @NonNull GlideString message, @NonNull GlideString channel, boolean sharded) {
        if (!sharded) {
            return publish(message, channel);
        }

        return commandManager.submitNewCommand(
                SPublish,
                new GlideString[] {channel, message},
                response -> {
                    // Check, but ignore the number - it is never valid. A GLIDE bug/limitation TODO
                    handleLongResponse(response);
                    return OK;
                });
    }

    @Override
    public CompletableFuture<String[]> pubsubShardChannels() {
        return commandManager.submitNewCommand(
                PubSubShardChannels,
                EMPTY_STRING_ARRAY,
                response -> castArray(handleArrayResponse(response), String.class));
    }

    @Override
    public CompletableFuture<GlideString[]> pubsubShardChannelsBinary() {
        return commandManager.submitNewCommand(
                PubSubShardChannels,
                BaseClient.EMPTY_GLIDE_STRING_ARRAY,
                response -> castArray(handleArrayResponseBinary(response), GlideString.class));
    }

    @Override
    public CompletableFuture<String[]> pubsubShardChannels(@NonNull String pattern) {
        return commandManager.submitNewCommand(
                PubSubShardChannels,
                new String[] {pattern},
                response -> castArray(handleArrayResponse(response), String.class));
    }

    @Override
    public CompletableFuture<GlideString[]> pubsubShardChannels(@NonNull GlideString pattern) {
        return commandManager.submitNewCommand(
                PubSubShardChannels,
                new GlideString[] {pattern},
                response -> castArray(handleArrayResponseBinary(response), GlideString.class));
    }

    @Override
    public CompletableFuture<Map<String, Long>> pubsubShardNumSub(@NonNull String[] channels) {
        return commandManager.submitNewCommand(PubSubShardNumSub, channels, this::handleMapResponse);
    }

    @Override
    public CompletableFuture<Map<GlideString, Long>> pubsubShardNumSub(
            @NonNull GlideString[] channels) {
        return commandManager.submitNewCommand(
                PubSubShardNumSub, channels, this::handleBinaryStringMapResponse);
    }

    @Override
    public CompletableFuture<String> unwatch(@NonNull Route route) {
        return commandManager.submitNewCommand(
                UnWatch, EMPTY_STRING_ARRAY, route, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> unwatch() {
        return commandManager.submitNewCommand(UnWatch, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> randomKey(@NonNull Route route) {
        return commandManager.submitNewCommand(
                RandomKey, EMPTY_STRING_ARRAY, route, this::handleStringOrNullResponse);
    }

    @Override
    public CompletableFuture<GlideString> randomKeyBinary(@NonNull Route route) {
        return commandManager.submitNewCommand(
                RandomKey,
                BaseClient.EMPTY_GLIDE_STRING_ARRAY,
                route,
                this::handleGlideStringOrNullResponse);
    }

    @Override
    public CompletableFuture<String> randomKey() {
        return commandManager.submitNewCommand(
                RandomKey, EMPTY_STRING_ARRAY, this::handleStringOrNullResponse);
    }

    @Override
    public CompletableFuture<GlideString> randomKeyBinary() {
        return commandManager.submitNewCommand(
                RandomKey, BaseClient.EMPTY_GLIDE_STRING_ARRAY, this::handleGlideStringOrNullResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String[]>> keys(String pattern) {
        return commandManager.submitNewCommand(
                Keys,
                new String[] {pattern},
                response ->
                        ClusterValue.ofSingleValue(castArray(handleArrayResponse(response), String.class)));
    }

    @Override
    public CompletableFuture<ClusterValue<GlideString[]>> keys(GlideString pattern) {
        return commandManager.submitNewCommand(
                Keys,
                new GlideString[] {pattern},
                response ->
                        ClusterValue.ofSingleValue(
                                castArray(handleArrayResponseBinary(response), GlideString.class)));
    }

    @Override
    public CompletableFuture<ClusterValue<String[]>> keys(String pattern, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Keys,
                new String[] {pattern},
                route,
                response ->
                        ClusterValue.ofSingleValue(castArray(handleArrayResponse(response), String.class)));
    }

    @Override
    public CompletableFuture<ClusterValue<GlideString[]>> keys(
            GlideString pattern, @NonNull Route route) {
        return commandManager.submitNewCommand(
                Keys,
                new GlideString[] {pattern},
                route,
                response ->
                        ClusterValue.ofSingleValue(
                                castArray(handleArrayResponseBinary(response), GlideString.class)));
    }

    @Override
    public CompletableFuture<Long> wait(long numreplicas, long timeout) {
        String[] arguments = new String[] {Long.toString(numreplicas), Long.toString(timeout)};
        return commandManager.submitBlockingCommand(
                Wait, arguments, SimpleSingleNodeRoute.RANDOM, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long[]> waitaof(
            long numlocal, long numreplicas, long timeout, @NonNull Route route) {
        String[] arguments =
                new String[] {Long.toString(numlocal), Long.toString(numreplicas), Long.toString(timeout)};
        return commandManager.submitBlockingCommand(
                WaitAof,
                arguments,
                route,
                response -> castArray(handleArrayResponse(response), Long.class));
    }

    /**
     * Helper method to transform cluster scan results into the expected format. Handles the case
     * where the scan is complete or results are invalid.
     */
    private Object[] transformClusterScanResult(Object[] result) {
        if (result == null || result.length < 2 || result[0] == null) {
            return new Object[] {
                new NativeClusterScanCursor(ClusterScanCursorResolver.FINISHED_CURSOR_HANDLE), new Object[0]
            };
        }
        return new Object[] {new NativeClusterScanCursor(result[0].toString()), result[1]};
    }

    @Override
    public CompletableFuture<Object[]> scan(ClusterScanCursor cursor) {
        return commandManager
                .submitClusterScan(cursor, ScanOptions.builder().build(), this::handleArrayResponse)
                .thenApply(this::transformClusterScanResult);
    }

    @Override
    public CompletableFuture<Object[]> scanBinary(ClusterScanCursor cursor) {
        return commandManager
                .submitClusterScan(cursor, ScanOptions.builder().build(), this::handleArrayResponseBinary)
                .thenApply(this::transformClusterScanResult);
    }

    @Override
    public CompletableFuture<Object[]> scan(ClusterScanCursor cursor, ScanOptions options) {
        return commandManager
                .submitClusterScan(cursor, options, this::handleArrayResponse)
                .thenApply(this::transformClusterScanResult);
    }

    @Override
    public CompletableFuture<Object[]> scanBinary(ClusterScanCursor cursor, ScanOptions options) {
        return commandManager
                .submitClusterScan(cursor, options, this::handleArrayResponseBinary)
                .thenApply(this::transformClusterScanResult);
    }

    /** A {@link ClusterScanCursor} implementation for interacting with the Rust layer. */
    private static final class NativeClusterScanCursor
            implements CommandManager.ClusterScanCursorDetail {

        private final String cursorHandle;
        private final boolean isFinished;
        private final AtomicBoolean isClosed = new AtomicBoolean(false);

        // This is for internal use only.
        public NativeClusterScanCursor(@NonNull String cursorHandle) {
            this.cursorHandle = cursorHandle;
            this.isFinished = ClusterScanCursorResolver.FINISHED_CURSOR_HANDLE.equals(cursorHandle);
        }

        @Override
        public String getCursorHandle() {
            return cursorHandle;
        }

        @Override
        public String getCursorId() {
            return cursorHandle;
        }

        @Override
        public boolean isFinished() {
            return isFinished;
        }

        @Override
        public void releaseCursorHandle() {
            internalClose();
        }

        @Override
        protected void finalize() throws Throwable {
            try {
                // Release the native cursor
                this.internalClose();
            } finally {
                super.finalize();
            }
        }

        private void internalClose() {
            if (isClosed.compareAndSet(false, true)) {
                try {
                    ClusterScanCursorResolver.releaseNativeCursor(cursorHandle);
                } catch (Exception ex) {
                    Logger.log(
                            Logger.Level.ERROR,
                            "ClusterScanCursor",
                            () -> "Error releasing cursor " + cursorHandle,
                            ex);
                }
            }
        }
    }

    /**
     * Subscribes the client to the specified sharded channels and doesn't wait for confirmation.
     *
     * <p>Sharded pubsub (available in Redis 7.0+) allows messages to be published to specific cluster
     * shards, reducing overhead compared to cluster-wide pubsub.
     *
     * @param channels A set of sharded channel names to subscribe to
     * @return A {@link CompletableFuture} that completes when the subscription request is processed
     * @example
     *     <pre>{@code
     * client.ssubscribe(Set.of("shard-news", "shard-updates")).get();
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/ssubscribe/">valkey.io</a> for details
     */
    public CompletableFuture<Void> ssubscribeLazy(Set<String> channels) {
        return commandManager.submitNewCommand(
                SSubscribe, channels.toArray(EMPTY_STRING_ARRAY), response -> null);
    }

    /**
     * Subscribes the client to the specified sharded channels with a timeout.
     *
     * @param channels A set of sharded channel names to subscribe to
     * @param timeoutMs Maximum time in milliseconds to wait for subscription confirmation
     * @return A {@link CompletableFuture} that completes when the subscription is confirmed or times
     *     out
     * @example
     *     <pre>{@code
     * client.ssubscribe(Set.of("shard-news", "shard-updates"), 5000).get();
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/ssubscribe/">valkey.io</a> for details
     */
    public CompletableFuture<Void> ssubscribe(Set<String> channels, int timeoutMs) {
        if (timeoutMs < 0) {
            throw new IllegalArgumentException("Timeout must be non-negative, got: " + timeoutMs);
        }
        String[] args = new String[channels.size() + 1];
        int i = 0;
        for (String channel : channels) {
            args[i++] = channel;
        }
        args[i] = String.valueOf(timeoutMs);
        return commandManager.submitNewCommand(SSubscribeBlocking, args, response -> null);
    }

    /**
     * Unsubscribes the client from all currently subscribed sharded channels.
     *
     * <p>This command updates the client's internal desired subscription state without waiting for
     * server confirmation. It returns immediately after updating the local state. The client will
     * attempt to unsubscribe asynchronously in the background.
     *
     * <p>Note: Use {@code getSubscriptions()} to verify the actual server-side subscription state.
     *
     * @return A {@link CompletableFuture} that completes when the unsubscription request is processed
     * @example
     *     <pre>{@code
     * client.sunsubscribeLazy().get();
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/sunsubscribe/">valkey.io</a> for details
     */
    public CompletableFuture<Void> sunsubscribeLazy() {
        return commandManager.submitNewCommand(SUnsubscribe, EMPTY_STRING_ARRAY, response -> null);
    }

    /**
     * Unsubscribes the client from the specified sharded channels.
     *
     * <p>This command updates the client's internal desired subscription state without waiting for
     * server confirmation. It returns immediately after updating the local state. The client will
     * attempt to unsubscribe asynchronously in the background.
     *
     * <p>Note: Use {@code getSubscriptions()} to verify the actual server-side subscription state.
     *
     * @param channels A set of sharded channel names to unsubscribe from
     * @return A {@link CompletableFuture} that completes when the unsubscription request is processed
     * @example
     *     <pre>{@code
     * client.sunsubscribeLazy(Set.of("shard-news", "shard-updates")).get();
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/sunsubscribe/">valkey.io</a> for details
     */
    public CompletableFuture<Void> sunsubscribeLazy(Set<String> channels) {
        return commandManager.submitNewCommand(
                SUnsubscribe, channels.toArray(EMPTY_STRING_ARRAY), response -> null);
    }

    /**
     * Unsubscribes the client from the specified sharded channels with a timeout.
     *
     * @param channels A set of sharded channel names to unsubscribe from
     * @param timeoutMs Maximum time in milliseconds to wait for unsubscription confirmation
     * @return A {@link CompletableFuture} that completes when the unsubscription is confirmed or
     *     times out
     * @example
     *     <pre>{@code
     * client.sunsubscribe(Set.of("shard-news", "shard-updates"), 5000).get();
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/sunsubscribe/">valkey.io</a> for details
     */
    public CompletableFuture<Void> sunsubscribe(Set<String> channels, int timeoutMs) {
        if (timeoutMs < 0) {
            throw new IllegalArgumentException("Timeout must be non-negative, got: " + timeoutMs);
        }
        String[] args = new String[channels.size() + 1];
        int i = 0;
        for (String channel : channels) {
            args[i++] = channel;
        }
        args[i] = String.valueOf(timeoutMs);
        return commandManager.submitNewCommand(SUnsubscribeBlocking, args, response -> null);
    }

    /**
     * Unsubscribes the client from all currently subscribed sharded channels with a timeout.
     *
     * @param timeoutMs Maximum time in milliseconds to wait for unsubscription confirmation
     * @return A {@link CompletableFuture} that completes when the unsubscription is confirmed or
     *     times out
     * @example
     *     <pre>{@code
     * client.sunsubscribe(5000).get();
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/sunsubscribe/">valkey.io</a> for details
     */
    public CompletableFuture<Void> sunsubscribe(int timeoutMs) {
        if (timeoutMs < 0) {
            throw new IllegalArgumentException("Timeout must be non-negative, got: " + timeoutMs);
        }
        return commandManager.submitNewCommand(
                SUnsubscribeBlocking, new String[] {String.valueOf(timeoutMs)}, response -> null);
    }

    /**
     * Gets the current subscription state for this cluster client.
     *
     * <p>Returns the desired and actual subscription states, which may differ if subscriptions are
     * being reconciled after a connection loss.
     *
     * <p>The returned {@link PubSubState} contains:
     *
     * <ul>
     *   <li><b>Desired subscriptions</b>: The channels/patterns the client intends to be subscribed
     *       to
     *   <li><b>Actual subscriptions</b>: The channels/patterns currently subscribed on the server
     * </ul>
     *
     * @return A {@link CompletableFuture} that completes with a {@link PubSubState} containing:
     *     <ul>
     *       <li>{@link
     *           glide.api.models.configuration.ClusterSubscriptionConfiguration.PubSubClusterChannelMode#EXACT
     *           EXACT} - Set of exact channel names
     *       <li>{@link
     *           glide.api.models.configuration.ClusterSubscriptionConfiguration.PubSubClusterChannelMode#PATTERN
     *           PATTERN} - Set of pattern subscriptions
     *       <li>{@link
     *           glide.api.models.configuration.ClusterSubscriptionConfiguration.PubSubClusterChannelMode#SHARDED
     *           SHARDED} - Set of sharded channel subscriptions
     *     </ul>
     *
     * @example
     *     <pre>{@code
     * // Get current subscription state
     * PubSubState<PubSubClusterChannelMode> state = client.getSubscriptions().get();
     *
     * // Check desired subscriptions
     * Set<String> desiredChannels = state.getDesiredSubscriptions()
     *     .getOrDefault(PubSubClusterChannelMode.EXACT, Set.of());
     * Set<String> desiredSharded = state.getDesiredSubscriptions()
     *     .getOrDefault(PubSubClusterChannelMode.SHARDED, Set.of());
     *
     * // Check actual subscriptions
     * Set<String> actualChannels = state.getActualSubscriptions()
     *     .getOrDefault(PubSubClusterChannelMode.EXACT, Set.of());
     * }</pre>
     *
     * @see <a href="https://valkey.io/commands/pubsub-channels/">valkey.io</a> for PUBSUB CHANNELS
     * @see <a href="https://valkey.io/commands/pubsub-numpat/">valkey.io</a> for PUBSUB NUMPAT
     * @see <a href="https://valkey.io/commands/pubsub-shardchannels/">valkey.io</a> for PUBSUB
     *     SHARDCHANNELS
     */
    public CompletableFuture<PubSubState<ClusterSubscriptionConfiguration.PubSubClusterChannelMode>>
            getSubscriptions() {
        return commandManager.submitNewCommand(
                GetSubscriptions,
                EMPTY_STRING_ARRAY,
                response -> {
                    Object[] arr = handleArrayResponse(response);
                    Object[] parsed = (Object[]) parseSubscriptionState(arr);
                    @SuppressWarnings("unchecked")
                    Map<String, Object[]> desiredMap = (Map<String, Object[]>) parsed[0];
                    @SuppressWarnings("unchecked")
                    Map<String, Object[]> actualMap = (Map<String, Object[]>) parsed[1];

                    Map<ClusterSubscriptionConfiguration.PubSubClusterChannelMode, Set<String>> desired =
                            new java.util.HashMap<>();
                    Map<ClusterSubscriptionConfiguration.PubSubClusterChannelMode, Set<String>> actual =
                            new java.util.HashMap<>();

                    for (Map.Entry<String, Object[]> entry : desiredMap.entrySet()) {
                        String key = entry.getKey();
                        Set<String> values =
                                java.util.Arrays.stream(entry.getValue())
                                        .map(Object::toString)
                                        .collect(java.util.stream.Collectors.toSet());
                        if ("Exact".equals(key)) {
                            desired.put(ClusterSubscriptionConfiguration.PubSubClusterChannelMode.EXACT, values);
                        } else if ("Pattern".equals(key)) {
                            desired.put(
                                    ClusterSubscriptionConfiguration.PubSubClusterChannelMode.PATTERN, values);
                        } else if ("Sharded".equals(key)) {
                            desired.put(
                                    ClusterSubscriptionConfiguration.PubSubClusterChannelMode.SHARDED, values);
                        }
                    }

                    for (Map.Entry<String, Object[]> entry : actualMap.entrySet()) {
                        String key = entry.getKey();
                        Set<String> values =
                                java.util.Arrays.stream(entry.getValue())
                                        .map(Object::toString)
                                        .collect(java.util.stream.Collectors.toSet());
                        if ("Exact".equals(key)) {
                            actual.put(ClusterSubscriptionConfiguration.PubSubClusterChannelMode.EXACT, values);
                        } else if ("Pattern".equals(key)) {
                            actual.put(ClusterSubscriptionConfiguration.PubSubClusterChannelMode.PATTERN, values);
                        } else if ("Sharded".equals(key)) {
                            actual.put(ClusterSubscriptionConfiguration.PubSubClusterChannelMode.SHARDED, values);
                        }
                    }

                    return new PubSubStateImpl<>(desired, actual);
                });
    }

    @Override
    public CompletableFuture<String> clusterMeet(@NonNull String host, long port) {
        return commandManager.submitNewCommand(
                ClusterMeet, new String[] {host, Long.toString(port)}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clusterMeet(
            @NonNull String host, long port, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterMeet,
                new String[] {host, Long.toString(port)},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clusterForget(@NonNull String nodeId) {
        return commandManager.submitNewCommand(
                ClusterForget, new String[] {nodeId}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterReplicate(@NonNull String nodeId) {
        return commandManager.submitNewCommand(
                ClusterReplicate, new String[] {nodeId}, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String[]> clusterReplicas(@NonNull String nodeId) {
        return commandManager.submitNewCommand(
                ClusterReplicas,
                new String[] {nodeId},
                response -> castArray(handleArrayResponse(response), String.class));
    }

    @Override
    public CompletableFuture<ClusterValue<String[]>> clusterReplicas(
            @NonNull String nodeId, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterReplicas,
                new String[] {nodeId},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.ofSingleValue(castArray(handleArrayResponse(response), String.class))
                                : ClusterValue.ofMultiValue(
                                        castMapOfArrays(handleMapResponse(response), String.class)));
    }

    @Override
    public CompletableFuture<Long> clusterCountFailureReports(@NonNull String nodeId) {
        return commandManager.submitNewCommand(
                ClusterCountFailureReports, new String[] {nodeId}, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Long>> clusterCountFailureReports(
            @NonNull String nodeId, @NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterCountFailureReports,
                new String[] {nodeId},
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleLongResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clusterFailover() {
        return commandManager.submitNewCommand(
                ClusterFailover, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterFailover(@NonNull ClusterFailoverOptions options) {
        return commandManager.submitNewCommand(
                ClusterFailover, options.toArgs(), this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterSetSlot(
            long slot, @NonNull ClusterSetSlotOptions options) {
        String[] args = concatenateArrays(new String[] {Long.toString(slot)}, options.toArgs());
        return commandManager.submitNewCommand(ClusterSetslot, args, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterBumpEpoch() {
        return commandManager.submitNewCommand(
                ClusterBumpEpoch, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterSetConfigEpoch(long configEpoch) {
        return commandManager.submitNewCommand(
                ClusterSetConfigEpoch,
                new String[] {Long.toString(configEpoch)},
                this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterFlushSlots() {
        return commandManager.submitNewCommand(
                ClusterFlushSlots, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterReset() {
        return commandManager.submitNewCommand(
                ClusterReset, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterReset(@NonNull ClusterResetOptions options) {
        return commandManager.submitNewCommand(
                ClusterReset, options.toArgs(), this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> readonly() {
        return commandManager.submitNewCommand(
                ReadOnly, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> readwrite() {
        return commandManager.submitNewCommand(
                ReadWrite, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> asking() {
        return commandManager.submitNewCommand(Asking, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterSaveConfig() {
        return commandManager.submitNewCommand(
                ClusterSaveConfig, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clusterSaveConfig(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterSaveConfig,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clusterInfo() {
        return commandManager.submitNewCommand(
                ClusterInfo, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clusterInfo(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterInfo,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clusterNodes() {
        return commandManager.submitNewCommand(
                ClusterNodes, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clusterNodes(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterNodes,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Object[]> clusterShards() {
        return commandManager.submitNewCommand(
                ClusterShards, EMPTY_STRING_ARRAY, this::handleArrayResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object[]>> clusterShards(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterShards,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleArrayResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Object[]> clusterLinks() {
        return commandManager.submitNewCommand(
                ClusterLinks, EMPTY_STRING_ARRAY, this::handleArrayResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<Object[]>> clusterLinks(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterLinks,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleArrayResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clusterMyId() {
        return commandManager.submitNewCommand(
                ClusterMyId, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clusterMyId(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterMyId,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<String> clusterMyShardId() {
        return commandManager.submitNewCommand(
                ClusterMyShardId, EMPTY_STRING_ARRAY, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<ClusterValue<String>> clusterMyShardId(@NonNull Route route) {
        return commandManager.submitNewCommand(
                ClusterMyShardId,
                EMPTY_STRING_ARRAY,
                route,
                response ->
                        route instanceof SingleNodeRoute
                                ? ClusterValue.of(handleStringResponse(response))
                                : ClusterValue.of(handleMapResponse(response)));
    }

    @Override
    public CompletableFuture<Long> clusterKeySlot(@NonNull String key) {
        return commandManager.submitNewCommand(
                ClusterKeySlot, new String[] {key}, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long> clusterKeySlot(@NonNull GlideString key) {
        return commandManager.submitNewCommand(
                ClusterKeySlot, new GlideString[] {key}, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<Long> clusterCountKeysInSlot(long slot) {
        return commandManager.submitNewCommand(
                ClusterCountKeysInSlot, new String[] {Long.toString(slot)}, this::handleLongResponse);
    }

    @Override
    public CompletableFuture<String[]> clusterGetKeysInSlot(long slot, long count) {
        return commandManager.submitNewCommand(
                ClusterGetKeysInSlot,
                new String[] {Long.toString(slot), Long.toString(count)},
                response -> castArray(handleArrayResponse(response), String.class));
    }

    @Override
    public CompletableFuture<GlideString[]> clusterGetKeysInSlotBinary(long slot, long count) {
        return commandManager.submitNewCommand(
                ClusterGetKeysInSlot,
                new GlideString[] {gs(Long.toString(slot)), gs(Long.toString(count))},
                response -> castArray(handleArrayResponseBinary(response), GlideString.class));
    }

    @Override
    public CompletableFuture<String> clusterAddSlots(long @NonNull [] slots) {
        String[] args = Arrays.stream(slots).mapToObj(Long::toString).toArray(String[]::new);
        return commandManager.submitNewCommand(ClusterAddSlots, args, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterAddSlotsRange(long @NonNull [][] slotRanges) {
        String[] args =
                Arrays.stream(slotRanges)
                        .flatMap(range -> Arrays.stream(range).mapToObj(Long::toString))
                        .toArray(String[]::new);
        return commandManager.submitNewCommand(ClusterAddSlotsRange, args, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterDelSlots(long @NonNull [] slots) {
        String[] args = Arrays.stream(slots).mapToObj(Long::toString).toArray(String[]::new);
        return commandManager.submitNewCommand(ClusterDelSlots, args, this::handleStringResponse);
    }

    @Override
    public CompletableFuture<String> clusterDelSlotsRange(long @NonNull [][] slotRanges) {
        String[] args =
                Arrays.stream(slotRanges)
                        .flatMap(range -> Arrays.stream(range).mapToObj(Long::toString))
                        .toArray(String[]::new);
        return commandManager.submitNewCommand(ClusterDelSlotsRange, args, this::handleStringResponse);
    }

    /** Compute the Redis cluster hash slot for a key (CRC16 mod 16384). */
    private static int slotForKey(byte[] key) {
        int start = -1;
        for (int i = 0; i < key.length; i++) {
            if (key[i] == '{') {
                start = i;
                break;
            }
        }
        if (start != -1) {
            for (int i = start + 1; i < key.length; i++) {
                if (key[i] == '}') {
                    // First '}' closes the tag. Hash the tag only when it is non-empty;
                    // an empty tag ("{}") hashes the whole key.
                    if (i != start + 1) {
                        byte[] tag = new byte[i - start - 1];
                        System.arraycopy(key, start + 1, tag, 0, tag.length);
                        key = tag;
                    }
                    break;
                }
            }
        }
        int crc = 0;
        for (byte b : key) {
            crc ^= (b & 0xFF) << 8;
            for (int j = 0; j < 8; j++) {
                if ((crc & 0x8000) != 0) {
                    crc = ((crc << 1) ^ 0x1021) & 0xFFFF;
                } else {
                    crc = (crc << 1) & 0xFFFF;
                }
            }
        }
        return crc % 16384;
    }
}
