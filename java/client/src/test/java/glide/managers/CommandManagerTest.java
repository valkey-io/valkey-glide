/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.managers;

import static command_request.CommandRequestOuterClass.RequestType.Info;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.anyBoolean;
import static org.mockito.ArgumentMatchers.anyInt;
import static org.mockito.ArgumentMatchers.anyLong;
import static org.mockito.ArgumentMatchers.eq;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import glide.internal.GlideCoreClient;
import java.util.concurrent.CompletableFuture;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;

public class CommandManagerTest {

    private static final long REQUEST_TIMEOUT_MS = 250;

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
