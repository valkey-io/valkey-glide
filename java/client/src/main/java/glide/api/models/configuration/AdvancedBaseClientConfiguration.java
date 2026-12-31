/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.configuration;

import lombok.Builder;
import lombok.Getter;
import lombok.experimental.SuperBuilder;

/**
 * Advanced configuration settings class for creating a client. Shared settings for standalone and
 * cluster clients.
 */
@Getter
@SuperBuilder
public abstract class AdvancedBaseClientConfiguration {

    /**
     * The duration in milliseconds to wait for a TCP/TLS connection to complete. This applies both
     * during initial client creation and any reconnection that may occur during request processing.
     *
     * <p>If not explicitly set, a default value of 2000 milliseconds will be used by the Rust core.
     *
     * <p>**Note**: A high connection timeout may lead to prolonged blocking of the entire command
     * pipeline.
     */
    private final Integer connectionTimeout;

    /**
     * The advanced TLS configuration settings.
     *
     * <p>This allows for more granular control of TLS behavior, such as enabling an insecure mode
     * that bypasses certificate validation.
     */
    @Builder.Default
    private final TlsAdvancedConfiguration tlsAdvancedConfiguration =
            TlsAdvancedConfiguration.builder().build();

    /**
     * Controls TCP_NODELAY socket option (Nagle's algorithm).
     *
     * <p>When true, disables Nagle's algorithm for lower latency by sending packets immediately
     * without buffering. This is optimal for Redis/Valkey workloads with many small requests.
     *
     * <p>When false, enables Nagle's algorithm to reduce network overhead by buffering small packets.
     * This may increase latency by up to 200ms but reduces the number of packets sent.
     *
     * <p>If not explicitly set, a default value of true will be used by the Rust core.
     */
    private final Boolean tcpNoDelay;

    /**
     * Controls whether the client starts its commands in the order they were submitted.
     *
     * <p>When true, commands that the client receives without waiting for earlier replies (for
     * example futures issued back to back from one thread) start, and are sent, in the order they
     * were submitted. This holds with one native runtime worker thread (the default) and while a node
     * connection's request queue has room: a command that finds it full waits, and a later command
     * that finds room is sent first. It costs throughput when the runtime worker is saturated.
     *
     * <p>A client created with {@code lazyConnect(true)} connects when its first command arrives;
     * commands submitted while it is still connecting can start in any order. Wait for one command to
     * complete before relying on the order.
     *
     * <p>When false, each command starts as soon as the runtime picks up its task, which can reorder
     * commands submitted close together.
     *
     * <p>If not explicitly set, the {@code GLIDE_SUBMISSION_ORDER} environment variable decides, read
     * when the client is created: {@code 1} turns it on; unset or any other value leaves it off.
     */
    private final Boolean submissionOrder;

    /**
     * The interval in milliseconds between PubSub subscription reconciliation attempts.
     *
     * <p>The reconciliation process ensures that the client's desired subscriptions match the actual
     * subscriptions on the server. This is useful when subscriptions may have been lost due to
     * network issues or server restarts.
     *
     * <p>If not explicitly set, the Rust core will use its default reconciliation interval.
     *
     * <p>Must be a positive integer if set.
     */
    private final Integer pubsubReconciliationIntervalMs;

    /** Abstract builder class for {@link AdvancedBaseClientConfiguration}. */
    public abstract static class AdvancedBaseClientConfigurationBuilder<
            C extends AdvancedBaseClientConfiguration,
            B extends AdvancedBaseClientConfigurationBuilder<C, B>> {

        /**
         * Sets the PubSub reconciliation interval in milliseconds.
         *
         * @param pubsubReconciliationIntervalMs The interval in milliseconds (must be positive)
         * @return This builder
         * @throws IllegalArgumentException if the value is not positive
         */
        public B pubsubReconciliationIntervalMs(Integer pubsubReconciliationIntervalMs) {
            if (pubsubReconciliationIntervalMs != null && pubsubReconciliationIntervalMs <= 0) {
                throw new IllegalArgumentException(
                        "pubsubReconciliationIntervalMs must be positive, got: "
                                + pubsubReconciliationIntervalMs);
            }
            this.pubsubReconciliationIntervalMs = pubsubReconciliationIntervalMs;
            return self();
        }
    }
}
