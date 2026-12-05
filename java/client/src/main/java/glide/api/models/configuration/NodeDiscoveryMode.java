/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.configuration;

/**
 * Controls how the client discovers node roles and topology in standalone mode.
 *
 * <ul>
 *   <li>{@link #STANDARD} - Default: verify node roles via INFO REPLICATION, use only provided
 *       addresses.
 *   <li>{@link #STATIC} - Skip role detection entirely. Trust provided addresses as-is; first
 *       address is primary. Use when connecting through a proxy (e.g., Envoy) or when the topology
 *       is known and static.
 *   <li>{@link #DISCOVER_ALL} - Discover full topology (primary + all replicas) from any starting
 *       node. Provide any single node address and the client will find and connect to all other
 *       nodes.
 * </ul>
 */
public enum NodeDiscoveryMode {
    /** Default: verify node roles via INFO REPLICATION, use only provided addresses. */
    STANDARD,
    /**
     * Skip role detection entirely. Trust provided addresses as-is; first address is primary. Use
     * when connecting through a proxy (e.g., Envoy) or when the topology is known and static.
     *
     * <p>Note: Do not set {@code clientName} when using this mode with a proxy.
     */
    STATIC,
    /**
     * Discover full topology (primary + all replicas) from any starting node. Provide any single node
     * address and the client will find and connect to all other nodes.
     *
     * <p>Discovery connects to the addresses that the servers report in {@code INFO REPLICATION}. If
     * the client cannot reach them, as with managed services that report internal replication
     * addresses, the client uses only the nodes it reached (reads may go to the primary), or fails
     * with "No primary node found" when the primary is unreachable. In that case use {@link
     * #STANDARD} with every node endpoint.
     */
    DISCOVER_ALL
}
