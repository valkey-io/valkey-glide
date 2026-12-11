/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.modules;

import static glide.TestUtilities.commonClientConfig;
import static glide.TestUtilities.commonClusterClientConfig;
import static glide.api.BaseClient.OK;
import static glide.api.models.GlideString.gs;
import static glide.utils.ArrayTransformUtils.castArray;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Named.named;

import glide.TestConfiguration;
import glide.api.BaseClient;
import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import glide.api.commands.servermodules.FT;
import glide.api.models.ClusterValue;
import glide.api.models.GlideString;
import glide.api.models.commands.FT.FTAggregateOptions;
import glide.api.models.commands.FT.FTCreateOptions;
import glide.api.models.commands.FT.FTCreateOptions.DataType;
import glide.api.models.commands.FT.FTCreateOptions.DistanceMetric;
import glide.api.models.commands.FT.FTCreateOptions.FieldInfo;
import glide.api.models.commands.FT.FTCreateOptions.NumericField;
import glide.api.models.commands.FT.FTCreateOptions.TextField;
import glide.api.models.commands.FT.FTCreateOptions.VectorFieldFlat;
import glide.api.models.commands.FT.FTCreateOptions.VectorType;
import glide.api.models.commands.FT.FTHybridCombine;
import glide.api.models.commands.FT.FTHybridOptions;
import glide.api.models.commands.FT.FTHybridSearchArm;
import glide.api.models.commands.FT.FTHybridVsimArm;
import glide.api.models.commands.FT.FTHybridVsimFilter;
import glide.api.models.commands.FT.FTSearchOptions;
import glide.api.models.commands.FT.FTWithCursor;
import glide.api.models.commands.FT.HybridFilterPolicy;
import glide.api.models.commands.FlushMode;
import glide.api.models.configuration.ProtocolVersion;
import glide.api.models.configuration.ReadFrom;
import glide.api.models.configuration.RequestRoutingConfiguration.ByAddressRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SimpleMultiNodeRoute;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.ExecutionException;
import java.util.stream.Stream;
import lombok.SneakyThrows;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Named;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.Arguments;
import org.junit.jupiter.params.provider.MethodSource;

/**
 * Live tests for the valkey-search 1.3 stable surface: INKEYS, FLOAT16/BFLOAT16 vector types,
 * FT.CREATE FILTER/SCORE_FIELD, and count's LIMIT 0 0 serialization, plus scoring
 * (WITHSCORES/SCORER, ADDSCORES), cursors (WITHCURSOR/FT.CURSOR), FT.HYBRID and LoadField aliases.
 *
 * <p>Carries its own 1.3 capability probe (real command + a 1.3-only argument, classified by error
 * text, never a version string), unlike {@link VectorSearchTests}, which has none: that file's
 * tests all target the 1.2 surface and don't need to tell a pre-1.3 module apart from a missing
 * one. Mirrors the Node and Python references' probe.
 */
public class ValkeySearchLiveTests {

    private static final List<Arguments> clients = new ArrayList<>();
    private static final List<Arguments> resp2Clients = new ArrayList<>();
    private static final Map<BaseClient, Boolean> capabilityByClient = new HashMap<>();

    @BeforeAll
    @SneakyThrows
    public static void init() {
        GlideClusterClient clusterClient =
                GlideClusterClient.createClient(commonClusterClientConfig().requestTimeout(5000).build())
                        .get();
        clients.add(Arguments.of(named("cluster", clusterClient)));
        clusterClient.flushall(FlushMode.SYNC, SimpleMultiNodeRoute.ALL_PRIMARIES).get();
        boolean clusterCapable = probeInkeysSupport(clusterClient);
        capabilityByClient.put(clusterClient, clusterCapable);

        boolean standaloneCapable = false;
        if (!TestConfiguration.STANDALONE_HOSTS[0].isEmpty()) {
            GlideClient standaloneClient =
                    GlideClient.createClient(commonClientConfig().requestTimeout(5000).build()).get();
            clients.add(Arguments.of(named("standalone", standaloneClient)));
            standaloneClient.flushall(FlushMode.SYNC).get();
            standaloneCapable = probeInkeysSupport(standaloneClient);
            capabilityByClient.put(standaloneClient, standaloneCapable);
        }

        // RESP2 coverage: a representative subset of the wave-2 live tests (scoring, cursor,
        // FT.HYBRID) is parametrized over both protocols via getResp2Clients(); the rest of this
        // suite exercises RESP3/default only via getClients(), same as before this fixture was
        // added.
        GlideClusterClient resp2ClusterClient =
                GlideClusterClient.createClient(
                                commonClusterClientConfig()
                                        .requestTimeout(5000)
                                        .protocol(ProtocolVersion.RESP2)
                                        .build())
                        .get();
        resp2Clients.add(Arguments.of(named("cluster-resp2", resp2ClusterClient)));
        capabilityByClient.put(resp2ClusterClient, clusterCapable);
        if (!TestConfiguration.STANDALONE_HOSTS[0].isEmpty()) {
            GlideClient resp2StandaloneClient =
                    GlideClient.createClient(
                                    commonClientConfig().requestTimeout(5000).protocol(ProtocolVersion.RESP2).build())
                            .get();
            resp2Clients.add(Arguments.of(named("standalone-resp2", resp2StandaloneClient)));
            capabilityByClient.put(resp2StandaloneClient, standaloneCapable);
        }
    }

    @AfterAll
    @SneakyThrows
    @SuppressWarnings("unchecked")
    public static void teardown() {
        Throwable failure = null;
        for (Arguments args : clients) {
            BaseClient client = ((Named<BaseClient>) args.get()[0]).getPayload();
            try {
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client)
                            .flushall(FlushMode.SYNC, SimpleMultiNodeRoute.ALL_PRIMARIES)
                            .get();
                } else {
                    ((GlideClient) client).flushall(FlushMode.SYNC).get();
                }
            } catch (Throwable t) {
                failure = accumulate(failure, t);
            }
            try {
                client.close();
            } catch (Throwable t) {
                failure = accumulate(failure, t);
            }
        }
        for (Arguments args : resp2Clients) {
            BaseClient client = ((Named<BaseClient>) args.get()[0]).getPayload();
            try {
                client.close();
            } catch (Throwable t) {
                failure = accumulate(failure, t);
            }
        }
        if (failure != null) {
            throw failure;
        }
    }

    private static Throwable accumulate(Throwable first, Throwable next) {
        if (first == null) {
            return next;
        }
        first.addSuppressed(next);
        return first;
    }

    @AfterEach
    @SneakyThrows
    @SuppressWarnings("unchecked")
    public void cleanup() {
        for (Arguments args : clients) {
            BaseClient client = ((Named<BaseClient>) args.get()[0]).getPayload();
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client)
                        .flushall(FlushMode.SYNC, SimpleMultiNodeRoute.ALL_PRIMARIES)
                        .get();
            } else {
                ((GlideClient) client).flushall(FlushMode.SYNC).get();
            }
        }
    }

    /**
     * Skips the test unless the client's endpoint passed the INKEYS probe, i.e. runs valkey-search
     * 1.3 or later.
     */
    static void assumeInkeysSupported(BaseClient client) {
        Assumptions.assumeTrue(
                Boolean.TRUE.equals(capabilityByClient.get(client)),
                "search module present but pre-1.3 (INKEYS probe rejected it)");
    }

    static Stream<Arguments> getClients() {
        return clients.stream();
    }

    static Stream<Arguments> getResp2Clients() {
        return resp2Clients.stream();
    }

    /**
     * Classifies the INKEYS probe's error text (equivalent to Python's classify_inkeys_probe_error /
     * Node's classifyInkeysProbeError).
     */
    static boolean classifyInkeysProbeError(String msg) {
        return msg.contains("Unexpected") && msg.contains("INKEYS");
    }

    /**
     * Probes a connected client for valkey-search 1.3 capability using a real command plus a 1.3-only
     * argument (INKEYS, added in rc1 / PR #967), classified by error text rather than a version
     * string. Raises -- never returns a false "incapable" -- if the search module appears entirely
     * absent.
     */
    @SneakyThrows
    static boolean probeInkeysSupport(BaseClient client) {
        String probeIndex = "__glide_search_1_3_probe_" + UUID.randomUUID();
        try {
            customCommand(
                    client,
                    new GlideString[] {
                        gs("FT.CREATE"), gs(probeIndex), gs("SCHEMA"), gs("title"), gs("TEXT")
                    });
        } catch (ExecutionException e) {
            throw new RuntimeException(
                    "search 1.3 capability probe could not create a test index "
                            + "(is the search module loaded at all?): "
                            + e.getCause(),
                    e.getCause());
        }

        try {
            try {
                customCommand(
                        client,
                        new GlideString[] {gs("FT.SEARCH"), gs(probeIndex), gs("*"), gs("INKEYS"), gs("0")});
                return true;
            } catch (ExecutionException e) {
                String msg = e.getCause() == null ? e.getMessage() : e.getCause().getMessage();
                if (classifyInkeysProbeError(msg)) {
                    return false;
                }
                throw new RuntimeException(
                        "search 1.3 capability probe got an unexpected error: " + msg, e.getCause());
            }
        } finally {
            try {
                customCommand(client, new GlideString[] {gs("FT.DROPINDEX"), gs(probeIndex)});
            } catch (ExecutionException e) {
                // Retry once -- FT.CREATE and FT.DROPINDEX both use probeIndex as their own
                // first argument, so they always route to the same primary; a cluster-routing
                // mismatch is not a possible explanation for a retry also failing.
                customCommand(client, new GlideString[] {gs("FT.DROPINDEX"), gs(probeIndex)});
            }
        }
    }

    /**
     * Dispatches a raw custom command through whichever concrete client type was given, unwrapping a
     * cluster client's {@link ClusterValue}. A command routed to a single node (the default for most
     * commands, including FT.CREATE/FT.SEARCH/FT.INFO) comes back as a single value under {@link
     * ClusterValue#getSingleValue()}. A command with no explicit route that still only gets answered
     * by one node (such as CONFIG GET on this test harness's single-module-config cluster) also comes
     * back from that one node, but {@link ClusterValue} stores its map-shaped reply under {@link
     * ClusterValue#getMultiValue()} instead -- see the comment at the call site below for how that
     * was confirmed. There is no real per-node breakdown to pick a node out of here.
     */
    private static Object customCommand(BaseClient client, GlideString[] args)
            throws InterruptedException, ExecutionException {
        if (client instanceof GlideClusterClient) {
            ClusterValue<Object> value = ((GlideClusterClient) client).customCommand(args).get();
            // For an unrouted command like CONFIG GET, the single node that answers returns its own
            // map-shaped reply, and ClusterValue stores that single map under getMultiValue() rather
            // than getSingleValue() (confirmed empirically against a live cluster: hasMultiData() is
            // true with exactly one entry whose key is the config key itself, e.g.
            // "search.emulate-release", not a node address) -- so the multi-value map IS the reply's
            // own contents here, not a per-node breakdown.
            if (value.hasMultiData()) {
                return value.getMultiValue();
            }
            return value.getSingleValue();
        }
        return ((GlideClient) client).customCommand(args).get();
    }

    /**
     * Reads one field out of a reply that may be a flat {@code Object[]} (odd-index keys, even-index
     * values -- the shape FT.INFO's nested {@code index_definition} value comes back as on both RESP2
     * and RESP3, since glide-core's {@code FTInfoReturnType} converter does not recurse into that
     * specific key the way it does {@code fields}/{@code vector_params}) or an already-flattened
     * {@code Map}. Returns {@code null} if the field is absent or the reply shape isn't recognised.
     * Mirrors Node's {@code readMapField} / Go's equivalent helper.
     */
    @SuppressWarnings("unchecked")
    static Object readMapField(Object reply, String field) {
        if (reply instanceof Map) {
            for (Map.Entry<?, ?> entry : ((Map<?, ?>) reply).entrySet()) {
                if (field.equals(String.valueOf(entry.getKey()))) {
                    return entry.getValue();
                }
            }
            return null;
        }

        if (reply instanceof Object[]) {
            Object[] arr = (Object[]) reply;
            for (int i = 0; i + 1 < arr.length; i += 2) {
                if (field.equals(String.valueOf(arr[i]))) {
                    return arr[i + 1];
                }
            }
        }

        return null;
    }

    /**
     * {@code true} if {@code level} is strictly less than {@code minLevel}, both dotted X.Y.Z (an
     * optional {@code -rcN} suffix is stripped). Mirrors Node's {@code checkVersionLt}.
     */
    static boolean checkVersionLt(String level, String minLevel) {
        int[] a = parseDottedVersion(level);
        int[] b = parseDottedVersion(minLevel);
        int maxLen = Math.max(a.length, b.length);
        for (int i = 0; i < maxLen; i++) {
            int x = i < a.length ? a[i] : 0;
            int y = i < b.length ? b[i] : 0;
            if (x != y) {
                return x < y;
            }
        }
        return false;
    }

    private static int[] parseDottedVersion(String version) {
        String base = version.split("-", 2)[0];
        String[] parts = base.split("\\.");
        int[] result = new int[parts.length];
        for (int i = 0; i < parts.length; i++) {
            result[i] = Integer.parseInt(parts[i]);
        }
        return result;
    }

    /**
     * Reads the active {@code search.emulate-release} level from a connected, 1.3-capable client.
     * Fails loudly if the level can't be parsed -- a capable module with an unparseable level is a
     * harness bug, not something to silently skip past.
     */
    @SneakyThrows
    static String getEmulateReleaseLevel(BaseClient client) {
        Object reply =
                customCommand(
                        client, new GlideString[] {gs("CONFIG"), gs("GET"), gs("search.emulate-release")});
        Object level = readMapField(reply, "search.emulate-release");
        if (level == null) {
            throw new AssertionError(
                    "search.emulate-release could not be parsed from a 1.3-capable module's CONFIG GET"
                            + " reply");
        }
        return level.toString();
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_inkeys(BaseClient client) {
        assumeInkeysSupported(client);

        String tag = "{" + UUID.randomUUID() + "}";
        String prefix = tag + ":";
        String indexName = prefix + "inkeys_idx";
        FT.create(
                        client,
                        indexName,
                        new FieldInfo[] {new FieldInfo("title", new TextField())},
                        FTCreateOptions.builder()
                                .dataType(DataType.HASH)
                                .prefixes(new String[] {prefix})
                                .build())
                .get();

        try {
            String key1 = prefix + "1";
            String key2 = prefix + "2";
            String key3 = prefix + "3";
            for (String key : new String[] {key1, key2, key3}) {
                Map<String, String> fields = new HashMap<>();
                fields.put("title", "hello world");
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(key, fields).get();
                } else {
                    ((GlideClient) client).hset(key, fields).get();
                }
            }
            Thread.sleep(1000);

            // absent -> no restriction, all 3 match
            Object[] all = FT.search(client, indexName, "*", FTSearchOptions.builder().build()).get();
            assertEquals(3L, all[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> allMap = (Map<GlideString, Object>) all[1];
            assertEquals(new HashSet<>(Arrays.asList(gs(key1), gs(key2), gs(key3))), allMap.keySet());

            // empty array -> INKEYS 0, excludes every result
            Object[] none =
                    FT.search(
                                    client,
                                    indexName,
                                    "*",
                                    FTSearchOptions.builder().inKeys(new GlideString[0]).build())
                            .get();
            assertEquals(0L, none[0]);

            // a list -> restricts to just those keys
            Object[] some =
                    FT.search(
                                    client,
                                    indexName,
                                    "*",
                                    FTSearchOptions.builder().inKeys(new GlideString[] {gs(key1), gs(key2)}).build())
                            .get();
            assertEquals(2L, some[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> someMap = (Map<GlideString, Object>) some[1];
            assertEquals(new HashSet<>(Arrays.asList(gs(key1), gs(key2))), someMap.keySet());
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    /**
     * Not gated behind the 1.3 capability probe: a bare {@code COUNT} token is invalid FT.SEARCH
     * syntax on search 1.2.x too, so this must run against whatever module version CI's own image
     * actually has.
     */
    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_count_maps_to_limit_zero_zero(BaseClient client) {
        String tag = "{" + UUID.randomUUID() + "}";
        String prefix = tag + ":";
        String indexName = prefix + "count_idx";
        FT.create(
                        client,
                        indexName,
                        new FieldInfo[] {new FieldInfo("title", new TextField())},
                        FTCreateOptions.builder()
                                .dataType(DataType.HASH)
                                .prefixes(new String[] {prefix})
                                .build())
                .get();

        try {
            Map<String, String> fields = new HashMap<>();
            fields.put("title", "hello");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", fields).get();
                ((GlideClusterClient) client).hset(prefix + "2", fields).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", fields).get();
                ((GlideClient) client).hset(prefix + "2", fields).get();
            }
            Thread.sleep(1000);

            // A real field-filter query, not a bare "*" wildcard: valkey-search rejected a bare
            // "*" for non-vector queries before 1.3 (unrelated to this test's actual target, the
            // COUNT -> LIMIT 0 0 serialization), so using one here would make this test fail on
            // CI's pre-1.3 image for the wrong reason.
            Object[] result =
                    FT.search(client, indexName, "@title:hello", FTSearchOptions.builder().count().build())
                            .get();
            assertEquals(2L, result[0]);
            assertEquals(1, result.length);
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_wildcard(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-wildcard-" + UUID.randomUUID() + "}:";
        String indexName = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {
                                    new FieldInfo("title", new TextField()),
                                    new FieldInfo("price", new NumericField())
                                },
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, String> doc1 = new HashMap<>();
            doc1.put("title", "alpha");
            doc1.put("price", "10");
            Map<String, String> doc2 = new HashMap<>();
            doc2.put("title", "beta");
            doc2.put("price", "20");
            Map<String, String> doc3 = new HashMap<>();
            doc3.put("title", "gamma");
            doc3.put("price", "30");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", doc1).get();
                ((GlideClusterClient) client).hset(prefix + "2", doc2).get();
                ((GlideClusterClient) client).hset(prefix + "3", doc3).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", doc1).get();
                ((GlideClient) client).hset(prefix + "2", doc2).get();
                ((GlideClient) client).hset(prefix + "3", doc3).get();
            }
            Thread.sleep(1000);

            Object[] result = FT.search(client, indexName, "*", FTSearchOptions.builder().build()).get();
            assertEquals(3L, result[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> resultMap = (Map<GlideString, Object>) result[1];
            assertEquals(3, resultMap.size());
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_vector_range_yield_distance_as(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-vecrange-" + UUID.randomUUID() + "}:";
        String indexName = prefix + "index";
        FieldInfo vecField =
                new FieldInfo(
                        "vec", VectorFieldFlat.builder(DistanceMetric.L2, 2).type(VectorType.FLOAT32).build());
        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {vecField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            // a single point at the origin, so a VECTOR_RANGE query centered on the origin
            // computes a distance of exactly 0.0.
            Map<GlideString, GlideString> fields = new HashMap<>();
            fields.put(gs("vec"), gs(packVector(0.0f, 0.0f)));
            String key = prefix + "0";
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(gs(key), fields).get();
            } else {
                ((GlideClient) client).hset(gs(key), fields).get();
            }
            Thread.sleep(1000);

            byte[] queryBlob = packVector(0.0f, 0.0f);
            Map<GlideString, GlideString> params = new HashMap<>();
            params.put(gs("blob"), gs(queryBlob));
            params.put(gs("r"), gs("0"));
            Object[] result =
                    FT.search(
                                    client,
                                    indexName,
                                    "@vec:[VECTOR_RANGE $r $blob]=>{$yield_distance_as: dist}",
                                    FTSearchOptions.builder().params(params).addReturnField("dist").build())
                            .get();
            assertEquals(1L, result[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> resultMap = (Map<GlideString, Object>) result[1];
            assertTrue(resultMap.containsKey(gs(key)));
            @SuppressWarnings("unchecked")
            Map<GlideString, GlideString> matchedFields =
                    (Map<GlideString, GlideString>) resultMap.get(gs(key));
            assertEquals(0.0, Double.parseDouble(matchedFields.get(gs("dist")).toString()), 0.0001);
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_sortby_adjacent_limit_widens_retained_rows(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-sortby-limit-" + UUID.randomUUID() + "}:";
        String indexName = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {new FieldInfo("n", new NumericField(true))},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            for (int i = 1; i <= 20; i++) {
                Map<String, String> fields = new HashMap<>();
                fields.put("n", Integer.toString(i));
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(prefix + "d" + i, fields).get();
                } else {
                    ((GlideClient) client).hset(prefix + "d" + i, fields).get();
                }
            }
            Thread.sleep(1000);

            String level = getEmulateReleaseLevel(client);
            boolean legacy = checkVersionLt(level, "1.3.0");

            FTAggregateOptions.SortBy sortAsc =
                    new FTAggregateOptions.SortBy(
                            new FTAggregateOptions.SortBy.SortProperty[] {
                                new FTAggregateOptions.SortBy.SortProperty(
                                        "@n", FTAggregateOptions.SortBy.SortOrder.ASC)
                            });
            FTAggregateOptions.SortBy sortMax5 =
                    new FTAggregateOptions.SortBy(
                            new FTAggregateOptions.SortBy.SortProperty[] {
                                new FTAggregateOptions.SortBy.SortProperty(
                                        "@n", FTAggregateOptions.SortBy.SortOrder.ASC)
                            },
                            5);

            // SORTBY, no MAX, no LIMIT -> the SORTBY default of 10 rows.
            Map<GlideString, Object>[] resultNoLimit =
                    FT.aggregate(
                                    client, indexName, "*", FTAggregateOptions.builder().addClause(sortAsc).build())
                            .get();
            assertEquals(10, resultNoLimit.length);

            // SORTBY + LIMIT 0 15, adjacent -> the 1.3 fix raises the retained window to 15 rows;
            // below 1.3.0, the adjacent LIMIT does not widen SORTBY's own default-10 retention.
            Map<GlideString, Object>[] resultSortbyThenLimit =
                    FT.aggregate(
                                    client,
                                    indexName,
                                    "*",
                                    FTAggregateOptions.builder()
                                            .addClause(sortAsc)
                                            .addClause(new FTAggregateOptions.Limit(0, 15))
                                            .build())
                            .get();
            assertEquals(legacy ? 10 : 15, resultSortbyThenLimit.length);

            // SORTBY MAX 5 + LIMIT 0 12, adjacent -> the 1.3 fix lets LIMIT outrank MAX; below
            // 1.3.0, SORTBY's own MAX 5 still wins.
            Map<GlideString, Object>[] resultMaxThenLimit =
                    FT.aggregate(
                                    client,
                                    indexName,
                                    "*",
                                    FTAggregateOptions.builder()
                                            .addClause(sortMax5)
                                            .addClause(new FTAggregateOptions.Limit(0, 12))
                                            .build())
                            .get();
            assertEquals(legacy ? 5 : 12, resultMaxThenLimit.length);

            // LIMIT 0 15 THEN SORTBY -- either side of the pair counts as adjacent.
            Map<GlideString, Object>[] resultLimitThenSortby =
                    FT.aggregate(
                                    client,
                                    indexName,
                                    "*",
                                    FTAggregateOptions.builder()
                                            .addClause(new FTAggregateOptions.Limit(0, 15))
                                            .addClause(sortAsc)
                                            .build())
                            .get();
            assertEquals(legacy ? 10 : 15, resultLimitThenSortby.length);

            // SORTBY + GROUPBY + LIMIT 0 15 -- GROUPBY sits between SORTBY and LIMIT, so the
            // LIMIT is not adjacent and must NOT widen SORTBY's default-10 retention, on either
            // branch.
            Map<GlideString, Object>[] resultGroupByBetween =
                    FT.aggregate(
                                    client,
                                    indexName,
                                    "*",
                                    FTAggregateOptions.builder()
                                            .addClause(sortAsc)
                                            .addClause(
                                                    new FTAggregateOptions.GroupBy(
                                                            new String[] {"@n"}, new FTAggregateOptions.GroupBy.Reducer[0]))
                                            .addClause(new FTAggregateOptions.Limit(0, 15))
                                            .build())
                            .get();
            assertEquals(10, resultGroupByBetween.length);
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_create_float16_bfloat16_vector(BaseClient client) {
        assumeInkeysSupported(client);

        runFloat16Bfloat16KnnQuery(
                client,
                "{ft-float16-" + UUID.randomUUID() + "}:",
                VectorType.FLOAT16,
                ValkeySearchLiveTests::packFloat16);
        runFloat16Bfloat16KnnQuery(
                client,
                "{ft-bfloat16-" + UUID.randomUUID() + "}:",
                VectorType.BFLOAT16,
                ValkeySearchLiveTests::packBfloat16);
    }

    /** Packs a single IEEE 754 half-precision (FLOAT16) float, little-endian. */
    private static byte[] packFloat16(float value) {
        int bits = Float.floatToIntBits(value);
        int sign = (bits >>> 16) & 0x8000;
        int exponent = ((bits >>> 23) & 0xff) - 127 + 15;
        int mantissa = (bits >>> 13) & 0x3ff;
        int half = sign | (Math.max(0, Math.min(31, exponent)) << 10) | mantissa;
        return new byte[] {(byte) (half & 0xff), (byte) ((half >>> 8) & 0xff)};
    }

    /**
     * Packs a single BFLOAT16 float, little-endian: BFLOAT16 is simply the upper 16 bits of an IEEE
     * 754 single-precision (FLOAT32) float, so truncation (no rounding) is exact for the binary-power
     * test values this helper is used with.
     */
    private static byte[] packBfloat16(float value) {
        int bits = Float.floatToIntBits(value);
        int upper16 = bits >>> 16;
        return new byte[] {(byte) (upper16 & 0xff), (byte) ((upper16 >>> 8) & 0xff)};
    }

    /**
     * Creates a FLAT vector index of the given type, seeds 3 points at known L2 distances (0, 1, 4
     * from the origin), runs a real KNN query, and asserts the actual nearest neighbor is returned
     * with a 0.0 score -- not just that FT.CREATE/FT.DROPINDEX accept the type.
     */
    @SneakyThrows
    private static void runFloat16Bfloat16KnnQuery(
            BaseClient client,
            String prefix,
            VectorType vectorType,
            java.util.function.Function<Float, byte[]> encode) {
        String indexName = prefix + "index";
        FieldInfo vectorField =
                new FieldInfo(
                        "vec", VectorFieldFlat.builder(DistanceMetric.L2, 2).type(vectorType).build());
        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {vectorField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            float[][] points = {{0.0f, 0.0f}, {1.0f, 0.0f}, {2.0f, 0.0f}};
            for (int i = 0; i < points.length; i++) {
                byte[] packed = packTwoHalfWidthFloats(encode, points[i][0], points[i][1]);
                String key = prefix + i;
                Map<GlideString, GlideString> hashFields = new HashMap<>();
                hashFields.put(gs("vec"), gs(packed));
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(gs(key), hashFields).get();
                } else {
                    ((GlideClient) client).hset(gs(key), hashFields).get();
                }
            }
            Thread.sleep(1000);

            byte[] queryBlob = packTwoHalfWidthFloats(encode, 1.0f, 0.0f);
            String query = "*=>[KNN 1 @vec $blob]";
            Map<GlideString, GlideString> params = new HashMap<>();
            params.put(gs("blob"), gs(queryBlob));
            FTSearchOptions options =
                    FTSearchOptions.builder().params(params).addReturnField("__vec_score").build();
            Object[] result = FT.search(client, indexName, query, options).get();
            assertEquals(1L, result[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> resultMap = (Map<GlideString, Object>) result[1];
            GlideString matchedKey = gs(prefix + "1");
            assertTrue(resultMap.containsKey(matchedKey), "expected " + matchedKey + " in " + resultMap);
            @SuppressWarnings("unchecked")
            Map<GlideString, GlideString> matchedFields =
                    (Map<GlideString, GlideString>) resultMap.get(matchedKey);
            assertEquals(
                    0.0, Double.parseDouble(matchedFields.get(gs("__vec_score")).toString()), 0.0001);
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    /** Packs 2 half-width (FLOAT16/BFLOAT16) floats little-endian, using the given encoder. */
    private static byte[] packTwoHalfWidthFloats(
            java.util.function.Function<Float, byte[]> encode, float x, float y) {
        byte[] xBytes = encode.apply(x);
        byte[] yBytes = encode.apply(y);
        byte[] result = new byte[xBytes.length + yBytes.length];
        System.arraycopy(xBytes, 0, result, 0, xBytes.length);
        System.arraycopy(yBytes, 0, result, xBytes.length, yBytes.length);
        return result;
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_create_filter_rejects_empty(BaseClient client) {
        try {
            FTCreateOptions.builder().dataType(DataType.HASH).filter("").build().toArgs();
            throw new AssertionError("expected IllegalArgumentException");
        } catch (IllegalArgumentException e) {
            assertTrue(e.getMessage().contains("filter cannot be empty"));
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_create_filter_score_field(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{" + UUID.randomUUID() + "}:";
        String indexName = prefix + "parity_idx";
        FieldInfo titleField = new FieldInfo("title", new TextField(false, null, false, false, true));
        FieldInfo boostField = new FieldInfo("boost", new NumericField());
        FieldInfo ageField = new FieldInfo("age", new NumericField());

        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {titleField, boostField, ageField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .filter("@age > 18")
                                        .scoreField("boost")
                                        .build())
                        .get());

        try {
            Map<String, String> adultFields = new HashMap<>();
            adultFields.put("title", "hello");
            adultFields.put("boost", "5");
            adultFields.put("age", "25");
            Map<String, String> minorFields = new HashMap<>();
            minorFields.put("title", "hello");
            minorFields.put("boost", "5");
            minorFields.put("age", "10");
            String adultKey = prefix + "adult";
            String minorKey = prefix + "minor";
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(adultKey, adultFields).get();
                ((GlideClusterClient) client).hset(minorKey, minorFields).get();
            } else {
                ((GlideClient) client).hset(adultKey, adultFields).get();
                ((GlideClient) client).hset(minorKey, minorFields).get();
            }
            Thread.sleep(1000);

            // FILTER excludes "minor" (age 10) from the index even though its key matches the
            // PREFIX; only "adult" (age 25) is indexed and returned.
            Object[] searchResult =
                    FT.search(client, indexName, "*", FTSearchOptions.builder().nocontent().build()).get();
            assertEquals(1L, searchResult[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> searchResultMap = (Map<GlideString, Object>) searchResult[1];
            assertEquals(java.util.Collections.singleton(gs(adultKey)), searchResultMap.keySet());

            Map<String, Object> info = FT.info(client, indexName).get();
            assertEquals(indexName, info.get("index_name").toString());

            Object indexDefinition = info.get("index_definition");
            Object scoreField = readMapField(indexDefinition, "score_field");

            String level = getEmulateReleaseLevel(client);
            if (!checkVersionLt(level, "1.3.0")) {
                assertEquals("boost", String.valueOf(scoreField));
            } else {
                assertEquals(null, scoreField);
            }
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_create_score_field_affects_ranking(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-score-field-" + UUID.randomUUID() + "}:";
        String indexName = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {new FieldInfo("title", new TextField())},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .scoreField("boost")
                                        .build())
                        .get());
        try {
            String lowKey = prefix + "low";
            String highKey = prefix + "high";
            Map<String, String> lowFields = new HashMap<>();
            lowFields.put("title", "hello world");
            lowFields.put("boost", "1.0");
            Map<String, String> highFields = new HashMap<>();
            highFields.put("title", "hello world");
            highFields.put("boost", "100.0");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(lowKey, lowFields).get();
                ((GlideClusterClient) client).hset(highKey, highFields).get();
            } else {
                ((GlideClient) client).hset(lowKey, lowFields).get();
                ((GlideClient) client).hset(highKey, highFields).get();
            }
            Thread.sleep(1000);

            Object[] result =
                    FT.search(client, indexName, "hello", FTSearchOptions.builder().withScores().build())
                            .get();
            assertEquals(2L, result[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> resultMap = (Map<GlideString, Object>) result[1];
            // the result map preserves the server's own ranking order; the high-boost document
            // must rank first.
            List<GlideString> keysInOrder = new ArrayList<>(resultMap.keySet());
            assertEquals(gs(highKey), keysInOrder.get(0));

            double highScore = Double.parseDouble(((Object[]) resultMap.get(gs(highKey)))[0].toString());
            double lowScore = Double.parseDouble(((Object[]) resultMap.get(gs(lowKey)))[0].toString());
            assertTrue(
                    highScore > lowScore,
                    "the high-boost document must score strictly higher: high="
                            + highScore
                            + " low="
                            + lowScore);
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_reducers(BaseClient client) {
        assumeInkeysSupported(client);

        String tag = "{" + UUID.randomUUID() + "}";
        String prefix = tag + ":";
        String indexName = prefix + "reducers_idx";
        FieldInfo categoryField = new FieldInfo("category", new TextField());
        FieldInfo priceField = new FieldInfo("price", new NumericField());

        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {categoryField, priceField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());

        try {
            Map<String, String> row1 = new HashMap<>();
            row1.put("category", "a");
            row1.put("price", "10");
            Map<String, String> row2 = new HashMap<>();
            row2.put("category", "a");
            row2.put("price", "30");
            Map<String, String> row3 = new HashMap<>();
            row3.put("category", "a");
            row3.put("price", "10");

            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", row1).get();
                ((GlideClusterClient) client).hset(prefix + "2", row2).get();
                ((GlideClusterClient) client).hset(prefix + "3", row3).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", row1).get();
                ((GlideClient) client).hset(prefix + "2", row2).get();
                ((GlideClient) client).hset(prefix + "3", row3).get();
            }
            Thread.sleep(1000);

            FTAggregateOptions.GroupBy.Reducer toList =
                    FTAggregateOptions.GroupBy.Reducer.toList("@price", "prices");
            FTAggregateOptions.GroupBy.Reducer firstValue =
                    FTAggregateOptions.GroupBy.Reducer.firstValue(
                            "@price", "@price", FTAggregateOptions.SortBy.SortOrder.DESC, "max_price");
            FTAggregateOptions.GroupBy.Reducer randomSample =
                    FTAggregateOptions.GroupBy.Reducer.randomSample("@price", 2, "sample");

            FTAggregateOptions options =
                    FTAggregateOptions.builder()
                            .addClause(
                                    new FTAggregateOptions.GroupBy(
                                            new String[] {"@category"},
                                            new FTAggregateOptions.GroupBy.Reducer[] {toList, firstValue, randomSample}))
                            .build();

            Map<GlideString, Object>[] result = FT.aggregate(client, indexName, "*", options).get();
            assertEquals(1, result.length);
            Map<GlideString, Object> row = result[0];

            Object[] prices = (Object[]) row.get(gs("prices"));
            List<String> priceStrings = new ArrayList<>();
            for (Object price : prices) {
                priceStrings.add(price.toString());
            }
            priceStrings.sort(null);
            assertEquals(Arrays.asList("10", "30"), priceStrings);

            assertEquals("30", row.get(gs("max_price")).toString());

            // RANDOM_SAMPLE with size (2) < group count (3): returns at most `size` sampled
            // "price" values, exactly 2 here (a server that ignored `size` entirely would still
            // pass an unbounded check), and every sampled value must be a genuine member of the
            // group's population ("10" or "30"), not an invented value.
            Object[] cappedSample = (Object[]) row.get(gs("sample"));
            assertEquals(2, cappedSample.length);
            Set<String> possiblePrices = new HashSet<>(Arrays.asList("10", "30"));
            for (Object sampledPrice : cappedSample) {
                assertTrue(
                        possiblePrices.contains(sampledPrice.toString()),
                        "sampled value " + sampledPrice + " is not a member of the group's population");
            }

            // RANDOM_SAMPLE with size (10) >= group count (3): every raw value is included (not
            // deduped, unlike TOLIST), so the sample length equals the group's full record count.
            FTAggregateOptions.GroupBy.Reducer randomSampleUnbounded =
                    FTAggregateOptions.GroupBy.Reducer.randomSample("@price", 10, "sample");
            FTAggregateOptions unboundedOptions =
                    FTAggregateOptions.builder()
                            .addClause(
                                    new FTAggregateOptions.GroupBy(
                                            new String[] {"@category"},
                                            new FTAggregateOptions.GroupBy.Reducer[] {randomSampleUnbounded}))
                            .build();
            Map<GlideString, Object>[] unboundedResult =
                    FT.aggregate(client, indexName, "*", unboundedOptions).get();
            assertEquals(1, unboundedResult.length);
            Object[] unboundedSample = (Object[]) unboundedResult[0].get(gs("sample"));
            assertEquals(3, unboundedSample.length);
        } finally {
            FT.dropindex(client, indexName).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_count_distinctish_and_quantile_reducers(BaseClient client) {
        assumeInkeysSupported(client);

        String tag = "{" + UUID.randomUUID() + "}";
        String prefix = tag + ":";
        String indexName = prefix + "distinctish_quantile_idx";
        FieldInfo categoryField = new FieldInfo("category", new TextField());
        FieldInfo priceField = new FieldInfo("price", new NumericField());

        assertEquals(
                OK,
                FT.create(
                                client,
                                indexName,
                                new FieldInfo[] {categoryField, priceField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());

        try {
            String[] prices = {"10", "20", "30", "40", "50", "50"};
            for (int i = 0; i < prices.length; i++) {
                Map<String, String> row = new HashMap<>();
                row.put("category", "a");
                row.put("price", prices[i]);
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(prefix + i, row).get();
                } else {
                    ((GlideClient) client).hset(prefix + i, row).get();
                }
            }
            Thread.sleep(1000);

            FTAggregateOptions options =
                    FTAggregateOptions.builder()
                            .addClause(
                                    new FTAggregateOptions.GroupBy(
                                            new String[] {"@category"},
                                            new FTAggregateOptions.GroupBy.Reducer[] {
                                                FTAggregateOptions.GroupBy.Reducer.countDistinctish("@price", "approx"),
                                                FTAggregateOptions.GroupBy.Reducer.quantile("@price", 0.0, "q_min"),
                                                FTAggregateOptions.GroupBy.Reducer.quantile("@price", 0.5, "q_mid"),
                                                FTAggregateOptions.GroupBy.Reducer.quantile("@price", 1.0, "q_max")
                                            }))
                            .build();

            Map<GlideString, Object>[] result;
            try {
                result = FT.aggregate(client, indexName, "*", options).get();
            } catch (ExecutionException e) {
                Assumptions.assumeFalse(
                        e.getMessage() != null
                                && e.getMessage().contains("reducer function `COUNT_DISTINCTISH` not found"),
                        "search module lacks the COUNT_DISTINCTISH reducer");
                throw e;
            }
            assertEquals(1, result.length);
            Map<GlideString, Object> row = result[0];
            assertEquals(5.0, Double.parseDouble(row.get(gs("approx")).toString()));
            assertEquals(10.0, Double.parseDouble(row.get(gs("q_min")).toString()));
            assertEquals(30.0, Double.parseDouble(row.get(gs("q_mid")).toString()));
            assertEquals(50.0, Double.parseDouble(row.get(gs("q_max")).toString()));

            FTAggregateOptions outOfRange =
                    FTAggregateOptions.builder()
                            .addClause(
                                    new FTAggregateOptions.GroupBy(
                                            new String[] {"@category"},
                                            new FTAggregateOptions.GroupBy.Reducer[] {
                                                new FTAggregateOptions.GroupBy.Reducer(
                                                        "QUANTILE", new String[] {"@price", "2"}, "bad")
                                            }))
                            .build();
            assertThrows(
                    ExecutionException.class, () -> FT.aggregate(client, indexName, "*", outOfRange).get());
        } finally {
            FT.dropindex(client, indexName).get();
            String[] keys = new String[6];
            for (int i = 0; i < keys.length; i++) {
                keys[i] = prefix + i;
            }
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).del(keys).get();
            } else {
                ((GlideClient) client).del(keys).get();
            }
        }
    }

    // ---- Helpers shared by the scoring/cursor/FT.HYBRID tests below ----

    private static final String HYBRID_DOC_TEXT_WINNER = "hybrid-text-winner";
    private static final String HYBRID_DOC_VECTOR_WINNER = "hybrid-vector-winner";
    private static final float[] HYBRID_QUERY_VECTOR = {1.0f, 1.0f};
    private static final String HYBRID_SEARCH_QUERY = "hello";
    private static final String HYBRID_SEARCH_ALIAS = "ss";
    private static final String HYBRID_VSIM_ALIAS = "vs";

    /** Packs 2 floats little-endian, mirroring Python's {@code struct.pack("2f", x, y)}. */
    private static byte[] packVector(float x, float y) {
        ByteBuffer buf = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN);
        buf.putFloat(x);
        buf.putFloat(y);
        return buf.array();
    }

    /**
     * Creates an index with a TEXT field ("title") and a 2-dimensional FLAT FLOAT32 VECTOR field
     * ("vec"), seeds the HYBRID_DOC_TEXT_WINNER/HYBRID_DOC_VECTOR_WINNER fixture (mirroring Python's
     * HYBRID_DOCS), and waits for both documents to be indexed. Returns the index name.
     */
    @SneakyThrows
    private static String createHybridIndex(BaseClient client, String prefix) {
        String index = prefix + "index";
        FieldInfo vecField =
                new FieldInfo(
                        "vec", VectorFieldFlat.builder(DistanceMetric.L2, 2).type(VectorType.FLOAT32).build());
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("title", new TextField()), vecField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, Object> textWinnerFields = new HashMap<>();
            textWinnerFields.put("title", "hello hello hello world");
            Map<String, Object> vectorWinnerFields = new HashMap<>();
            vectorWinnerFields.put("title", "goodbye");
            Map<String, byte[]> vectors = new HashMap<>();
            vectors.put(HYBRID_DOC_TEXT_WINNER, packVector(100.0f, 100.0f));
            vectors.put(HYBRID_DOC_VECTOR_WINNER, packVector(1.0f, 1.0f));
            for (String docName : new String[] {HYBRID_DOC_TEXT_WINNER, HYBRID_DOC_VECTOR_WINNER}) {
                Map<String, Object> rawFields =
                        docName.equals(HYBRID_DOC_TEXT_WINNER) ? textWinnerFields : vectorWinnerFields;
                Map<GlideString, GlideString> hashFields = new HashMap<>();
                hashFields.put(gs("title"), gs((String) rawFields.get("title")));
                hashFields.put(gs("vec"), gs(vectors.get(docName)));
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(gs(prefix + docName), hashFields).get();
                } else {
                    ((GlideClient) client).hset(gs(prefix + docName), hashFields).get();
                }
            }
            Thread.sleep(1000);
        } catch (Throwable seedFailure) {
            try {
                FT.dropindex(client, index).get();
            } catch (Throwable cleanupFailure) {
                seedFailure.addSuppressed(cleanupFailure);
            }
            throw seedFailure;
        }
        return index;
    }

    // ---- Scoring: WITHSCORES/SCORER on FT.SEARCH ----

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_with_scores_and_scorer(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-with-scores-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("title", new TextField())},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, String> doc1 = new HashMap<>();
            doc1.put("title", "hello hello hello world");
            Map<String, String> doc2 = new HashMap<>();
            doc2.put("title", "hello there");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", doc1).get();
                ((GlideClusterClient) client).hset(prefix + "2", doc2).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", doc1).get();
                ((GlideClient) client).hset(prefix + "2", doc2).get();
            }
            Thread.sleep(1000);

            Object[] result =
                    FT.search(
                                    client,
                                    index,
                                    "hello",
                                    FTSearchOptions.builder().withScores().scorer("BM25STD").build())
                            .get();
            assertEquals(2L, result[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> resultMap = (Map<GlideString, Object>) result[1];
            assertEquals(2, resultMap.size());
            Map<String, Double> scoresByKey = new HashMap<>();
            for (Map.Entry<GlideString, Object> entry : resultMap.entrySet()) {
                Object[] scoreAndFields = (Object[]) entry.getValue();
                assertEquals(2, scoreAndFields.length);
                double score = Double.parseDouble(scoreAndFields[0].toString());
                assertTrue(score > 0);
                scoresByKey.put(entry.getKey().toString(), score);
                @SuppressWarnings("unchecked")
                Map<GlideString, GlideString> fields = (Map<GlideString, GlideString>) scoreAndFields[1];
                assertTrue(fields.containsKey(gs("title")));
            }
            assertTrue(
                    scoresByKey.get(prefix + "1") > scoresByKey.get(prefix + "2"),
                    "the document repeating the search term should score strictly higher under BM25STD: "
                            + scoresByKey);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getResp2Clients")
    public void ft_search_with_scores_and_scorer_resp2(BaseClient client) {
        // RESP2 coverage for scoring: the same WITHSCORES+SCORER shape as
        // ft_search_with_scores_and_scorer, run over a RESP2 client to confirm glide-core's
        // conversion of this reply shape is unaffected by protocol version.
        ft_search_with_scores_and_scorer(client);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_with_scores_and_withsortkeys_combined_shape(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-scores-sortkeys-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {
                                    new FieldInfo("title", new TextField(true, null, false, false, false)),
                                    new FieldInfo("price", new NumericField(true))
                                },
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, String> doc1 = new HashMap<>();
            doc1.put("title", "hello");
            doc1.put("price", "10");
            Map<String, String> doc2 = new HashMap<>();
            doc2.put("title", "world");
            doc2.put("price", "20");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", doc1).get();
                ((GlideClusterClient) client).hset(prefix + "2", doc2).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", doc1).get();
                ((GlideClient) client).hset(prefix + "2", doc2).get();
            }
            Thread.sleep(1000);

            Object[] result =
                    FT.search(
                                    client,
                                    index,
                                    "*",
                                    FTSearchOptions.builder()
                                            .withScores()
                                            .sortBy("price", FTSearchOptions.SortOrder.ASC)
                                            .withSortKeys()
                                            .build())
                            .get();
            assertEquals(2L, result[0]);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> resultMap = (Map<GlideString, Object>) result[1];
            assertEquals(2, resultMap.size());
            for (Object docValue : resultMap.values()) {
                Object[] triple = (Object[]) docValue;
                assertEquals(3, triple.length);
                double score = Double.parseDouble(triple[0].toString());
                assertTrue(score >= 0);
                assertNotEquals(null, triple[1]);
                @SuppressWarnings("unchecked")
                Map<GlideString, GlideString> fields = (Map<GlideString, GlideString>) triple[2];
                assertTrue(fields.containsKey(gs("title")));
            }
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_search_scorer_tfidf_rejected(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-scorer-tfidf-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("title", new TextField())},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, String> doc = new HashMap<>();
            doc.put("title", "hello world");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", doc).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", doc).get();
            }
            Thread.sleep(1000);

            ExecutionException e =
                    assertThrows(
                            ExecutionException.class,
                            () ->
                                    FT.search(
                                                    client,
                                                    index,
                                                    "hello",
                                                    FTSearchOptions.builder().withScores().scorer("TFIDF").build())
                                            .get());
            assertTrue(e.getCause().getMessage().contains("SCORER"));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    // ---- Scoring: ADDSCORES/SCORER on FT.AGGREGATE ----

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_add_scores_sortable_by_score(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-add-scores-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("title", new TextField())},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, String> doc1 = new HashMap<>();
            doc1.put("title", "hello world");
            Map<String, String> doc2 = new HashMap<>();
            doc2.put("title", "hello there friend");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", doc1).get();
                ((GlideClusterClient) client).hset(prefix + "2", doc2).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", doc1).get();
                ((GlideClient) client).hset(prefix + "2", doc2).get();
            }
            Thread.sleep(1000);

            Map<GlideString, Object>[] result =
                    FT.aggregate(
                                    client,
                                    index,
                                    "hello",
                                    FTAggregateOptions.builder()
                                            .addScores()
                                            .loadFields(new String[] {"title"})
                                            .addClause(
                                                    new FTAggregateOptions.SortBy(
                                                            new FTAggregateOptions.SortBy.SortProperty[] {
                                                                new FTAggregateOptions.SortBy.SortProperty(
                                                                        "@__score", FTAggregateOptions.SortBy.SortOrder.DESC)
                                                            }))
                                            .build())
                            .get();
            assertEquals(2, result.length);
            List<Double> scores = new ArrayList<>();
            for (Map<GlideString, Object> row : result) {
                assertTrue(row.containsKey(gs("__score")));
                double score = Double.parseDouble(row.get(gs("__score")).toString());
                assertTrue(score > 0);
                scores.add(score);
            }
            List<Double> sorted = new ArrayList<>(scores);
            sorted.sort((a, b) -> Double.compare(b, a));
            assertEquals(sorted, scores);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_load_as(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-load-as-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {
                                    new FieldInfo("title", new TextField()),
                                    new FieldInfo("price", new NumericField())
                                },
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            Map<String, String> doc = new HashMap<>();
            doc.put("title", "widget");
            doc.put("price", "9");
            if (client instanceof GlideClusterClient) {
                ((GlideClusterClient) client).hset(prefix + "1", doc).get();
            } else {
                ((GlideClient) client).hset(prefix + "1", doc).get();
            }
            Thread.sleep(1000);

            FTAggregateOptions options =
                    FTAggregateOptions.builder()
                            .loadFields(new String[] {"title"})
                            .loadFields(
                                    new FTAggregateOptions.LoadField[] {
                                        new FTAggregateOptions.LoadField("price", "cost")
                                    })
                            .build();

            String level = getEmulateReleaseLevel(client);
            if (checkVersionLt(level, "1.3.0")) {
                ExecutionException e =
                        assertThrows(
                                ExecutionException.class, () -> FT.aggregate(client, index, "*", options).get());
                assertTrue(e.getCause().getMessage().contains("Index: field `AS` does not exist"));
            } else {
                Map<GlideString, Object>[] result = FT.aggregate(client, index, "*", options).get();
                assertEquals(1, result.length);
                assertEquals(gs("widget"), result[0].get(gs("title")));
                assertEquals(gs("9"), result[0].get(gs("cost")));
                assertTrue(!result[0].containsKey(gs("price")));
            }
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    // ---- Cursors: FT.AGGREGATE WITHCURSOR, FT.CURSOR READ/DEL, typed API ----

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_typed_cursor_paged_to_exhaustion(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-typed-cursor-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("n", new NumericField(true))},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            for (int i = 1; i <= 20; i++) {
                Map<String, String> fields = new HashMap<>();
                fields.put("n", Integer.toString(i));
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(prefix + "d" + i, fields).get();
                } else {
                    ((GlideClient) client).hset(prefix + "d" + i, fields).get();
                }
            }
            Thread.sleep(1000);

            int totalRows = 0;
            Set<Integer> seenNValues = new HashSet<>();
            Object[] page =
                    FT.aggregateWithCursor(
                                    client,
                                    index,
                                    "*",
                                    FTAggregateOptions.builder()
                                            .loadFields(new String[] {"n"})
                                            .withCursor(new FTWithCursor(5))
                                            .build())
                            .get();
            Map<GlideString, Object>[] rows = (Map<GlideString, Object>[]) page[0];
            long cursorId = (long) page[1];
            assertTrue(rows.length < 20, "first page already held every row");
            assertNotEquals(0L, cursorId, "first page did not open a cursor");
            totalRows += rows.length;
            for (Map<GlideString, Object> row : rows) {
                seenNValues.add(Integer.parseInt(row.get(gs("n")).toString()));
            }
            int pagesRead = 1;
            while (cursorId != 0) {
                Object[] nextPage = FT.cursorRead(client, index, cursorId).get();
                Map<GlideString, Object>[] nextRows = (Map<GlideString, Object>[]) nextPage[0];
                assertTrue(nextRows.length <= 5, "continuation page exceeded COUNT 5");
                totalRows += nextRows.length;
                for (Map<GlideString, Object> row : nextRows) {
                    seenNValues.add(Integer.parseInt(row.get(gs("n")).toString()));
                }
                cursorId = (long) nextPage[1];
                pagesRead++;
                assertTrue(pagesRead <= 10, "paging did not terminate as expected");
            }
            assertEquals(20, totalRows);
            Set<Integer> expected = new HashSet<>();
            for (int i = 1; i <= 20; i++) expected.add(i);
            assertEquals(expected, seenNValues);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getResp2Clients")
    public void ft_aggregate_typed_cursor_paged_to_exhaustion_resp2(BaseClient client) {
        // RESP2 coverage for cursors: the same WITHCURSOR paging shape as
        // ft_aggregate_typed_cursor_paged_to_exhaustion, run over a RESP2 client.
        ft_aggregate_typed_cursor_paged_to_exhaustion(client);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_aggregate_typed_cursor_del_and_errors(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-typed-cursor-del-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("n", new NumericField(true))},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            for (int i = 1; i <= 5; i++) {
                Map<String, String> fields = new HashMap<>();
                fields.put("n", Integer.toString(i));
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(prefix + "d" + i, fields).get();
                } else {
                    ((GlideClient) client).hset(prefix + "d" + i, fields).get();
                }
            }
            Thread.sleep(1000);

            Object[] page =
                    FT.aggregateWithCursor(
                                    client,
                                    index,
                                    "*",
                                    FTAggregateOptions.builder()
                                            .loadFields(new String[] {"n"})
                                            .withCursor(new FTWithCursor(1))
                                            .build())
                            .get();
            long openCursorId = (long) page[1];
            assertNotEquals(0L, openCursorId);

            assertEquals(OK, FT.cursorDel(client, index, openCursorId).get());

            ExecutionException e1 =
                    assertThrows(
                            ExecutionException.class, () -> FT.cursorRead(client, index, openCursorId).get());
            assertTrue(e1.getCause().getMessage().contains("Cursor"));

            ExecutionException e2 =
                    assertThrows(
                            ExecutionException.class, () -> FT.cursorRead(client, index, 999999999L).get());
            assertTrue(e2.getCause().getMessage().contains("Cursor"));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClustersOnly")
    public void ft_cursor_affinity_prefer_replica_client(BaseClient clusterClient) {
        assumeInkeysSupported(clusterClient);
        GlideClusterClient client = (GlideClusterClient) clusterClient;

        String prefix = "{ft-cursor-affinity-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("n", new NumericField(true))},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try (GlideClusterClient preferReplicaClient =
                GlideClusterClient.createClient(
                                commonClusterClientConfig()
                                        .requestTimeout(5000)
                                        .readFrom(ReadFrom.PREFER_REPLICA)
                                        .build())
                        .get()) {
            for (int i = 1; i <= 20; i++) {
                Map<String, String> fields = new HashMap<>();
                fields.put("n", Integer.toString(i));
                client.hset(prefix + "d" + i, fields).get();
            }
            Thread.sleep(1000);

            int totalRows = 0;
            Object[] page =
                    (Object[])
                            preferReplicaClient
                                    .customCommand(
                                            new GlideString[] {
                                                gs("FT.AGGREGATE"),
                                                gs(index),
                                                gs("*"),
                                                gs("LOAD"),
                                                gs("1"),
                                                gs("n"),
                                                gs("WITHCURSOR"),
                                                gs("COUNT"),
                                                gs("5")
                                            })
                                    .get()
                                    .getSingleValue();
            Map<GlideString, Object>[] rows = castArray((Object[]) page[0], Map.class);
            long cursorId = (long) page[1];
            totalRows += rows.length;
            Set<Integer> seenNValues = new HashSet<>();
            for (Map<GlideString, Object> row : rows) {
                seenNValues.add(Integer.parseInt(row.get(gs("n")).toString()));
            }
            int pagesRead = 1;
            while (cursorId != 0) {
                Object[] nextPage =
                        (Object[])
                                preferReplicaClient
                                        .customCommand(
                                                new GlideString[] {
                                                    gs("FT.CURSOR"), gs("READ"), gs(index), gs(Long.toString(cursorId))
                                                })
                                        .get()
                                        .getSingleValue();
                Map<GlideString, Object>[] nextRows = castArray((Object[]) nextPage[0], Map.class);
                totalRows += nextRows.length;
                for (Map<GlideString, Object> row : nextRows) {
                    seenNValues.add(Integer.parseInt(row.get(gs("n")).toString()));
                }
                cursorId = (long) nextPage[1];
                pagesRead++;
                assertTrue(pagesRead <= 10, "paging did not terminate as expected");
            }
            assertEquals(20, totalRows);
            Set<Integer> expected = new HashSet<>();
            for (int i = 1; i <= 20; i++) expected.add(i);
            assertEquals(expected, seenNValues);

            // Negative control: a read explicitly routed to a REPLICA of the index's OWN slot
            // fails, confirming the cursor really is node-local.
            List<Object> shardsReply =
                    Arrays.asList(
                            (Object[])
                                    preferReplicaClient
                                            .customCommand(new GlideString[] {gs("CLUSTER"), gs("SHARDS")})
                                            .get()
                                            .getSingleValue());
            long indexSlot =
                    (long)
                            preferReplicaClient
                                    .customCommand(new GlideString[] {gs("CLUSTER"), gs("KEYSLOT"), gs(index)})
                                    .get()
                                    .getSingleValue();
            List<String[]> replicaAddrs = new ArrayList<>();
            for (Object shardObj : shardsReply) {
                @SuppressWarnings("unchecked")
                Map<GlideString, Object> shardMap = (Map<GlideString, Object>) shardObj;
                Object[] slots = (Object[]) shardMap.get(gs("slots"));
                boolean ownsSlot = false;
                for (int i = 0; i + 1 < slots.length; i += 2) {
                    long lo = (long) slots[i];
                    long hi = (long) slots[i + 1];
                    if (lo <= indexSlot && indexSlot <= hi) ownsSlot = true;
                }
                if (!ownsSlot) continue;
                Object[] nodes = (Object[]) shardMap.get(gs("nodes"));
                for (Object nodeObj : nodes) {
                    @SuppressWarnings("unchecked")
                    Map<GlideString, Object> nodeMap = (Map<GlideString, Object>) nodeObj;
                    if (gs("replica").equals(nodeMap.get(gs("role")))) {
                        replicaAddrs.add(
                                new String[] {
                                    nodeMap.get(gs("ip")).toString(), nodeMap.get(gs("port")).toString()
                                });
                    }
                }
            }
            assertTrue(
                    replicaAddrs.size() >= 1, "test fixture bug: no replica found for index's own shard");

            Object[] anotherPage =
                    (Object[])
                            preferReplicaClient
                                    .customCommand(
                                            new GlideString[] {
                                                gs("FT.AGGREGATE"),
                                                gs(index),
                                                gs("*"),
                                                gs("LOAD"),
                                                gs("1"),
                                                gs("n"),
                                                gs("WITHCURSOR"),
                                                gs("COUNT"),
                                                gs("5")
                                            })
                                    .get()
                                    .getSingleValue();
            long anotherCursorId = (long) anotherPage[1];
            for (String[] addr : replicaAddrs) {
                ExecutionException e =
                        assertThrows(
                                ExecutionException.class,
                                () ->
                                        preferReplicaClient
                                                .customCommand(
                                                        new GlideString[] {
                                                            gs("FT.CURSOR"),
                                                            gs("READ"),
                                                            gs(index),
                                                            gs(Long.toString(anotherCursorId))
                                                        },
                                                        new ByAddressRoute(addr[0], Integer.parseInt(addr[1])))
                                                .get());
                assertTrue(e.getCause().getMessage().contains("Cursor"));
            }
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    static Stream<Arguments> getClustersOnly() {
        return clients.stream()
                .filter(
                        args -> {
                            @SuppressWarnings("unchecked")
                            BaseClient c = ((Named<BaseClient>) args.get()[0]).getPayload();
                            return c instanceof GlideClusterClient;
                        });
    }

    // ---- FT.HYBRID ----

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_basic_query(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-basic-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Object[] result =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm("hello"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build())
                            .get();
            assertEquals(2, result.length);
            Set<GlideString> keys = new HashSet<>();
            for (Object rowObj : result) {
                @SuppressWarnings("unchecked")
                Map<GlideString, Object> row = (Map<GlideString, Object>) rowObj;
                keys.add((GlideString) row.get(gs("__key")));
                assertTrue(row.containsKey(gs("__score")));
            }
            Set<GlideString> expected = new HashSet<>();
            expected.add(gs(prefix + HYBRID_DOC_TEXT_WINNER));
            expected.add(gs(prefix + HYBRID_DOC_VECTOR_WINNER));
            assertEquals(expected, keys);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_params_not_substituted_in_search_query_text(BaseClient client) {
        assumeInkeysSupported(client);

        // Confirms (rather than assumes) that FT.HYBRID's params map is NOT substituted into the
        // SEARCH arm's query text the way it is into the VSIM arm's $name vector reference. For a
        // TEXT field (as exercised here), the server rejects a bare $name token in the query
        // outright, as a parse error, not a silent no-match -- a TAG field instead silently
        // matches the literal text "$name" (not exercised by this test; see
        // FTHybridOptions#params's javadoc for both cases).
        String prefix = "{ft-hybrid-paramprobe-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Map<String, GlideString> params = new HashMap<>();
            params.put("titleparam", gs("hello"));
            ExecutionException e =
                    assertThrows(
                            ExecutionException.class,
                            () ->
                                    FT.hybrid(
                                                    client,
                                                    index,
                                                    new FTHybridSearchArm("@title:($titleparam)"),
                                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build(),
                                                    FTHybridOptions.builder().params(params).build())
                                            .get());
            assertTrue(e.getCause().getMessage().contains("Unexpected character"));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_params_substituted_in_filter_clause(BaseClient client) {
        assumeInkeysSupported(client);

        // Confirms (rather than assumes) that FT.HYBRID's params map IS substituted into an
        // aggregate-tail clause's expression text (unlike the SEARCH arm's own query text -- see
        // ft_hybrid_params_not_substituted_in_search_query_text above). A threshold above every
        // row's actual score excludes everything; the same threshold at zero admits the text
        // winner's positive score, so the clause is genuinely evaluating the substituted value,
        // not just failing open or closed regardless of it.
        String prefix = "{ft-hybrid-paramprobe2-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Map<String, GlideString> excludingParams = new HashMap<>();
            excludingParams.put("thresh", gs("999"));
            Object[] excludingResult =
                    FT.hybrid(
                                    client,
                                    index,
                                    FTHybridSearchArm.withYieldScoreAs("hello", "ss"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build(),
                                    FTHybridOptions.builder()
                                            .addClause(new FTAggregateOptions.Filter("@ss > $thresh"))
                                            .params(excludingParams)
                                            .build())
                            .get();
            assertEquals(0, excludingResult.length);

            Map<String, GlideString> admittingParams = new HashMap<>();
            admittingParams.put("thresh", gs("0"));
            Object[] admittingResult =
                    FT.hybrid(
                                    client,
                                    index,
                                    FTHybridSearchArm.withYieldScoreAs("hello", "ss"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build(),
                                    FTHybridOptions.builder()
                                            .addClause(new FTAggregateOptions.Filter("@ss > $thresh"))
                                            .params(admittingParams)
                                            .build())
                            .get();
            assertEquals(1, admittingResult.length);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getResp2Clients")
    public void ft_hybrid_basic_query_resp2(BaseClient client) {
        // RESP2 coverage for FT.HYBRID: the same basic-query shape as ft_hybrid_basic_query,
        // run over a RESP2 client to confirm glide-core's conversion of FT.HYBRID's reply is
        // unaffected by protocol version.
        ft_hybrid_basic_query(client);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_aggregate_clause_filters_post_fusion(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-postfusion-filter-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Object[] result =
                    FT.hybrid(
                                    client,
                                    index,
                                    FTHybridSearchArm.withYieldScoreAs("goodbye", HYBRID_SEARCH_ALIAS),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build(),
                                    FTHybridOptions.builder()
                                            .addClause(new FTAggregateOptions.Filter("@" + HYBRID_SEARCH_ALIAS + " > 0"))
                                            .build())
                            .get();
            assertEquals(1, result.length);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> row = (Map<GlideString, Object>) result[0];
            assertEquals(gs(prefix + HYBRID_DOC_VECTOR_WINNER), row.get(gs("__key")));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_combine_methods_fuse_results_linear_text_only(BaseClient client) {
        assertCombineWinner(
                client,
                FTHybridCombine.Linear.builder().alpha(1.0).beta(0.0).build(),
                HYBRID_DOC_TEXT_WINNER);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_combine_methods_fuse_results_linear_vector_only(BaseClient client) {
        assertCombineWinner(
                client,
                FTHybridCombine.Linear.builder().alpha(0.0).beta(1.0).build(),
                HYBRID_DOC_VECTOR_WINNER);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_combine_methods_fuse_results_function_text(BaseClient client) {
        assertCombineWinner(
                client,
                FTHybridCombine.Function.builder("@" + HYBRID_SEARCH_ALIAS).build(),
                HYBRID_DOC_TEXT_WINNER);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_combine_methods_fuse_results_function_vec(BaseClient client) {
        assertCombineWinner(
                client,
                FTHybridCombine.Function.builder("@" + HYBRID_VSIM_ALIAS).build(),
                HYBRID_DOC_VECTOR_WINNER);
    }

    @SneakyThrows
    private void assertCombineWinner(
            BaseClient client, FTHybridCombine combine, String expectedFirst) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-combine-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Object[] result =
                    FT.hybrid(
                                    client,
                                    index,
                                    FTHybridSearchArm.withYieldScoreAs(HYBRID_SEARCH_QUERY, HYBRID_SEARCH_ALIAS),
                                    FTHybridVsimArm.builder(
                                                    "vec", packVector(HYBRID_QUERY_VECTOR[0], HYBRID_QUERY_VECTOR[1]))
                                            .k(5)
                                            .yieldScoreAs(gs(HYBRID_VSIM_ALIAS))
                                            .build(),
                                    FTHybridOptions.builder().combine(combine).build())
                            .get();
            assertEquals(2, result.length);
            Map<GlideString, Map<GlideString, Object>> rowsByKey = new HashMap<>();
            for (Object rowObj : result) {
                @SuppressWarnings("unchecked")
                Map<GlideString, Object> row = (Map<GlideString, Object>) rowObj;
                rowsByKey.put((GlideString) row.get(gs("__key")), row);
                assertTrue(row.containsKey(gs("__score")));
                assertTrue(row.containsKey(gs(HYBRID_VSIM_ALIAS)));
            }
            assertTrue(rowsByKey.containsKey(gs(prefix + HYBRID_DOC_TEXT_WINNER)));
            assertTrue(rowsByKey.containsKey(gs(prefix + HYBRID_DOC_VECTOR_WINNER)));
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> firstRow = (Map<GlideString, Object>) result[0];
            assertEquals(gs(prefix + expectedFirst), firstRow.get(gs("__key")));
            assertTrue(
                    rowsByKey.get(gs(prefix + HYBRID_DOC_TEXT_WINNER)).containsKey(gs(HYBRID_SEARCH_ALIAS)));
            assertTrue(
                    !rowsByKey
                            .get(gs(prefix + HYBRID_DOC_VECTOR_WINNER))
                            .containsKey(gs(HYBRID_SEARCH_ALIAS)));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_vector_inline_bytes_and_param_reference(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-vecparam-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            byte[] vec = packVector(HYBRID_QUERY_VECTOR[0], HYBRID_QUERY_VECTOR[1]);

            Object[] inlineResult =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm(HYBRID_SEARCH_QUERY),
                                    FTHybridVsimArm.builder("vec", vec)
                                            .k(1)
                                            .yieldScoreAs(gs(HYBRID_VSIM_ALIAS))
                                            .build())
                            .get();

            Map<String, GlideString> params = new HashMap<>();
            params.put("myvec", gs(vec));
            Object[] paramResult =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm(HYBRID_SEARCH_QUERY),
                                    FTHybridVsimArm.builder("vec", "$myvec")
                                            .k(1)
                                            .yieldScoreAs(gs(HYBRID_VSIM_ALIAS))
                                            .build(),
                                    FTHybridOptions.builder().params(params).build())
                            .get();

            assertEquals(2, inlineResult.length);
            assertEquals(2, paramResult.length);

            for (Object[] result : new Object[][] {inlineResult, paramResult}) {
                int rowsWithVs = 0;
                GlideString vsKey = null;
                for (Object rowObj : result) {
                    @SuppressWarnings("unchecked")
                    Map<GlideString, Object> row = (Map<GlideString, Object>) rowObj;
                    if (row.containsKey(gs(HYBRID_VSIM_ALIAS))) {
                        rowsWithVs++;
                        vsKey = (GlideString) row.get(gs("__key"));
                    }
                }
                assertEquals(1, rowsWithVs, "k=1 should select exactly one document");
                assertEquals(gs(prefix + HYBRID_DOC_VECTOR_WINNER), vsKey);
            }
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_per_arm_and_combine_yield_score_as_columns(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-yieldscore-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Object[] result =
                    FT.hybrid(
                                    client,
                                    index,
                                    FTHybridSearchArm.withYieldScoreAs(HYBRID_SEARCH_QUERY, HYBRID_SEARCH_ALIAS),
                                    FTHybridVsimArm.builder(
                                                    "vec", packVector(HYBRID_QUERY_VECTOR[0], HYBRID_QUERY_VECTOR[1]))
                                            .k(5)
                                            .yieldScoreAs(gs(HYBRID_VSIM_ALIAS))
                                            .build(),
                                    FTHybridOptions.builder()
                                            .combine(FTHybridCombine.Rrf.builder().yieldScoreAs("fused").build())
                                            .build())
                            .get();
            assertEquals(2, result.length);
            Map<GlideString, Map<GlideString, Object>> rowsByKey = new HashMap<>();
            for (Object rowObj : result) {
                @SuppressWarnings("unchecked")
                Map<GlideString, Object> row = (Map<GlideString, Object>) rowObj;
                rowsByKey.put((GlideString) row.get(gs("__key")), row);
                assertTrue(row.containsKey(gs(HYBRID_VSIM_ALIAS)));
                assertTrue(row.containsKey(gs("fused")));
                assertTrue(!row.containsKey(gs("__score")));
            }
            assertTrue(
                    rowsByKey.get(gs(prefix + HYBRID_DOC_TEXT_WINNER)).containsKey(gs(HYBRID_SEARCH_ALIAS)));
            assertTrue(
                    !rowsByKey
                            .get(gs(prefix + HYBRID_DOC_VECTOR_WINNER))
                            .containsKey(gs(HYBRID_SEARCH_ALIAS)));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_vsim_filter_with_policy_adhoc(BaseClient client) {
        assertVsimFilterWithPolicy(client, HybridFilterPolicy.ADHOC);
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_vsim_filter_with_policy_batches(BaseClient client) {
        assertVsimFilterWithPolicy(client, HybridFilterPolicy.BATCHES);
    }

    @SneakyThrows
    private void assertVsimFilterWithPolicy(BaseClient client, HybridFilterPolicy policy) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-filter-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Object[] result =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm("nonexistentterm12345"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f))
                                            .k(5)
                                            .filter(new FTHybridVsimFilter("@title:hello", policy))
                                            .build())
                            .get();
            assertEquals(1, result.length);
            @SuppressWarnings("unchecked")
            Map<GlideString, Object> row = (Map<GlideString, Object>) result[0];
            assertEquals(gs(prefix + HYBRID_DOC_TEXT_WINNER), row.get(gs("__key")));
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_localonly_accepted(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-localonly-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            Object[] result =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm("hello"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build(),
                                    FTHybridOptions.builder().localOnly().build())
                            .get();
            assertEquals(2, result.length);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_without_k_uses_engine_default(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-default-k-" + UUID.randomUUID() + "}:";
        String index = prefix + "index";
        int docCount = 15;
        FieldInfo vecField =
                new FieldInfo(
                        "vec", VectorFieldFlat.builder(DistanceMetric.L2, 2).type(VectorType.FLOAT32).build());
        assertEquals(
                OK,
                FT.create(
                                client,
                                index,
                                new FieldInfo[] {new FieldInfo("title", new TextField()), vecField},
                                FTCreateOptions.builder()
                                        .dataType(DataType.HASH)
                                        .prefixes(new String[] {prefix})
                                        .build())
                        .get());
        try {
            for (int i = 1; i <= docCount; i++) {
                Map<GlideString, GlideString> fields = new HashMap<>();
                fields.put(gs("title"), gs("goodbye"));
                fields.put(gs("vec"), gs(packVector((float) i, (float) i)));
                if (client instanceof GlideClusterClient) {
                    ((GlideClusterClient) client).hset(gs(prefix + "d" + i), fields).get();
                } else {
                    ((GlideClient) client).hset(gs(prefix + "d" + i), fields).get();
                }
            }
            Thread.sleep(1000);

            FTHybridOptions limitFifteen =
                    FTHybridOptions.builder().addClause(new FTAggregateOptions.Limit(0, 15)).build();
            Object[] defaultK =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm("nonexistentterm12345"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).build(),
                                    limitFifteen)
                            .get();
            assertEquals(10, defaultK.length);

            Object[] explicitK =
                    FT.hybrid(
                                    client,
                                    index,
                                    new FTHybridSearchArm("nonexistentterm12345"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(15).build(),
                                    limitFifteen)
                            .get();
            assertEquals(15, explicitK.length);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_withCursor_split_matches_aggregate(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-cursor-split-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            FTHybridSearchArm searchArm = new FTHybridSearchArm(HYBRID_SEARCH_QUERY);
            FTHybridVsimArm vsimArm =
                    FTHybridVsimArm.builder("vec", packVector(HYBRID_QUERY_VECTOR[0], HYBRID_QUERY_VECTOR[1]))
                            .build();

            IllegalArgumentException hybridRejection =
                    assertThrows(
                            IllegalArgumentException.class,
                            () ->
                                    FT.hybrid(
                                                    client,
                                                    index,
                                                    searchArm,
                                                    vsimArm,
                                                    FTHybridOptions.builder().withCursor(new FTWithCursor(1)).build())
                                            .get());
            assertTrue(hybridRejection.getMessage().contains("FT.hybridWithCursor"));

            IllegalArgumentException hybridWithCursorRejection =
                    assertThrows(
                            IllegalArgumentException.class,
                            () ->
                                    FT.hybridWithCursor(
                                                    client, index, searchArm, vsimArm, FTHybridOptions.builder().build())
                                            .get());
            assertTrue(hybridWithCursorRejection.getMessage().contains("FT.hybrid"));

            Object[] page =
                    FT.hybridWithCursor(
                                    client,
                                    index,
                                    searchArm,
                                    vsimArm,
                                    FTHybridOptions.builder().withCursor(new FTWithCursor(10)).build())
                            .get();
            assertEquals(2, page.length);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClustersOnly")
    public void ft_hybrid_with_cursor_prefer_replica_client_paged_to_exhaustion(
            BaseClient clusterClient) {
        assumeInkeysSupported(clusterClient);
        GlideClusterClient client = (GlideClusterClient) clusterClient;

        String prefix = "{ft-hybrid-cursor-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);

        try (GlideClusterClient preferReplicaClient =
                GlideClusterClient.createClient(
                                commonClusterClientConfig()
                                        .requestTimeout(5000)
                                        .readFrom(ReadFrom.PREFER_REPLICA)
                                        .build())
                        .get()) {
            int totalRows = 0;
            Object[] page =
                    FT.hybridWithCursor(
                                    preferReplicaClient,
                                    index,
                                    new FTHybridSearchArm("*"),
                                    FTHybridVsimArm.builder("vec", packVector(1.0f, 1.0f)).k(5).build(),
                                    FTHybridOptions.builder().withCursor(new FTWithCursor(1)).build())
                            .get();
            Map<GlideString, Object>[] rows = (Map<GlideString, Object>[]) page[0];
            long cursorId = (long) page[1];
            assertTrue(rows.length < 2, "first page already held every row");
            assertNotEquals(0L, cursorId, "first page did not open a cursor");
            totalRows += rows.length;
            Set<GlideString> seenKeys = new HashSet<>();
            for (Map<GlideString, Object> row : rows) {
                seenKeys.add((GlideString) row.get(gs("__key")));
            }
            int pagesRead = 1;
            while (cursorId != 0) {
                Object[] nextPage = FT.cursorRead(preferReplicaClient, index, cursorId).get();
                Map<GlideString, Object>[] nextRows = (Map<GlideString, Object>[]) nextPage[0];
                totalRows += nextRows.length;
                for (Map<GlideString, Object> row : nextRows) {
                    seenKeys.add((GlideString) row.get(gs("__key")));
                }
                cursorId = (long) nextPage[1];
                pagesRead++;
                assertTrue(pagesRead <= 10, "paging did not terminate as expected");
            }
            assertEquals(2, totalRows);
            Set<GlideString> expectedKeys = new HashSet<>();
            expectedKeys.add(gs(prefix + HYBRID_DOC_TEXT_WINNER));
            expectedKeys.add(gs(prefix + HYBRID_DOC_VECTOR_WINNER));
            assertEquals(expectedKeys, seenKeys);
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_inside_multi_exec_rejected(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-multiexec-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            GlideString[] cmd = {
                gs("FT.HYBRID"),
                gs(index),
                gs("SEARCH"),
                gs(HYBRID_SEARCH_QUERY),
                gs("VSIM"),
                gs("@vec"),
                gs("$q"),
                gs("PARAMS"),
                gs("2"),
                gs("q"),
                gs(packVector(HYBRID_QUERY_VECTOR[0], HYBRID_QUERY_VECTOR[1]))
            };
            customCommand(client, cmd);
            if (client instanceof GlideClusterClient) {
                glide.api.models.ClusterBatch batch = new glide.api.models.ClusterBatch(true);
                batch.customCommand(cmd);
                ExecutionException e =
                        assertThrows(
                                ExecutionException.class,
                                () -> ((GlideClusterClient) client).exec(batch, true).get());
                assertTrue(e.getCause().getMessage().contains("FT.HYBRID"));
            } else {
                glide.api.models.Batch batch = new glide.api.models.Batch(true);
                batch.customCommand(cmd);
                ExecutionException e =
                        assertThrows(
                                ExecutionException.class, () -> ((GlideClient) client).exec(batch, true).get());
                assertTrue(e.getCause().getMessage().contains("FT.HYBRID"));
            }
        } finally {
            FT.dropindex(client, index).get();
        }
    }

    /**
     * FT.HYBRID's {@code VSIM ... RANGE} form parses for shape but is rejected at execution on
     * valkey-search 1.3.0-rc1/rc2 -- confirmed live (ParseFtHybridCommand's own comment in {@code
     * src/commands/ft_hybrid_parser.cc}: "Validate the RANGE shape; ParseFtHybridCommand returns
     * UnimplementedError after parse completes"). RANGE stays excluded from the typed FT.HYBRID API
     * entirely -- this test exists so that if rc1's limitation is ever lifted upstream, this fails
     * loudly instead of the exclusion silently going stale.
     *
     * <p>Goes through a raw custom command rather than the typed {@code FT.hybrid} builder, because
     * RANGE stays excluded from the typed API entirely -- this also exercises the RANGE clause's own
     * quirk confirmed during this investigation: {@code RANGE <count> ...} takes a token-budget count
     * for its own sub-arguments (mirroring INKEYS/PARAMS/RETURN elsewhere in this module), not an
     * arbitrary result count -- {@code RANGE 2 RADIUS 5.0} because {@code RADIUS 5.0} is 2 tokens,
     * not {@code RANGE 10 RADIUS 5.0} as a naive reading of "RANGE &lt;n&gt;" might suggest.
     */
    @SneakyThrows
    @ParameterizedTest(autoCloseArguments = false)
    @MethodSource("getClients")
    public void ft_hybrid_vsim_range_rejected(BaseClient client) {
        assumeInkeysSupported(client);

        String prefix = "{ft-hybrid-range-" + UUID.randomUUID() + "}:";
        String index = createHybridIndex(client, prefix);
        try {
            GlideString[] cmd = {
                gs("FT.HYBRID"),
                gs(index),
                gs("SEARCH"),
                gs(HYBRID_SEARCH_QUERY),
                gs("VSIM"),
                gs("@vec"),
                gs("$blob"),
                gs("RANGE"),
                gs("2"),
                gs("RADIUS"),
                gs("5.0"),
                gs("PARAMS"),
                gs("2"),
                gs("blob"),
                gs(packVector(HYBRID_QUERY_VECTOR[0], HYBRID_QUERY_VECTOR[1]))
            };
            ExecutionException e =
                    assertThrows(ExecutionException.class, () -> customCommand(client, cmd));
            assertTrue(e.getCause().getMessage().contains("RANGE is not yet supported"));
        } finally {
            FT.dropindex(client, index).get();
        }
    }
}
