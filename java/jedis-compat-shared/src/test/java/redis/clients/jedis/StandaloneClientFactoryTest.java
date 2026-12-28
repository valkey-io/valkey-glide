/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.RequestException;
import java.util.concurrent.ExecutionException;
import org.junit.jupiter.api.Test;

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
