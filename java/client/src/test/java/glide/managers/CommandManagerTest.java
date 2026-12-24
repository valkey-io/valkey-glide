/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.managers;

import static command_request.CommandRequestOuterClass.RequestType.Info;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.anyBoolean;
import static org.mockito.ArgumentMatchers.anyInt;
import static org.mockito.ArgumentMatchers.anyLong;
import static org.mockito.ArgumentMatchers.eq;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.mockStatic;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import command_request.CommandRequestOuterClass.RequestType;
import glide.api.OpenTelemetry;
import glide.api.OpenTelemetry.GlideSpanContext;
import glide.api.models.Batch;
import glide.api.models.commands.scan.ClusterScanCursor;
import glide.api.models.commands.scan.ScanOptions;
import glide.ffi.resolvers.OpenTelemetryResolver;
import glide.internal.GlideCoreClient;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;
import org.junit.jupiter.params.provider.ValueSource;
import org.mockito.MockedStatic;

public class CommandManagerTest {

    private static final long REQUEST_TIMEOUT_MS = 250;

    private static final GlideSpanContext PARENT =
            new GlideSpanContext(
                    "0af7651916cd43dd8448eb211c80319c", "b7ad6b7169203331", 1, "vendor=value");

    private static GlideCoreClient coreClient(AtomicLong spanPointer) {
        GlideCoreClient core = mock(GlideCoreClient.class);
        when(core.isConnected()).thenReturn(true);
        when(core.executeCommandAsync(
                        anyInt(),
                        any(),
                        anyBoolean(),
                        anyInt(),
                        any(),
                        anyBoolean(),
                        anyBoolean(),
                        anyLong(),
                        anyLong()))
                .thenAnswer(
                        invocation -> {
                            spanPointer.set(invocation.getArgument(8));
                            return CompletableFuture.completedFuture("OK");
                        });
        when(core.executeBatchAsync(
                        any(),
                        any(),
                        anyBoolean(),
                        anyBoolean(),
                        anyInt(),
                        anyBoolean(),
                        anyBoolean(),
                        anyBoolean(),
                        anyInt(),
                        any(),
                        anyBoolean(),
                        anyLong(),
                        anyLong()))
                .thenAnswer(
                        invocation -> {
                            spanPointer.set(invocation.getArgument(12));
                            return CompletableFuture.completedFuture("OK");
                        });
        return core;
    
    @Test
    void submitClusterScan_passesAllowNonCoveredSlots() {
        GlideCoreClient core = mock(GlideCoreClient.class);
        when(core.isConnected()).thenReturn(true);
        when(core.executeClusterScanAsync(
                        any(), any(), anyLong(), any(), eq(true), anyBoolean()))
                .thenReturn(CompletableFuture.completedFuture(null));
        CommandManager manager = new CommandManager(core, REQUEST_TIMEOUT_MS, null);

        manager.submitClusterScan(
                ClusterScanCursor.INITIAL_CURSOR_INSTANCE,
                ScanOptions.builder().allowNonCoveredSlots(true).build(),
                response -> response);

        verify(core)
                .executeClusterScanAsync(
                        any(), any(), anyLong(), any(), eq(true), anyBoolean());
    }

    private static void submit(CommandManager manager, String spanName) {
        switch (spanName) {
            case "Get":
                manager.submitNewCommand(RequestType.Get, new String[] {"key"}, response -> "OK").join();
                break;
            case "BLPop":
                manager
                        .submitBlockingCommand(RequestType.BLPop, new String[] {"key", "1"}, response -> "OK")
                        .join();
                break;
            case "Batch":
                manager
                        .submitNewBatch(new Batch(false).ping(), false, Optional.empty(), response -> "OK")
                        .join();
                break;
            default:
                throw new AssertionError(spanName);
        }
    }

    @Test
    void uninitializedTelemetryDoesNotCaptureProviderOrAllocateSpan() {
        assertFalse(OpenTelemetry.isInitialized());
        AtomicInteger captures = new AtomicInteger();
        AtomicLong pointer = new AtomicLong();
        OpenTelemetry.setParentSpanContextProvider(
                () -> {
                    captures.incrementAndGet();
                    return PARENT;
                });
        try {
            CommandManager manager = new CommandManager(coreClient(pointer));
            for (String spanName : new String[] {"Get", "BLPop", "Batch"}) {
                submit(manager, spanName);
                assertEquals(0, pointer.get());
            }
            assertEquals(0, captures.get());
        } finally {
            OpenTelemetry.setParentSpanContextProvider(null);
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"Get", "BLPop", "Batch"})
    void forwardsExactParentContext(String spanName) {
        AtomicLong pointer = new AtomicLong();
        GlideCoreClient core = coreClient(pointer);
        try (MockedStatic<OpenTelemetry> telemetry = mockStatic(OpenTelemetry.class);
                MockedStatic<OpenTelemetryResolver> resolver = mockStatic(OpenTelemetryResolver.class)) {
            telemetry.when(OpenTelemetry::shouldSample).thenReturn(true);
            telemetry.when(OpenTelemetry::getParentSpanContext).thenReturn(PARENT);
            MockedStatic.Verification create =
                    () ->
                            OpenTelemetryResolver.createLeakedOtelSpanWithTraceContext(
                                    spanName,
                                    PARENT.getTraceId(),
                                    PARENT.getSpanId(),
                                    PARENT.getTraceFlags(),
                                    PARENT.getTraceState());
            resolver.when(create).thenReturn(123L);
            submit(new CommandManager(core), spanName);
            assertEquals(123L, pointer.get());
            telemetry.verify(OpenTelemetry::shouldSample);
            telemetry.verify(OpenTelemetry::getParentSpanContext);
            resolver.verify(create);
            resolver.verifyNoMoreInteractions();
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"Get", "BLPop", "Batch"})
    void missingParentUsesExistingStandaloneCreation(String spanName) {
        AtomicLong pointer = new AtomicLong();
        GlideCoreClient core = coreClient(pointer);
        try (MockedStatic<OpenTelemetry> telemetry = mockStatic(OpenTelemetry.class)) {
            telemetry.when(OpenTelemetry::shouldSample).thenReturn(true);
            submit(new CommandManager(core), spanName);
            assertNotEquals(0, pointer.get());
        } finally {
            if (pointer.get() != 0) OpenTelemetryResolver.dropOtelSpan(pointer.get());
        }
    }

    /**
     * A partial-results call must not get a Java-side timer: the core returns the per-node map at the
     * request timeout minus a margin and ends the call at the timeout plus that margin, so a Java
     * timer at the timeout would race the map. A plain call keeps the timer.
     */
    @ParameterizedTest
    @CsvSource({"true, 0", "false, " + REQUEST_TIMEOUT_MS})
    public void submitCommand_java_timer_is_off_only_for_partial_results(
            boolean allowPartialResults, long expectedTimeoutMs) {
        GlideCoreClient coreClient = mock(GlideCoreClient.class);
        when(coreClient.isConnected()).thenReturn(true);
        when(coreClient.getRequestTimeoutMillis()).thenReturn(REQUEST_TIMEOUT_MS);
        when(coreClient.executeCommandAsync(
                        anyInt(),
                        any(),
                        anyBoolean(),
                        anyInt(),
                        any(),
                        anyBoolean(),
                        anyBoolean(),
                        anyLong(),
                        anyLong()))
                .thenReturn(new CompletableFuture<>());
        CommandManager commandManager = new CommandManager(coreClient);

        if (allowPartialResults) {
            commandManager.submitNewCommandWithPartialResults(
                    Info, new String[0], null, response -> null);
        } else {
            commandManager.submitNewCommand(Info, new String[0], null, response -> null);
        }

        verify(coreClient)
                .executeCommandAsync(
                        anyInt(),
                        any(),
                        anyBoolean(),
                        anyInt(),
                        any(),
                        anyBoolean(),
                        eq(allowPartialResults),
                        eq(expectedTimeoutMs),
                        anyLong());
    }
}
