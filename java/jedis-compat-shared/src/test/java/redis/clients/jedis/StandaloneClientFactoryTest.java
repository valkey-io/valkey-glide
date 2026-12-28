/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.Mockito.atLeastOnce;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.mockStatic;
import static org.mockito.Mockito.never;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import glide.api.GlideClient;
import glide.api.models.configuration.GlideClientConfiguration;
import glide.api.models.configuration.NodeDiscoveryMode;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.RequestException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import org.junit.jupiter.api.Test;
import org.mockito.ArgumentCaptor;
import org.mockito.MockedStatic;

class StandaloneClientFactoryTest {

    /** The error glide-core returns when the node replied to INFO REPLICATION as a replica. */
    @Test
    void replicaReplyIsDetectedAsNodeNotPrimary() {
        ExecutionException e =
                new ExecutionException(
                        new ClosingException(
                                "Failed to create glide-core client: Received error: No primary node found"
                                        + " - ClientError: INFO REPLICATION replies: 127.0.0.1:6380:"
                                        + " role:slave, master_host:127.0.0.1, master_port:6379"));
        assertTrue(StandaloneClientFactory.isNodeNotPrimary(e));
    }

    /** Connection, authentication and TLS failures must not be retried with STATIC discovery. */
    @Test
    void connectionFailuresAreNotDetectedAsNodeNotPrimary() {
        String[] connectionFailures = {
            "Failed to create glide-core client: Received error: Connection refused (os error 61)",
            "Failed to create glide-core client: Received error: WRONGPASS invalid username-password"
                    + " pair or user is disabled.",
            "Failed to create glide-core client: Received error: invalid peer certificate",
        };
        for (String message : connectionFailures) {
            assertFalse(
                    StandaloneClientFactory.isNodeNotPrimary(
                            new ExecutionException(new ClosingException(message))),
                    message);
        }
    }

    @Test
    void primaryIsCreatedWithStandardDiscoveryOnly() throws Exception {
        GlideClient primary = mock(GlideClient.class);
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(CompletableFuture.completedFuture(primary));

            assertSame(primary, createClient());

            assertEquals(Arrays.asList(NodeDiscoveryMode.STANDARD), requestedDiscoveryModes(glide));
            verify(primary, never()).ping();
        }
    }

    @Test
    void replicaIsCreatedAgainWithStaticDiscoveryAndChecked() throws Exception {
        GlideClient replica = mock(GlideClient.class);
        when(replica.ping()).thenReturn(CompletableFuture.completedFuture("PONG"));
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(failed(NOT_PRIMARY_ERROR))
                    .thenReturn(CompletableFuture.completedFuture(replica));

            assertSame(replica, createClient());

            assertEquals(
                    Arrays.asList(NodeDiscoveryMode.STANDARD, NodeDiscoveryMode.STATIC),
                    requestedDiscoveryModes(glide));
            verify(replica, never()).close();
        }
    }

    /** STATIC discovery keeps a node it could not reach, so the replica must answer a PING. */
    @Test
    void staticClientThatDoesNotAnswerIsClosedAndFails() throws Exception {
        GlideClient unreachable = mock(GlideClient.class);
        when(unreachable.ping()).thenReturn(failed("Connection refused (os error 61)"));
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(failed(NOT_PRIMARY_ERROR))
                    .thenReturn(CompletableFuture.completedFuture(unreachable));

            assertThrows(ExecutionException.class, StandaloneClientFactoryTest::createClient);

            verify(unreachable).close();
        }
    }

    /** A user whose ACL denies PING still gets the replica: the NOPERM reply came from the server. */
    @Test
    void staticClientWhosePingIsDeniedByAclIsReturned() throws Exception {
        GlideClient replica = mock(GlideClient.class);
        CompletableFuture<String> denied = new CompletableFuture<>();
        denied.completeExceptionally(
                new RequestException(
                        "An error was signalled by the server: - PermissionDenied: User reader has no"
                                + " permissions to run the 'ping' command"));
        when(replica.ping()).thenReturn(denied);
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(failed(NOT_PRIMARY_ERROR))
                    .thenReturn(CompletableFuture.completedFuture(replica));

            assertSame(replica, createClient());

            verify(replica, never()).close();
        }
    }

    @Test
    void connectionFailureIsNotRetried() {
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(failed("WRONGPASS invalid username-password pair"));

            assertThrows(ExecutionException.class, StandaloneClientFactoryTest::createClient);

            assertEquals(Arrays.asList(NodeDiscoveryMode.STANDARD), requestedDiscoveryModes(glide));
        }
    }

    /** A client that is created after the caller was interrupted must not be leaked. */
    @Test
    void clientCreatedAfterInterruptIsClosed() throws Exception {
        GlideClient late = mock(GlideClient.class);
        CompletableFuture<GlideClient> pending = new CompletableFuture<>();
        try (MockedStatic<GlideClient> glide = mockStatic(GlideClient.class)) {
            glide
                    .when(() -> GlideClient.createClient(any(GlideClientConfiguration.class)))
                    .thenReturn(pending);

            Thread.currentThread().interrupt();
            assertThrows(InterruptedException.class, StandaloneClientFactoryTest::createClient);
            pending.complete(late);

            verify(late).close();
        } finally {
            Thread.interrupted();
        }
    }

    private static final String NOT_PRIMARY_ERROR =
            "Received error: No primary node found - ClientError: INFO REPLICATION replies:"
                    + " 127.0.0.1:6380: role:slave";

    private static GlideClient createClient() throws InterruptedException, ExecutionException {
        return StandaloneClientFactory.createClient(
                "localhost", 6380, DefaultJedisClientConfig.builder().build(), true);
    }

    private static <T> CompletableFuture<T> failed(String message) {
        CompletableFuture<T> future = new CompletableFuture<>();
        future.completeExceptionally(
                new ClosingException("Failed to create glide-core client: " + message));
        return future;
    }

    private static List<NodeDiscoveryMode> requestedDiscoveryModes(MockedStatic<GlideClient> glide) {
        ArgumentCaptor<GlideClientConfiguration> configs =
                ArgumentCaptor.forClass(GlideClientConfiguration.class);
        glide.verify(() -> GlideClient.createClient(configs.capture()), atLeastOnce());
        List<NodeDiscoveryMode> modes = new ArrayList<>();
        for (GlideClientConfiguration config : configs.getAllValues()) {
            modes.add(config.getNodeDiscoveryMode());
        }
        return modes;
    }

    /** Only the client-creation error type qualifies, whatever the message says. */
    @Test
    void otherExceptionTypesAreNotDetectedAsNodeNotPrimary() {
        assertFalse(
                StandaloneClientFactory.isNodeNotPrimary(
                        new ExecutionException(
                                new RequestException(StandaloneClientFactory.NO_PRIMARY_NODE_FOUND))));
        assertFalse(
                StandaloneClientFactory.isNodeNotPrimary(
                        new ExecutionException(new ClosingException(null))));
    }
}
