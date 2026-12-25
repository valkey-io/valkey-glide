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

    /**
     * How long, in milliseconds, the oldest request on a node's connection may wait for a reply
     * before reads stop going to that node.
     *
     * <p>A node that stops answering but keeps its connection open (a frozen process or VM, a
     * half-open network path) otherwise keeps its share of reads, and each of them fails after the
     * full request timeout until the connection closes. With this set, a read strategy other than
     * {@link ReadFrom#PRIMARY} skips such a node, as it skips a disconnected one, and uses it again
     * as soon as it answers. If every candidate node is skipped, the read goes to the primary. Writes
     * and commands routed to a specific node are not affected. The request timeout is a good value.
     *
     * <p>If not explicitly set, reads are not moved off a node that stopped answering.
     *
     * <p>Must be a positive integer if set.
     */
    private final Integer unresponsiveNodeThresholdMs;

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

        /**
         * Sets how long, in milliseconds, the oldest request on a node's connection may wait for a
         * reply before reads stop going to that node.
         *
         * @param unresponsiveNodeThresholdMs The threshold in milliseconds (must be positive)
         * @return This builder
         * @throws IllegalArgumentException if the value is not positive
         */
        public B unresponsiveNodeThresholdMs(Integer unresponsiveNodeThresholdMs) {
            if (unresponsiveNodeThresholdMs != null && unresponsiveNodeThresholdMs <= 0) {
                throw new IllegalArgumentException(
                        "unresponsiveNodeThresholdMs must be positive, got: " + unresponsiveNodeThresholdMs);
            }
            this.unresponsiveNodeThresholdMs = unresponsiveNodeThresholdMs;
            return self();
        }
    }
}
