/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.configuration;

import glide.api.GlideClusterClient;
import lombok.Builder;
import lombok.Getter;
import lombok.experimental.SuperBuilder;

/**
 * Represents the configuration settings for a Cluster mode client {@link GlideClusterClient}.
 *
 * @example
 *     <pre>{@code
 * GlideClusterClientConfiguration glideClientConfiguration =
 *     GlideClusterClientConfiguration.builder()
 *         .address(node1address)
 *         .address(node2address)
 *         .useTLS(true)
 *         .readFrom(ReadFrom.PREFER_REPLICA)
 *         .credentials(credentialsConfiguration)
 *         .requestTimeout(2000)
 *         .clientName("GLIDE")
 *         .subscriptionConfiguration(subscriptionConfiguration)
 *         .reconnectStrategy(reconnectionConfiguration)
 *         .inflightRequestsLimit(1000)
 *         .recoveryRequestsQueueSize(1000)
 *         .clientSideCache(ClientSideCache.create(1024, 60000))
 *         .advancedConfiguration(AdvancedGlideClusterClientConfiguration.builder().connectionTimeout(500).build())
 *         .build();
 * }</pre>
 */
@SuperBuilder
@Getter
public class GlideClusterClientConfiguration extends BaseClientConfiguration {

    /** Client-side cache configuration. If provided, enables caching for this client. */
    private final ClientSideCache clientSideCache;

    /** Subscription configuration for the current client. */
    private final ClusterSubscriptionConfiguration subscriptionConfiguration;

    /** Advanced configuration settings for the client. */
    @Builder.Default
    private final AdvancedGlideClusterClientConfiguration advancedConfiguration =
            AdvancedGlideClusterClientConfiguration.builder().build();

    /**
     * The maximum number of requests to buffer in the recovery queue when a cluster reconnect is in
     * progress. Buffered requests are retried transparently after reconnection. Requests beyond this
     * limit are failed immediately to provide bounded memory usage. If not set, a default value of
     * 1000 will be used. Set to 0 to disable the recovery queue and restore fail-fast behaviour.
     */
    private final Integer recoveryRequestsQueueSize;

    /**
     * Routes {@code FT.SEARCH}, {@code FT.AGGREGATE} and {@code FT.PROFILE} to a random slot instead
     * of the slot owned by the index, spreading queries across the shards of a cluster.
     *
     * <p>When {@code true}, these commands, without {@code WITHCURSOR} or {@code LOCALONLY}, are
     * routed to a random slot. Only the slot changes; the configured {@code readFrom} still picks the
     * node within that shard.
     *
     * <p>Requires the valkey-search coordinator (the module loaded with {@code --use-coordinator}) to
     * be running on every shard. Without it, queries fail with an {@code Index not found} error on
     * shards that do not hold the index, or, when the index exists on every primary, return only the
     * documents of the shard they reach.
     *
     * <p>If not set, these commands are routed by the slot of the index (equivalent to {@code
     * false}).
     */
    @Builder.Default private final boolean searchCoordinator = false;

    /**
     * Keeps one connection per node instead of two.
     *
     * <p>By default each node also gets a management connection that carries only topology queries.
     * When {@code true}, the topology queries share the node's connection with commands: they wait
     * behind in-flight commands and are bounded by the connection timeout, so a blocking command on
     * that connection delays one topology check instead of stopping them.
     *
     * <p>While a blocking command is in flight, each attempt of a slot refresh can wait up to twice
     * the connection timeout (three times when the topology is refreshed from the initial nodes):
     * once for the topology query behind the blocking command and once for that node's health check.
     * A refresh makes up to 4 attempts, with about 3 seconds of backoff between them in total, and
     * each attempt picks its nodes again, so an attempt that picks another blocked node can wait as
     * long again. While the nodes the checks pick stay blocked, successive checks can find no
     * topology.
     *
     * <p>A raw {@code MULTI} sent as a custom command is refused with an error, because a topology
     * query could be queued in the open transaction. Use an atomic batch (transaction) instead.
     *
     * <p>If not set, each node gets a management connection (equivalent to {@code false}).
     */
    @Builder.Default private final boolean disableManagementConnections = false;
}
