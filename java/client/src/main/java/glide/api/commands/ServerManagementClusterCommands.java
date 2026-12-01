/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.commands;

import glide.api.models.ClusterValue;
import glide.api.models.commands.FlushMode;
import glide.api.models.commands.InfoOptions;
import glide.api.models.commands.InfoOptions.Section;
import glide.api.models.configuration.RequestRoutingConfiguration.Route;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import lombok.NonNull;

/**
 * Supports commands for the "Server Management Commands" group for a cluster client.
 *
 * @see <a href="https://valkey.io/commands/?group=server">Server Management Commands</a>
 */
public interface ServerManagementClusterCommands {

    /**
     * Gets information and statistics about the server using the {@link Section#DEFAULT} option. The
     * command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @return A <code>Map{@literal <String, String>}</code> with each address as the key and its
     *     corresponding value is the information for the node.
     * @example
     *     <pre>{@code
     * ClusterValue<String> payload = clusterClient.info().get();
     * // By default, the command is sent to multiple nodes, expecting a MultiValue result.
     * for (Map.Entry<String, String> entry : payload.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + entry.getKey() + "]: " + entry.getValue());
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> info();

    /**
     * Gets information and statistics about the server. If no argument is provided, so the {@link
     * Section#DEFAULT} option is assumed.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>String</code> containing the information for the default sections. When
     *     specifying a <code>route</code> other than a single node, it returns a <code>
     *     Map{@literal <String, String>}</code> with each address as the key and its corresponding
     *     value is the information for the node.
     * @example
     *     <pre>{@code
     * ClusterValue<String> payload = clusterClient.info(ALL_NODES).get();
     * // Command sent to all nodes via ALL_NODES route, expecting MultiValue result.
     * for (Map.Entry<String, String> entry : payload.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + entry.getKey() + "]: " + entry.getValue());
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> info(Route route);

    /**
     * Gets information and statistics about the server.<br>
     * Starting from server version 7, command supports multiple section arguments.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @param sections A list of {@link InfoOptions.Section} values specifying which sections of
     *     information to retrieve. When no parameter is provided, the {@link
     *     InfoOptions.Section#DEFAULT} option is assumed.
     * @return A <code>Map{@literal <String, String>}</code> with each address as the key and its
     *     corresponding value is the information of the sections requested for the node.
     * @example
     *     <pre>{@code
     * ClusterValue<String> payload = clusterClient.info(new Section[] { Section.STATS }).get();
     * // By default, the command is sent to multiple nodes, expecting a MultiValue result.
     * for (Map.Entry<String, String> entry : payload.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + entry.getKey() + "]: " + entry.getValue());
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> info(Section[] sections);

    /**
     * Gets information and statistics about the server.<br>
     * Starting from server version 7, command supports multiple section arguments.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @param sections A list of {@link InfoOptions.Section} values specifying which sections of
     *     information to retrieve. When no parameter is provided, the {@link
     *     InfoOptions.Section#DEFAULT} option is assumed.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>String</code> with the containing the information for the sections requested.
     *     When specifying a <code>route</code> other than a single node, it returns a <code>
     *     Map{@literal <String, String>}</code> with each address as the key and its corresponding
     *     value is the information of the sections requested for the node.
     * @example
     *     <pre>{@code
     * ClusterValue<String> payload = clusterClient.info(new Section[] { Section.STATS }, RANDOM).get();
     * // Command sent to a single random node via RANDOM route, expecting SingleValue result.
     * assert data.getSingleValue().contains("total_net_input_bytes");
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> info(Section[] sections, Route route);

    /**
     * Gets information and statistics about the server from all primary nodes using the {@link
     * Section#DEFAULT} option, keeping the replies of the nodes that answered when other nodes fail.
     * Same as {@link #infoWithPartialResults(Section[])} with no sections.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @return See {@link #infoWithPartialResults(Section[])}.
     * @example
     *     <pre>{@code
     * ClusterValue<Object> payload = clusterClient.infoWithPartialResults().get();
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object>> infoWithPartialResults();

    /**
     * Gets information and statistics about the server using the {@link Section#DEFAULT} option,
     * keeping the replies of the nodes that answered when other nodes fail. Same as {@link
     * #infoWithPartialResults(Section[], Route)} with no sections.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return See {@link #infoWithPartialResults(Section[], Route)}.
     * @example
     *     <pre>{@code
     * ClusterValue<Object> payload = clusterClient.infoWithPartialResults(ALL_NODES).get();
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object>> infoWithPartialResults(Route route);

    /**
     * Gets information and statistics about the server from all primary nodes, keeping the replies of
     * the nodes that answered when other nodes fail.<br>
     * Starting from server version 7, command supports multiple section arguments.<br>
     * Unlike {@link #info(Section[])}, a node that fails does not fail the call: its entry holds the
     * error for that node instead of its reply, even when every node fails.<br>
     * A node that has not answered by the request timeout minus a margin of a tenth of it, kept
     * between 2 ms and 100 ms (a quarter of it under 8 ms), holds a {@link
     * glide.api.models.exceptions.TimeoutException}, and the call itself fails with a {@link
     * glide.api.models.exceptions.TimeoutException} if it has not finished by the request timeout
     * plus the same margin. The call also fails when the client has no connection to any target node.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @param sections A list of {@link InfoOptions.Section} values specifying which sections of
     *     information to retrieve. When the list is empty, the {@link InfoOptions.Section#DEFAULT}
     *     option is assumed.
     * @return A <code>Map{@literal <String, Object>}</code> with each primary address as the key. The
     *     value is the node's reply as a <code>String</code>, or a {@link
     *     glide.api.models.exceptions.TimeoutException} if the node did not answer in time, or a
     *     {@link glide.api.models.exceptions.ConnectionException} if the client lost or has no
     *     connection to it, or a {@link glide.api.models.exceptions.RequestException} for any other
     *     failure. These three are sibling {@link glide.api.models.exceptions.GlideException}
     *     subclasses, so test an entry with <code>instanceof GlideException</code> or <code>
     *     !(value instanceof String)</code>: <code>instanceof RequestException</code> misses timeouts
     *     and connection errors.
     * @example
     *     <pre>{@code
     * ClusterValue<Object> payload = clusterClient.infoWithPartialResults(new Section[0]).get();
     * for (Map.Entry<String, Object> entry : payload.getMultiValue().entrySet()) {
     *     if (entry.getValue() instanceof GlideException) {
     *         System.out.println(entry.getKey() + " failed: " + entry.getValue());
     *     }
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object>> infoWithPartialResults(Section[] sections);

    /**
     * Gets information and statistics about the server, keeping the replies of the nodes that
     * answered when other nodes fail.<br>
     * Starting from server version 7, command supports multiple section arguments.<br>
     * With a route to several nodes, unlike {@link #info(Section[], Route)}, a node that fails does
     * not fail the call: its entry holds the error for that node instead of its reply, even when
     * every node fails. A single-node route behaves like {@link #info(Section[], Route)}: it returns
     * the node's reply, and a failure on that node fails the call.<br>
     * A node that has not answered by the request timeout minus a margin of a tenth of it, kept
     * between 2 ms and 100 ms (a quarter of it under 8 ms), holds a {@link
     * glide.api.models.exceptions.TimeoutException}, and the call itself fails with a {@link
     * glide.api.models.exceptions.TimeoutException} if it has not finished by the request timeout
     * plus the same margin. The call also fails when the client has no connection to any target node.
     *
     * @see <a href="https://valkey.io/commands/info/">valkey.io</a> for details.
     * @param sections A list of {@link InfoOptions.Section} values specifying which sections of
     *     information to retrieve. When the list is empty, the {@link InfoOptions.Section#DEFAULT}
     *     option is assumed.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>String</code> with the information for the sections requested when <code>
     *     route</code> is a single node. Otherwise a <code>Map{@literal <String, Object>}</code> with
     *     each address as the key. The value is the node's reply as a <code>String</code>, or a
     *     {@link glide.api.models.exceptions.TimeoutException} if the node did not answer in time, or
     *     a {@link glide.api.models.exceptions.ConnectionException} if the client lost or has no
     *     connection to it, or a {@link glide.api.models.exceptions.RequestException} for any other
     *     failure. These three are sibling {@link glide.api.models.exceptions.GlideException}
     *     subclasses, so test an entry with <code>instanceof GlideException</code> or <code>
     *     !(value instanceof String)</code>: <code>instanceof RequestException</code> misses timeouts
     *     and connection errors.
     * @example
     *     <pre>{@code
     * ClusterValue<Object> payload =
     *         clusterClient.infoWithPartialResults(new Section[] { Section.STATS }, ALL_NODES).get();
     * payload.getMultiValue().forEach((address, reply) -> System.out.println(address + ": " + reply));
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object>> infoWithPartialResults(Section[] sections, Route route);

    /**
     * Rewrites the configuration file with the current configuration.<br>
     * The command will be routed automatically to all nodes.
     *
     * @see <a href="https://valkey.io/commands/config-rewrite/">valkey.io</a> for details.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.configRewrite().get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> configRewrite();

    /**
     * Rewrites the configuration file with the current configuration.
     *
     * @see <a href="https://valkey.io/commands/config-rewrite/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.configRewrite(ALL_PRIMARIES).get();
     * // Expecting an "OK" for all primary nodes.
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> configRewrite(Route route);

    /**
     * Resets the statistics reported by the server using the <a
     * href="https://valkey.io/commands/info/">INFO</a> and <a
     * href="https://valkey.io/commands/latency-histogram/">LATENCY HISTOGRAM</a> commands.<br>
     * The command will be routed automatically to all nodes.
     *
     * @see <a href="https://valkey.io/commands/config-resetstat/">valkey.io</a> for details.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.configResetStat().get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> configResetStat();

    /**
     * Resets the statistics reported by the server using the <a
     * href="https://valkey.io/commands/info/">INFO</a> and <a
     * href="https://valkey.io/commands/latency-histogram/">LATENCY HISTOGRAM</a> commands.
     *
     * @see <a href="https://valkey.io/commands/config-resetstat/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.configResetStat(ALL_PRIMARIES).get();
     * // Expecting an "OK" for all primary nodes.
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> configResetStat(Route route);

    /**
     * Get the values of configuration parameters.<br>
     * Starting from server version 7, command supports multiple parameters.<br>
     * The command will be sent to a random node.
     *
     * @see <a href="https://valkey.io/commands/config-get/">valkey.io</a> for details.
     * @param parameters An <code>array</code> of configuration parameter names to retrieve values
     *     for.
     * @return A <code>map</code> of values corresponding to the configuration parameters.
     * @example
     *     <pre>{@code
     * Map<String, String> configParams = client.configGet(new String[] {"timeout" , "maxmemory"}).get();
     * assert configParams.get("timeout").equals("1000");
     * assert configParams.get("maxmemory").equals("1GB");
     * }</pre>
     */
    CompletableFuture<Map<String, String>> configGet(String[] parameters);

    /**
     * Get the values of configuration parameters.<br>
     * Starting from server version 7, command supports multiple parameters.
     *
     * @see <a href="https://valkey.io/commands/config-get/">valkey.io</a> for details.
     * @param parameters An <code>array</code> of configuration parameter names to retrieve values
     *     for.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>map</code> of values corresponding to the configuration parameters.<br>
     *     When specifying a route other than a single node, it returns a dictionary where each
     *     address is the key and its corresponding node response is the value.
     * @example
     *     <pre>{@code
     * Map<String, String> configParams = client.configGet("timeout", RANDOM).get().getSingleValue();
     * assert configParams.get("timeout").equals("1000");
     *
     * Map<String, Map<String, String>> configParamsPerNode = client.configGet("maxmemory", ALL_NODES).get().getMultiValue();
     * assert configParamsPerNode.get("node1.example.com:6379").get("maxmemory").equals("1GB");
     * assert configParamsPerNode.get("node2.example.com:6379").get("maxmemory").equals("2GB");
     * }</pre>
     */
    CompletableFuture<ClusterValue<Map<String, String>>> configGet(String[] parameters, Route route);

    /**
     * Sets configuration parameters to the specified values.<br>
     * Starting from server version 7, command supports multiple parameters.<br>
     * The command will be sent to all nodes.
     *
     * @see <a href="https://valkey.io/commands/config-set/">valkey.io</a> for details.
     * @param parameters A <code>map</code> consisting of configuration parameters and their
     *     respective values to set.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.configSet(Map.of("timeout", "1000", "maxmemory", "1GB")).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> configSet(Map<String, String> parameters);

    /**
     * Sets configuration parameters to the specified values.<br>
     * Starting from server version 7, command supports multiple parameters.
     *
     * @see <a href="https://valkey.io/commands/config-set/">valkey.io</a> for details.
     * @param parameters A <code>map</code> consisting of configuration parameters and their
     *     respective values to set.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.configSet(Map.of("timeout", "1000", "maxmemory", "1GB"), ALL_PRIMARIES).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> configSet(Map<String, String> parameters, Route route);

    /**
     * Returns the server time.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/time/">valkey.io</a> for details.
     * @return The current server time as a <code>String</code> array with two elements: A <code>
     *     UNIX TIME</code> and the amount of microseconds already elapsed in the current second. The
     *     returned array is in a <code>[UNIX TIME, Microseconds already elapsed]</code> format.
     * @example
     *     <pre>{@code
     * String[] serverTime = client.time().get();
     * System.out.println("Server time is: " + serverTime[0] + "." + serverTime[1]);
     * }</pre>
     */
    CompletableFuture<String[]> time();

    /**
     * Returns the server time.
     *
     * @see <a href="https://valkey.io/commands/time/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return The current server time as a <code>String</code> array with two elements: A <code>
     *     UNIX TIME</code> and the amount of microseconds already elapsed in the current second. The
     *     returned array is in a <code>[UNIX TIME, Microseconds already elapsed]</code> format.
     * @example
     *     <pre>{@code
     * // Command sent to a single random node via RANDOM route, expecting a SingleValue result.
     * String[] serverTime = client.time().get(RANDOM).getSingleValue();
     * System.out.println("Server time is: " + serverTime[0] + "." + serverTime[1]);
     *
     * // Command sent to all nodes via ALL_NODES route, expecting a MultiValue result.
     * Map<String, String[]> serverTimeForAllNodes = client.time(ALL_NODES).get().getMultiValue();
     * for(var serverTimePerNode : serverTimeForAllNodes.getMultiValue().entrySet()) {
     *     String node = serverTimePerNode.getKey();
     *     String serverTimePerNodeStr = serverTimePerNode.getValue()[0] + "." + serverTimePerNode.getValue()[1];
     *     System.out.println("Server time for node [" + node + "]: " + serverTimePerNodeStr);
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String[]>> time(Route route);

    /**
     * Returns <code>UNIX TIME</code> of the last DB save timestamp or startup timestamp if no save
     * was made since then.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/lastsave/">valkey.io</a> for details.
     * @return <code>UNIX TIME</code> of the last DB save executed with success.
     * @example
     *     <pre>{@code
     * Long timestamp = client.lastsave().get();
     * System.out.printf("Last DB save was done at %s%n", Instant.ofEpochSecond(timestamp));
     * }</pre>
     */
    CompletableFuture<Long> lastsave();

    /**
     * Returns <code>UNIX TIME</code> of the last DB save timestamp or startup timestamp if no save
     * was made since then.
     *
     * @see <a href="https://valkey.io/commands/lastsave/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>UNIX TIME</code> of the last DB save executed with success.
     * @example
     *     <pre>{@code
     * ClusterValue<Long> data = client.lastsave(ALL_NODES).get();
     * for (Map.Entry<String, Long> entry : data.getMultiValue().entrySet()) {
     *     System.out.printf("Last DB save on node %s was made at %s%n", entry.getKey(), Instant.ofEpochSecond(entry.getValue()));
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Long>> lastsave(Route route);

    /**
     * Synchronously saves the dataset to disk.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/save/">valkey.io</a> for details.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.save().get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> save();

    /**
     * Synchronously saves the dataset to disk.<br>
     * The command will be routed to the nodes defined by <code>route</code>.
     *
     * @see <a href="https://valkey.io/commands/save/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.save(ALL_PRIMARIES).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> save(@NonNull Route route);

    /**
     * Asynchronously saves the dataset to disk in the background.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/bgsave/">valkey.io</a> for details.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgsave().get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background saving");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgsave();

    /**
     * Asynchronously saves the dataset to disk in the background.<br>
     * The command will be routed to the nodes defined by <code>route</code>.
     *
     * @see <a href="https://valkey.io/commands/bgsave/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgsave(ALL_PRIMARIES).get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background saving");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgsave(@NonNull Route route);

    /**
     * Schedules a background save of the database.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/bgsave/">valkey.io</a> for details.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgsaveSchedule().get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background saving");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgsaveSchedule();

    /**
     * Schedules a background save of the database.<br>
     * The command will be routed to the nodes defined by <code>route</code>.
     *
     * @see <a href="https://valkey.io/commands/bgsave/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgsaveSchedule(ALL_PRIMARIES).get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background saving");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgsaveSchedule(@NonNull Route route);

    /**
     * Aborts all in-progress and scheduled background saves.<br>
     * The command will be routed to all primary nodes.
     *
     * @since Valkey 8.1.0
     * @see <a href="https://valkey.io/commands/bgsave/">valkey.io</a> for details.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgsaveCancel().get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background saving");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgsaveCancel();

    /**
     * Aborts all in-progress and scheduled background saves.<br>
     * The command will be routed to the nodes defined by <code>route</code>.
     *
     * @since Valkey 8.1.0
     * @see <a href="https://valkey.io/commands/bgsave/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgsaveCancel(ALL_PRIMARIES).get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background saving");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgsaveCancel(@NonNull Route route);

    /**
     * Initiates a background rewrite of the append-only file (AOF).<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/bgrewriteaof/">valkey.io</a> for details.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgrewriteaof().get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background append only file rewriting");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgrewriteaof();

    /**
     * Initiates a background rewrite of the append-only file (AOF).<br>
     * The command will be routed to the nodes defined by <code>route</code>.
     *
     * @see <a href="https://valkey.io/commands/bgrewriteaof/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A <code>ClusterValue&lt;String&gt;</code> containing status strings.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.bgrewriteaof(ALL_PRIMARIES).get();
     * for (String value : response.getMultiValue().values()) {
     *     assert value.contains("Background append only file rewriting");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> bgrewriteaof(@NonNull Route route);

    /**
     * Deletes all the keys of all the existing databases. This command never fails.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/flushall/">valkey.io</a> for details.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.flushall().get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushall();

    /**
     * Deletes all the keys of all the existing databases. This command never fails.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/flushall/">valkey.io</a> for details.
     * @param mode The flushing mode, could be either {@link FlushMode#SYNC} or {@link
     *     FlushMode#ASYNC}.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.flushall(ASYNC).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushall(FlushMode mode);

    /**
     * Deletes all the keys of all the existing databases. This command never fails.
     *
     * @see <a href="https://valkey.io/commands/flushall/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * Route route = new SlotKeyRoute("key", PRIMARY);
     * String response = client.flushall(route).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushall(Route route);

    /**
     * Deletes all the keys of all the existing databases. This command never fails.
     *
     * @see <a href="https://valkey.io/commands/flushall/">valkey.io</a> for details.
     * @param mode The flushing mode, could be either {@link FlushMode#SYNC} or {@link
     *     FlushMode#ASYNC}.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * Route route = new SlotKeyRoute("key", PRIMARY);
     * String response = client.flushall(SYNC, route).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushall(FlushMode mode, Route route);

    /**
     * Deletes all the keys of the currently selected database. This command never fails.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/flushdb/">valkey.io</a> for details.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.flushdb().get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushdb();

    /**
     * Deletes all the keys of the currently selected database. This command never fails.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/flushdb/">valkey.io</a> for details.
     * @param mode The flushing mode, could be either {@link FlushMode#SYNC} or {@link
     *     FlushMode#ASYNC}.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = client.flushdb(ASYNC).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushdb(FlushMode mode);

    /**
     * Deletes all the keys of the currently selected database. This command never fails.
     *
     * @see <a href="https://valkey.io/commands/flushdb/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * Route route = new SlotKeyRoute("key", PRIMARY);
     * String response = client.flushdb(route).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushdb(Route route);

    /**
     * Deletes all the keys of the currently selected database. This command never fails.
     *
     * @see <a href="https://valkey.io/commands/flushdb/">valkey.io</a> for details.
     * @param mode The flushing mode, could be either {@link FlushMode#SYNC} or {@link
     *     FlushMode#ASYNC}.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * Route route = new SlotKeyRoute("key", PRIMARY);
     * String response = client.flushdb(SYNC, route).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> flushdb(FlushMode mode, Route route);

    /**
     * Displays a piece of generative computer art and the Valkey version.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * String data = client.lolwut().get();
     * System.out.println(data);
     * assert data.contains("Redis ver. 7.2.3");
     * }</pre>
     */
    CompletableFuture<String> lolwut();

    /**
     * Displays a piece of generative computer art and the Valkey version.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param parameters Additional set of arguments in order to change the output:
     *     <ul>
     *       <li>On Valkey version <code>5</code>, those are length of the line, number of squares per
     *           row, and number of squares per column.
     *       <li>On Valkey version <code>6</code>, those are number of columns and number of lines.
     *       <li>On other versions parameters are ignored.
     *     </ul>
     *
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * String data = client.lolwut(new int[] { 40, 20 }).get();
     * System.out.println(data);
     * assert data.contains("Redis ver. 7.2.3");
     * }</pre>
     */
    CompletableFuture<String> lolwut(int[] parameters);

    /**
     * Displays a piece of generative computer art and the Valkey version.<br>
     * The command will be routed to a random node.
     *
     * @apiNote Versions 5 and 6 produce graphical things.
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param version Version of computer art to generate.
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * String data = client.lolwut(6).get();
     * System.out.println(data);
     * assert data.contains("Redis ver. 7.2.3");
     * }</pre>
     */
    CompletableFuture<String> lolwut(int version);

    /**
     * Displays a piece of generative computer art and the Valkey version.<br>
     * The command will be routed to a random node.
     *
     * @apiNote Versions 5 and 6 produce graphical things.
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param version Version of computer art to generate.
     * @param parameters Additional set of arguments in order to change the output:
     *     <ul>
     *       <li>For version <code>5</code>, those are length of the line, number of squares per row,
     *           and number of squares per column.
     *       <li>For version <code>6</code>, those are number of columns and number of lines.
     *     </ul>
     *
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * String data = client.lolwut(6, new int[] { 40, 20 }).get();
     * System.out.println(data);
     * assert data.contains("Redis ver. 7.2.3");
     * data = client.lolwut(5, new int[] { 30, 5, 5 }).get();
     * System.out.println(data);
     * assert data.contains("Redis ver. 7.2.3");
     *
     * }</pre>
     */
    CompletableFuture<String> lolwut(int version, int[] parameters);

    /**
     * Displays a piece of generative computer art and the Valkey version.
     *
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.lolwut(ALL_NODES).get();
     * for (String data : response.getMultiValue().values()) {
     *     System.out.println(data);
     *     assert data.contains("Redis ver. 7.2.3");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> lolwut(Route route);

    /**
     * Displays a piece of generative computer art and the Valkey version.
     *
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param parameters Additional set of arguments in order to change the output:
     *     <ul>
     *       <li>On Valkey version <code>5</code>, those are length of the line, number of squares per
     *           row, and number of squares per column.
     *       <li>On Valkey version <code>6</code>, those are number of columns and number of lines.
     *       <li>On other versions parameters are ignored.
     *     </ul>
     *
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * String data = client.lolwut(new int[] { 40, 20 }, ALL_NODES).get();
     * for (String data : response.getMultiValue().values()) {
     *     System.out.println(data);
     *     assert data.contains("Redis ver. 7.2.3");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> lolwut(int[] parameters, Route route);

    /**
     * Displays a piece of generative computer art and the Valkey version.
     *
     * @apiNote Versions 5 and 6 produce graphical things.
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param version Version of computer art to generate.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * ClusterValue<String> response = client.lolwut(6, ALL_NODES).get();
     * for (String data : response.getMultiValue().values()) {
     *     System.out.println(data);
     *     assert data.contains("Redis ver. 7.2.3");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> lolwut(int version, Route route);

    /**
     * Displays a piece of generative computer art and the Valkey version.
     *
     * @apiNote Versions 5 and 6 produce graphical things.
     * @see <a href="https://valkey.io/commands/lolwut/">valkey.io</a> for details.
     * @param version Version of computer art to generate.
     * @param parameters Additional set of arguments in order to change the output:
     *     <ul>
     *       <li>For version <code>5</code>, those are length of the line, number of squares per row,
     *           and number of squares per column.
     *       <li>For version <code>6</code>, those are number of columns and number of lines.
     *     </ul>
     *
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A piece of generative computer art along with the current Valkey version.
     * @example
     *     <pre>{@code
     * String data = client.lolwut(6, new int[] { 40, 20 }, ALL_NODES).get();
     * for (String data : response.getMultiValue().values()) {
     *     System.out.println(data);
     *     assert data.contains("Redis ver. 7.2.3");
     * }
     * data = client.lolwut(5, new int[] { 30, 5, 5 }, ALL_NODES).get();
     * for (String data : response.getMultiValue().values()) {
     *     System.out.println(data);
     *     assert data.contains("Redis ver. 7.2.3");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> lolwut(int version, int[] parameters, Route route);

    /**
     * Returns the number of keys in the database.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/dbsize/">valkey.io</a> for details.
     * @return The total number of keys across the primary nodes.
     * @example
     *     <pre>{@code
     * Long numKeys = client.dbsize().get();
     * System.out.printf("Number of keys across the primary nodes: %d%n", numKeys);
     * }</pre>
     */
    CompletableFuture<Long> dbsize();

    /**
     * Returns the number of keys in the database.
     *
     * @see <a href="https://valkey.io/commands/dbsize/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return The number of keys in the database.<br>
     *     If the query is routed to multiple nodes, returns the sum of the number of keys across all
     *     routed nodes.
     * @example
     *     <pre>{@code
     * Route route = new ByAddressRoute("localhost", 8000);
     * Long numKeys = client.dbsize(route).get();
     * System.out.printf("Number of keys for node at port 8000: %d%n", numKeys);
     * }</pre>
     */
    CompletableFuture<Long> dbsize(Route route);

    /**
     * Blocks the current client until all previous write commands are successfully transferred and
     * acknowledged by at least <code>numlocal</code> and <code>numreplicas</code> of replicas. If
     * <code>timeout</code> is reached, the command returns even if the specified number of replicas
     * were not yet reached.
     *
     * @since Valkey 7.2.0.
     * @apiNote <code>WAITAOF</code> cannot be used on replica instances. The <code>route</code>
     *     parameter is required in cluster mode to specify which primary node to check. Typically,
     *     you should route to the primary that handled the write operation you want to wait for.
     * @see <a href="https://valkey.io/commands/waitaof/">valkey.io</a> for details.
     * @param numlocal The number of local replicas to reach.
     * @param numreplicas The number of replicas to reach.
     * @param timeout The timeout value specified in milliseconds. A value of <code>0</code> will
     *     block indefinitely.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return An <code>array</code> of two <code>Long</code> values: the number of local replicas
     *     reached and the number of replicas reached.
     * @example
     *     <pre>{@code
     * String key = "{key}:test";
     * client.set(key, "value").get();
     * // Route to the primary node managing this key
     * Route route = new SlotKeyRoute(key, PRIMARY);
     * Long[] result = client.waitaof(1L, 1L, 1000L, route).get();
     * assert result[0] >= 1L; // At least 1 local replica reached
     * assert result[1] >= 1L; // At least 1 replica reached
     * }</pre>
     */
    CompletableFuture<Long[]> waitaof(long numlocal, long numreplicas, long timeout, Route route);

    /**
     * Returns a list of all ACL categories, or a list of commands within a category.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-cat/">valkey.io</a> for details.
     * @return An array of ACL categories or commands.
     * @example
     *     <pre>{@code
     * String[] categories = client.aclCat().get();
     * assert Arrays.asList(categories).contains("string");
     * }</pre>
     */
    CompletableFuture<String[]> aclCat();

    /**
     * Returns a list of commands within the specified ACL category.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-cat/">valkey.io</a> for details.
     * @param category The ACL category to list commands for.
     * @return An array of commands within the specified category.
     * @example
     *     <pre>{@code
     * String[] commands = client.aclCat("string").get();
     * assert Arrays.asList(commands).contains("get");
     * }</pre>
     */
    CompletableFuture<String[]> aclCat(String category);

    /**
     * Deletes all specified ACL users and terminates their connections.<br>
     * The command will be routed to all nodes.
     *
     * @see <a href="https://valkey.io/commands/acl-deluser/">valkey.io</a> for details.
     * @param usernames An array of usernames to delete.
     * @return The number of users deleted.
     * @example
     *     <pre>{@code
     * Long deletedCount = client.aclDelUser(new String[] {"user1", "user2"}).get();
     * assert deletedCount == 2L;
     * }</pre>
     */
    CompletableFuture<Long> aclDelUser(String[] usernames);

    /**
     * Simulates the execution of a command by a user without actually executing the command.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-dryrun/">valkey.io</a> for details.
     * @param username The username to simulate command execution for.
     * @param command The command to simulate.
     * @param args The command arguments.
     * @return <code>"OK"</code> if the user can execute the command, otherwise an error is returned.
     * @example
     *     <pre>{@code
     * String result = client.aclDryRun("user1", "get", new String[] {"key"}).get();
     * assert result.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> aclDryRun(String username, String command, String[] args);

    /**
     * Generates a random password for ACL users.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-genpass/">valkey.io</a> for details.
     * @return A randomly generated password string.
     * @example
     *     <pre>{@code
     * String password = client.aclGenPass().get();
     * assert password.length() == 64; // Default length
     * }</pre>
     */
    CompletableFuture<String> aclGenPass();

    /**
     * Generates a random password with the specified number of bits for ACL users.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-genpass/">valkey.io</a> for details.
     * @param bits The number of bits for the password (must be a multiple of 4, between 1 and 4096).
     * @return A randomly generated password string.
     * @example
     *     <pre>{@code
     * String password = client.aclGenPass(128).get();
     * assert password.length() == 32; // 128 bits = 32 hex characters
     * }</pre>
     */
    CompletableFuture<String> aclGenPass(int bits);

    /**
     * Returns all ACL rules for the specified user.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-getuser/">valkey.io</a> for details.
     * @param username The username to get ACL rules for.
     * @return An array or map describing the ACL rules for the user, or <code>null</code> if user
     *     doesn't exist.
     * @example
     *     <pre>{@code
     * Object userInfo = client.aclGetUser("default").get();
     * assert userInfo != null;
     * }</pre>
     */
    CompletableFuture<Object> aclGetUser(String username);

    /**
     * Returns a list of all ACL users and their rules in ACL configuration file format.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-list/">valkey.io</a> for details.
     * @return An array of ACL rules for all users.
     * @example
     *     <pre>{@code
     * String[] aclList = client.aclList().get();
     * assert aclList.length > 0;
     * }</pre>
     */
    CompletableFuture<String[]> aclList();

    /**
     * Reloads ACL rules from the configured ACL configuration file.<br>
     * The command will be routed to all nodes.
     *
     * @see <a href="https://valkey.io/commands/acl-load/">valkey.io</a> for details.
     * @return <code>"OK"</code> on success.
     * @example
     *     <pre>{@code
     * String result = client.aclLoad().get();
     * assert result.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> aclLoad();

    /**
     * Returns the ACL security events log.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-log/">valkey.io</a> for details.
     * @return An array of ACL security events.
     * @example
     *     <pre>{@code
     * Object[] log = client.aclLog().get();
     * System.out.printf("ACL log has %d entries%n", log.length);
     * }</pre>
     */
    CompletableFuture<Object[]> aclLog();

    /**
     * Returns the specified number of ACL security events from the log.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-log/">valkey.io</a> for details.
     * @param count The number of entries to return.
     * @return An array of ACL security events.
     * @example
     *     <pre>{@code
     * Object[] log = client.aclLog(10).get();
     * assert log.length <= 10;
     * }</pre>
     */
    CompletableFuture<Object[]> aclLog(int count);

    /**
     * Saves the current ACL rules to the configured ACL configuration file.<br>
     * The command will be routed to all nodes.
     *
     * @see <a href="https://valkey.io/commands/acl-save/">valkey.io</a> for details.
     * @return <code>"OK"</code> on success.
     * @example
     *     <pre>{@code
     * String result = client.aclSave().get();
     * assert result.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> aclSave();

    /**
     * Creates or modifies an ACL user and its rules.<br>
     * The command will be routed to all nodes.
     *
     * @see <a href="https://valkey.io/commands/acl-setuser/">valkey.io</a> for details.
     * @param username The username for the ACL user.
     * @param rules An array of ACL rules to apply to the user.
     * @return <code>"OK"</code> on success.
     * @example
     *     <pre>{@code
     * String result = client.aclSetUser("user1", new String[] {"on", "+get", "~*"}).get();
     * assert result.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> aclSetUser(String username, String[] rules);

    /**
     * Returns a list of all ACL usernames.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-users/">valkey.io</a> for details.
     * @return An array of ACL usernames.
     * @example
     *     <pre>{@code
     * String[] users = client.aclUsers().get();
     * assert Arrays.asList(users).contains("default");
     * }</pre>
     */
    CompletableFuture<String[]> aclUsers();

    /**
     * Returns the username of the current connection.<br>
     * The command will be routed to a random node.
     *
     * @see <a href="https://valkey.io/commands/acl-whoami/">valkey.io</a> for details.
     * @return The username of the current connection.
     * @example
     *     <pre>{@code
     * String username = client.aclWhoami().get();
     * assert username.equals("default");
     * }</pre>
     */
    CompletableFuture<String> aclWhoami();

    /**
     * Returns the latency spike time series for the specified event.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/latency-history/">valkey.io</a> for details.
     * @param event The name of the latency event (e.g., "command").
     * @return A cluster value containing array(s) of arrays representing latency spike entries, or an
     *     empty array if the event doesn't exist.
     * @example
     *     <pre>{@code
     * ClusterValue<Object[][]> history = clusterClient.latencyHistory("command").get();
     * for (Map.Entry<String, Object[][]> node : history.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + node.getKey() + "]: " + node.getValue().length + " entries");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object[][]>> latencyHistory(@NonNull String event);

    /**
     * Returns the latency spike time series for the specified event.
     *
     * @see <a href="https://valkey.io/commands/latency-history/">valkey.io</a> for details.
     * @param event The name of the latency event (e.g., "command").
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A cluster value containing array(s) of arrays representing latency spike entries, or an
     *     empty array if the event doesn't exist.
     * @example
     *     <pre>{@code
     * ClusterValue<Object[][]> history = clusterClient.latencyHistory("command", RANDOM).get();
     * for (Object[] entry : history.getSingleValue()) {
     *     System.out.println("Time: " + entry[0] + ", Latency: " + entry[1]);
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object[][]>> latencyHistory(
            @NonNull String event, @NonNull Route route);

    /**
     * Reports the latest latency events logged by the server.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/latency-latest/">valkey.io</a> for details.
     * @return A cluster value containing array(s) of arrays representing latency event info.
     * @example
     *     <pre>{@code
     * ClusterValue<Object[][]> latest = clusterClient.latencyLatest().get();
     * for (Map.Entry<String, Object[][]> node : latest.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + node.getKey() + "]: " + node.getValue().length + " events");
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object[][]>> latencyLatest();

    /**
     * Reports the latest latency events logged by the server.
     *
     * @see <a href="https://valkey.io/commands/latency-latest/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A cluster value containing array(s) of arrays representing latency event info.
     * @example
     *     <pre>{@code
     * ClusterValue<Object[][]> latest = clusterClient.latencyLatest(RANDOM).get();
     * for (Object[] info : latest.getSingleValue()) {
     *     System.out.println("Event: " + info[0] + ", Latest duration: " + info[2]);
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Object[][]>> latencyLatest(@NonNull Route route);

    /**
     * Resets the latency spike time series for all events.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/latency-reset/">valkey.io</a> for details.
     * @return The total number of event time series that were reset across all nodes.
     * @example
     *     <pre>{@code
     * Long count = clusterClient.latencyReset().get();
     * System.out.println("Reset " + count + " events across the cluster");
     * }</pre>
     */
    CompletableFuture<Long> latencyReset();

    /**
     * Resets the latency spike time series for the specified events.<br>
     * If {@code events} is empty, resets the latency spike time series for all events.<br>
     * The command will be routed to all primary nodes.
     *
     * @see <a href="https://valkey.io/commands/latency-reset/">valkey.io</a> for details.
     * @param events The event names to reset.
     * @return The total number of event time series that were reset across all nodes.
     * @example
     *     <pre>{@code
     * Long count = clusterClient.latencyReset(new String[] {"command"}).get();
     * System.out.println("Reset " + count + " events across the cluster");
     * }</pre>
     */
    CompletableFuture<Long> latencyReset(@NonNull String[] events);

    /**
     * Resets the latency spike time series for all events.
     *
     * @see <a href="https://valkey.io/commands/latency-reset/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return The total number of event time series that were reset.
     * @example
     *     <pre>{@code
     * Long count = clusterClient.latencyReset(ALL_PRIMARIES).get();
     * System.out.println("Reset " + count + " events");
     * }</pre>
     */
    CompletableFuture<Long> latencyReset(@NonNull Route route);

    /**
     * Resets the latency spike time series for the specified events.<br>
     * If {@code events} is empty, resets the latency spike time series for all events.
     *
     * @see <a href="https://valkey.io/commands/latency-reset/">valkey.io</a> for details.
     * @param events The event names to reset.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return The total number of event time series that were reset.
     * @example
     *     <pre>{@code
     * Long count = clusterClient.latencyReset(new String[] {"command"}, ALL_PRIMARIES).get();
     * System.out.println("Reset " + count + " events");
     * }</pre>
     */
    CompletableFuture<Long> latencyReset(@NonNull String[] events, @NonNull Route route);

    // TODO #6166: move shared signatures to ServerManagementBaseCommands

    /**
     * Returns a report about memory problems detected by the server.<br>
     * The command will be routed to all primary nodes by default.
     *
     * @see <a href="https://valkey.io/commands/memory-doctor/">valkey.io</a> for details.
     * @return A cluster value containing the memory diagnostic report(s).
     * @example
     *     <pre>{@code
     * ClusterValue<String> report = clusterClient.memoryDoctor().get();
     * for (Map.Entry<String, String> entry : report.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + entry.getKey() + "]: " + entry.getValue());
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> memoryDoctor();

    /**
     * Returns a report about memory problems detected by the server.
     *
     * @see <a href="https://valkey.io/commands/memory-doctor/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A cluster value containing the memory diagnostic report(s).
     * @example
     *     <pre>{@code
     * ClusterValue<String> report = clusterClient.memoryDoctor(RANDOM).get();
     * String singleReport = report.getSingleValue();
     * System.out.println("Memory report: " + singleReport);
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> memoryDoctor(@NonNull Route route);

    // TODO #6166: move shared signatures to ServerManagementBaseCommands

    /**
     * Returns the internal statistics of the memory allocator.<br>
     * The command will be routed to all primary nodes by default.
     *
     * @see <a href="https://valkey.io/commands/memory-malloc-stats/">valkey.io</a> for details.
     * @return A cluster value containing the memory allocator statistics.
     * @example
     *     <pre>{@code
     * ClusterValue<String> stats = clusterClient.memoryMallocStats().get();
     * for (Map.Entry<String, String> entry : stats.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + entry.getKey() + "]: " + entry.getValue());
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> memoryMallocStats();

    /**
     * Returns the internal statistics of the memory allocator.
     *
     * @see <a href="https://valkey.io/commands/memory-malloc-stats/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A cluster value containing the memory allocator statistics.
     * @example
     *     <pre>{@code
     * ClusterValue<String> stats = clusterClient.memoryMallocStats(RANDOM).get();
     * String singleStats = stats.getSingleValue();
     * System.out.println("Allocator stats: " + singleStats);
     * }</pre>
     */
    CompletableFuture<ClusterValue<String>> memoryMallocStats(@NonNull Route route);

    // TODO #6166: move shared signatures to ServerManagementBaseCommands

    /**
     * Asks the server to reclaim memory from the allocator back to the operating system.<br>
     * The command will be routed to all primary nodes by default.
     *
     * @see <a href="https://valkey.io/commands/memory-purge/">valkey.io</a> for details.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = clusterClient.memoryPurge().get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> memoryPurge();

    /**
     * Asks the server to reclaim memory from the allocator back to the operating system.
     *
     * @see <a href="https://valkey.io/commands/memory-purge/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return <code>"OK"</code> response on success.
     * @example
     *     <pre>{@code
     * String response = clusterClient.memoryPurge(ALL_PRIMARIES).get();
     * assert response.equals("OK");
     * }</pre>
     */
    CompletableFuture<String> memoryPurge(@NonNull Route route);

    // TODO #6166: move shared signatures to ServerManagementBaseCommands

    /**
     * Returns detailed memory consumption statistics of the server.<br>
     * The command will be routed to all primary nodes by default.
     *
     * @see <a href="https://valkey.io/commands/memory-stats/">valkey.io</a> for details.
     * @return A cluster value containing a map of memory statistics.
     * @example
     *     <pre>{@code
     * ClusterValue<Map<String, Object>> stats = clusterClient.memoryStats().get();
     * for (Map.Entry<String, Map<String, Object>> entry : stats.getMultiValue().entrySet()) {
     *     System.out.println("Node [" + entry.getKey() + "]: total.allocated=" + entry.getValue().get("total.allocated"));
     * }
     * }</pre>
     */
    CompletableFuture<ClusterValue<Map<String, Object>>> memoryStats();

    /**
     * Returns detailed memory consumption statistics of the server.
     *
     * @see <a href="https://valkey.io/commands/memory-stats/">valkey.io</a> for details.
     * @param route Specifies the routing configuration for the command. The client will route the
     *     command to the nodes defined by <code>route</code>.
     * @return A cluster value containing a map of memory statistics.
     * @example
     *     <pre>{@code
     * ClusterValue<Map<String, Object>> stats = clusterClient.memoryStats(RANDOM).get();
     * Map<String, Object> singleStats = stats.getSingleValue();
     * System.out.println("Total allocated: " + singleStats.get("total.allocated"));
     * }</pre>
     */
    CompletableFuture<ClusterValue<Map<String, Object>>> memoryStats(@NonNull Route route);
}
