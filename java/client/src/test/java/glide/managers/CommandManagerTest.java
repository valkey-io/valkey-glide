/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.managers;

import static command_request.CommandRequestOuterClass.RequestType.Info;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.anyBoolean;
import static org.mockito.ArgumentMatchers.anyInt;
import static org.mockito.ArgumentMatchers.anyLong;
import static org.mockito.ArgumentMatchers.eq;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.mockStatic;
import static org.mockito.Mockito.never;
import static org.mockito.Mockito.times;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import command_request.CommandRequestOuterClass.RequestType;
import glide.api.OpenTelemetry;
import glide.api.OpenTelemetry.GlideSpanContext;
import glide.api.models.Batch;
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
    }

    private static void submit(CommandManager manager, String path) {
        switch (path) {
            case "normal":
                manager.submitNewCommand(RequestType.Get, new String[] {"key"}, response -> "OK").join();
                break;
            case "blocking":
                manager
                        .submitBlockingCommand(RequestType.BLPop, new String[] {"key", "1"}, response -> "OK")
                        .join();
                break;
            case "batch":
                manager
                        .submitNewBatch(new Batch(false).ping(), false, Optional.empty(), response -> "OK")
                        .join();
                break;
            default:
                throw new AssertionError(path);
        }
    }

    private static String spanName(String path) {
        switch (path) {
            case "normal":
                return "Get";
            case "blocking":
                return "BLPop";
            default:
                return "Batch";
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
            for (String path : new String[] {"normal", "blocking", "batch"}) {
                submit(manager, path);
                assertEquals(0, pointer.get());
            }
            assertEquals(0, captures.get());
        } finally {
            OpenTelemetry.setParentSpanContextProvider(null);
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"normal", "blocking", "batch"})
    void forwardsExactParentContext(String path) {
        AtomicLong pointer = new AtomicLong();
        GlideCoreClient core = coreClient(pointer);
        try (MockedStatic<OpenTelemetry> telemetry = mockStatic(OpenTelemetry.class);
                MockedStatic<OpenTelemetryResolver> resolver = mockStatic(OpenTelemetryResolver.class)) {
            telemetry.when(OpenTelemetry::shouldSample).thenReturn(true);
            telemetry.when(OpenTelemetry::getParentSpanContext).thenReturn(PARENT);
            resolver
                    .when(
                            () ->
                                    OpenTelemetryResolver.createLeakedOtelSpanWithTraceContext(
                                            spanName(path),
                                            PARENT.getTraceId(),
                                            PARENT.getSpanId(),
                                            PARENT.getTraceFlags(),
                                            PARENT.getTraceState()))
                    .thenReturn(123L);
            submit(new CommandManager(core), path);
            assertEquals(123L, pointer.get());
            resolver.verify(
                    () ->
                            OpenTelemetryResolver.createLeakedOtelSpanWithTraceContext(
                                    spanName(path),
                                    PARENT.getTraceId(),
                                    PARENT.getSpanId(),
                                    PARENT.getTraceFlags(),
                                    PARENT.getTraceState()));
            resolver.verifyNoMoreInteractions();
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"normal", "blocking", "batch"})
    void sampledOperationsCaptureParentOnce(String path) {
        AtomicLong pointer = new AtomicLong();
        GlideCoreClient core = coreClient(pointer);
        try (MockedStatic<OpenTelemetry> telemetry = mockStatic(OpenTelemetry.class)) {
            AtomicInteger phase = new AtomicInteger();
            Thread submittingThread = Thread.currentThread();
            telemetry
                    .when(OpenTelemetry::shouldSample)
                    .thenAnswer(
                            invocation -> {
                                assertEquals(0, phase.getAndIncrement());
                                return true;
                            });
            telemetry
                    .when(OpenTelemetry::getParentSpanContext)
                    .thenAnswer(
                            invocation -> {
                                assertEquals(1, phase.getAndIncrement());
                                assertSame(submittingThread, Thread.currentThread());
                                return PARENT;
                            });
            submit(new CommandManager(core), path);
            assertEquals(2, phase.get());
            telemetry.verify(OpenTelemetry::getParentSpanContext, times(1));
            assertNotEquals(0, pointer.get());
        } finally {
            // The mocked transport does not consume spans as the real JNI command path does.
            if (pointer.get() != 0) OpenTelemetryResolver.dropOtelSpan(pointer.get());
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"normal", "blocking", "batch"})
    void unsampledOperationsDoNotCaptureContextOrAllocateSpans(String path) {
        AtomicLong pointer = new AtomicLong();
        GlideCoreClient core = coreClient(pointer);
        try (MockedStatic<OpenTelemetry> telemetry = mockStatic(OpenTelemetry.class)) {
            telemetry.when(OpenTelemetry::shouldSample).thenReturn(false);
            submit(new CommandManager(core), path);
            telemetry.verify(OpenTelemetry::getParentSpanContext, never());
            assertEquals(0, pointer.get());
        } finally {
            if (pointer.get() != 0) OpenTelemetryResolver.dropOtelSpan(pointer.get());
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"normal", "blocking", "batch"})
    void missingParentUsesExistingStandaloneCreation(String path) {
        AtomicLong pointer = new AtomicLong();
        GlideCoreClient core = coreClient(pointer);
        try (MockedStatic<OpenTelemetry> telemetry = mockStatic(OpenTelemetry.class)) {
            telemetry.when(OpenTelemetry::shouldSample).thenReturn(true);
            submit(new CommandManager(core), path);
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
