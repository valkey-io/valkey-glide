/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.commands.FT;

import static glide.api.models.GlideString.gs;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.models.GlideString;
import glide.api.models.commands.FT.FTCreateOptions.DataType;
import glide.api.models.commands.FT.FTCreateOptions.DistanceMetric;
import glide.api.models.commands.FT.FTCreateOptions.VectorFieldFlat;
import glide.api.models.commands.FT.FTCreateOptions.VectorType;
import java.util.Arrays;
import java.util.List;
import org.junit.jupiter.api.Test;

/**
 * Argv-serialization tests for the valkey-search 1.3 stable surface added to the FT.* option
 * classes: INKEYS, FLOAT16/BFLOAT16 vector types, FT.CREATE FILTER/SCORE_FIELD, and {@code count}'s
 * LIMIT 0 0 serialization. Mirrors Node's {@code GlideFtOptions.test.ts} and Python's {@code
 * test_options.py}.
 */
public class FTSearchAggregateOptionsSerializationTest {

    // ---- FTCreateOptions ----

    @Test
    public void testFTCreateOptions_filterScoreField() {
        GlideString[] args =
                FTCreateOptions.builder()
                        .dataType(DataType.HASH)
                        .filter("@price > 0")
                        .scoreField("boost")
                        .build()
                        .toArgs();
        List<GlideString> argList = Arrays.asList(args);
        assertTrue(argList.contains(gs("FILTER")));
        assertEquals(gs("@price > 0"), args[argList.indexOf(gs("FILTER")) + 1]);
        assertTrue(argList.contains(gs("SCORE_FIELD")));
        assertEquals(gs("boost"), args[argList.indexOf(gs("SCORE_FIELD")) + 1]);
    }

    @Test
    public void testFTCreateOptions_emptyFilterThrows() {
        assertThrows(
                IllegalArgumentException.class,
                () -> FTCreateOptions.builder().dataType(DataType.HASH).filter("").build().toArgs());
    }

    // ---- Vector field types ----

    @Test
    public void testVectorFieldFlat_float16Type() {
        String[] args =
                VectorFieldFlat.builder(DistanceMetric.L2, 2).type(VectorType.FLOAT16).build().toArgs();
        assertTrue(Arrays.asList(args).contains("FLOAT16"));
        assertFalse(Arrays.asList(args).contains("FLOAT32"));
    }

    @Test
    public void testVectorFieldFlat_bfloat16Type() {
        String[] args =
                VectorFieldFlat.builder(DistanceMetric.L2, 2).type(VectorType.BFLOAT16).build().toArgs();
        assertTrue(Arrays.asList(args).contains("BFLOAT16"));
    }

    @Test
    public void testVectorFieldFlat_defaultsToFloat32() {
        String[] args = VectorFieldFlat.builder(DistanceMetric.L2, 2).build().toArgs();
        assertTrue(Arrays.asList(args).contains("FLOAT32"));
    }

    // ---- FTSearchOptions ----

    @Test
    public void testFTSearchOptions_inKeysAbsent() {
        GlideString[] args = FTSearchOptions.builder().build().toArgs();
        assertFalse(Arrays.asList(args).contains(gs("INKEYS")));
    }

    @Test
    public void testFTSearchOptions_inKeysEmptyArray() {
        GlideString[] args = FTSearchOptions.builder().inKeys(new GlideString[0]).build().toArgs();
        List<GlideString> argList = Arrays.asList(args);
        int i = argList.indexOf(gs("INKEYS"));
        assertTrue(i >= 0);
        assertEquals(gs("0"), args[i + 1]);
    }

    @Test
    public void testFTSearchOptions_inKeysWithList() {
        GlideString[] args =
                FTSearchOptions.builder()
                        .inKeys(new GlideString[] {gs("key1"), gs("key2")})
                        .build()
                        .toArgs();
        List<GlideString> argList = Arrays.asList(args);
        int i = argList.indexOf(gs("INKEYS"));
        assertArrayEquals(
                new GlideString[] {gs("INKEYS"), gs("2"), gs("key1"), gs("key2")},
                Arrays.copyOfRange(args, i, i + 4));
    }

    @Test
    public void testFTSearchOptions_countMapsToLimitZeroZero() {
        GlideString[] args = FTSearchOptions.builder().count().build().toArgs();
        List<GlideString> argList = Arrays.asList(args);
        assertFalse(argList.contains(gs("COUNT")));
        int i = argList.indexOf(gs("LIMIT"));
        assertArrayEquals(
                new GlideString[] {gs("LIMIT"), gs("0"), gs("0")}, Arrays.copyOfRange(args, i, i + 3));
    }

    @Test
    public void testFTSearchOptions_countAndLimitAreMutuallyExclusive() {
        assertThrows(
                IllegalArgumentException.class,
                () -> FTSearchOptions.builder().count().limit(0, 10).build().toArgs());
    }

    // ---- FTSearchOptions scoring (WITHSCORES/SCORER) ----

    @Test
    public void testFTSearchOptions_withScoresAbsentByDefault() {
        GlideString[] args = FTSearchOptions.builder().build().toArgs();
        assertFalse(Arrays.asList(args).contains(gs("WITHSCORES")));
    }

    @Test
    public void testFTSearchOptions_withScoresEmitsFlag() {
        GlideString[] args = FTSearchOptions.builder().withScores().build().toArgs();
        assertTrue(Arrays.asList(args).contains(gs("WITHSCORES")));
    }

    @Test
    public void testFTSearchOptions_scorerEmitsKeywordAndValue() {
        GlideString[] args = FTSearchOptions.builder().scorer("BM25STD").build().toArgs();
        assertArrayEquals(new GlideString[] {gs("SCORER"), gs("BM25STD")}, args);
    }

    @Test
    public void testFTSearchOptions_withScoresAndScorerCombined() {
        GlideString[] args = FTSearchOptions.builder().withScores().scorer("BM25STD").build().toArgs();
        assertArrayEquals(new GlideString[] {gs("WITHSCORES"), gs("SCORER"), gs("BM25STD")}, args);
    }

    // ---- FTAggregateOptions scoring (ADDSCORES/SCORER) ----

    @Test
    public void testFTAggregateOptions_addScoresAbsentByDefault() {
        GlideString[] args = FTAggregateOptions.builder().build().toArgs();
        assertFalse(Arrays.asList(args).contains(gs("ADDSCORES")));
    }

    @Test
    public void testFTAggregateOptions_addScoresEmitsFlag() {
        GlideString[] args = FTAggregateOptions.builder().addScores().build().toArgs();
        assertTrue(Arrays.asList(args).contains(gs("ADDSCORES")));
    }

    @Test
    public void testFTAggregateOptions_scorerEmitsKeywordAndValue() {
        GlideString[] args = FTAggregateOptions.builder().scorer("BM25STD").build().toArgs();
        assertArrayEquals(new GlideString[] {gs("SCORER"), gs("BM25STD")}, args);
    }

    @Test
    public void testFTAggregateOptions_addScoresAndScorerCombinedAfterOtherClauses() {
        GlideString[] args =
                FTAggregateOptions.builder()
                        .addScores()
                        .scorer("BM25STD")
                        .loadFields(new String[] {"price"})
                        .build()
                        .toArgs();
        assertArrayEquals(
                new GlideString[] {
                    gs("LOAD"), gs("1"), gs("price"), gs("ADDSCORES"), gs("SCORER"), gs("BM25STD")
                },
                args);
    }

    // ---- FTAggregateOptions WITHCURSOR ----

    @Test
    public void testFTAggregateOptions_withCursorAbsentByDefault() {
        GlideString[] args = FTAggregateOptions.builder().build().toArgs();
        assertFalse(Arrays.asList(args).contains(gs("WITHCURSOR")));
    }

    @Test
    public void testFTAggregateOptions_withCursorBare() {
        GlideString[] args =
                FTAggregateOptions.builder().withCursor(new FTWithCursor()).build().toArgs();
        assertArrayEquals(new GlideString[] {gs("WITHCURSOR")}, args);
    }

    @Test
    public void testFTAggregateOptions_withCursorCountAndMaxIdle() {
        GlideString[] args =
                FTAggregateOptions.builder().withCursor(new FTWithCursor(10, 5000)).build().toArgs();
        assertArrayEquals(
                new GlideString[] {gs("WITHCURSOR"), gs("COUNT"), gs("10"), gs("MAXIDLE"), gs("5000")},
                args);
    }

    @Test
    public void testFTAggregateOptions_withCursorCombinedWithLoadAndScoring() {
        GlideString[] args =
                FTAggregateOptions.builder()
                        .loadFields(new String[] {"price"})
                        .addScores()
                        .withCursor(new FTWithCursor(5))
                        .build()
                        .toArgs();
        assertArrayEquals(
                new GlideString[] {
                    gs("LOAD"), gs("1"), gs("price"), gs("ADDSCORES"), gs("WITHCURSOR"), gs("COUNT"), gs("5")
                },
                args);
    }

    // ---- FTAggregateOptions.LoadField (LOAD ... AS) ----

    @Test
    public void testLoadField_noAlias() {
        GlideString[] args =
                FTAggregateOptions.builder()
                        .loadFields(
                                new FTAggregateOptions.LoadField[] {new FTAggregateOptions.LoadField("price")})
                        .build()
                        .toArgs();
        assertArrayEquals(new GlideString[] {gs("LOAD"), gs("1"), gs("price")}, args);
    }

    @Test
    public void testLoadField_withAlias() {
        GlideString[] args =
                FTAggregateOptions.builder()
                        .loadFields(
                                new FTAggregateOptions.LoadField[] {new FTAggregateOptions.LoadField("price", "p")})
                        .build()
                        .toArgs();
        assertArrayEquals(
                new GlideString[] {gs("LOAD"), gs("3"), gs("price"), gs("AS"), gs("p")}, args);
    }

    @Test
    public void testLoadField_mixedWithPlainFields() {
        GlideString[] args =
                FTAggregateOptions.builder()
                        .loadFields(new String[] {"title"})
                        .loadFields(
                                new FTAggregateOptions.LoadField[] {new FTAggregateOptions.LoadField("price", "p")})
                        .build()
                        .toArgs();
        assertArrayEquals(
                new GlideString[] {gs("LOAD"), gs("4"), gs("title"), gs("price"), gs("AS"), gs("p")}, args);
    }

    // ---- FTAggregateOptions.GroupBy.Reducer typed factories ----

    @Test
    public void testReducer_toList() {
        FTAggregateOptions.GroupBy.Reducer reducer =
                FTAggregateOptions.GroupBy.Reducer.toList("@price", "prices");
        GlideString[] args =
                new FTAggregateOptions.GroupBy(
                                new String[] {"@category"}, new FTAggregateOptions.GroupBy.Reducer[] {reducer})
                        .toArgs();
        List<GlideString> argList = Arrays.asList(args);
        int i = argList.indexOf(gs("REDUCE"));
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("TOLIST"), gs("1"), gs("@price"), gs("AS"), gs("prices")
                },
                Arrays.copyOfRange(args, i, i + 6));
    }

    @Test
    public void testReducer_firstValueWithoutBy() {
        FTAggregateOptions.GroupBy.Reducer reducer =
                FTAggregateOptions.GroupBy.Reducer.firstValue("@price", null, null, "first_price");
        GlideString[] args =
                new FTAggregateOptions.GroupBy(
                                new String[] {"@category"}, new FTAggregateOptions.GroupBy.Reducer[] {reducer})
                        .toArgs();
        List<GlideString> argList = Arrays.asList(args);
        int i = argList.indexOf(gs("REDUCE"));
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("FIRST_VALUE"), gs("1"), gs("@price"), gs("AS"), gs("first_price")
                },
                Arrays.copyOfRange(args, i, i + 6));
    }

    @Test
    public void testReducer_firstValueWithByAndOrder() {
        FTAggregateOptions.GroupBy.Reducer reducer =
                FTAggregateOptions.GroupBy.Reducer.firstValue(
                        "@price", "@price", FTAggregateOptions.SortBy.SortOrder.DESC, "max_price");
        GlideString[] args =
                new FTAggregateOptions.GroupBy(
                                new String[] {"@category"}, new FTAggregateOptions.GroupBy.Reducer[] {reducer})
                        .toArgs();
        List<GlideString> argList = Arrays.asList(args);
        int i = argList.indexOf(gs("REDUCE"));
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"),
                    gs("FIRST_VALUE"),
                    gs("4"),
                    gs("@price"),
                    gs("BY"),
                    gs("@price"),
                    gs("DESC"),
                    gs("AS"),
                    gs("max_price")
                },
                Arrays.copyOfRange(args, i, i + 9));
    }

    @Test
    public void testReducer_firstValueOrderWithoutByThrows() {
        assertThrows(
                IllegalArgumentException.class,
                () ->
                        FTAggregateOptions.GroupBy.Reducer.firstValue(
                                "@price", null, FTAggregateOptions.SortBy.SortOrder.ASC, "first_price"));
    }

    @Test
    public void testReducer_randomSample() {
        FTAggregateOptions.GroupBy.Reducer reducer =
                FTAggregateOptions.GroupBy.Reducer.randomSample("@price", 2, "sample");
        GlideString[] args =
                new FTAggregateOptions.GroupBy(
                                new String[] {"@category"}, new FTAggregateOptions.GroupBy.Reducer[] {reducer})
                        .toArgs();
        List<GlideString> argList = Arrays.asList(args);
        int i = argList.indexOf(gs("REDUCE"));
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("RANDOM_SAMPLE"), gs("2"), gs("@price"), gs("2"), gs("AS"), gs("sample")
                },
                Arrays.copyOfRange(args, i, i + 7));
    }

    @Test
    public void testReducer_countDistinctish() {
        FTAggregateOptions.GroupBy.Reducer reducer =
                FTAggregateOptions.GroupBy.Reducer.countDistinctish("@price", "approx");
        GlideString[] args =
                new FTAggregateOptions.GroupBy(
                                new String[] {"@category"}, new FTAggregateOptions.GroupBy.Reducer[] {reducer})
                        .toArgs();
        assertArrayEquals(
                new GlideString[] {
                    gs("GROUPBY"),
                    gs("1"),
                    gs("@category"),
                    gs("REDUCE"),
                    gs("COUNT_DISTINCTISH"),
                    gs("1"),
                    gs("@price"),
                    gs("AS"),
                    gs("approx")
                },
                args);
    }

    @Test
    public void testReducer_quantile() {
        FTAggregateOptions.GroupBy.Reducer reducer =
                FTAggregateOptions.GroupBy.Reducer.quantile("@price", 0.5, "median");
        GlideString[] args =
                new FTAggregateOptions.GroupBy(
                                new String[] {"@category"}, new FTAggregateOptions.GroupBy.Reducer[] {reducer})
                        .toArgs();
        assertArrayEquals(
                new GlideString[] {
                    gs("GROUPBY"),
                    gs("1"),
                    gs("@category"),
                    gs("REDUCE"),
                    gs("QUANTILE"),
                    gs("2"),
                    gs("@price"),
                    gs("0.5"),
                    gs("AS"),
                    gs("median")
                },
                args);
    }

    @Test
    public void testReducer_quantileBoundsAndPlainNotation() {
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("QUANTILE"), gs("2"), gs("@p"), gs("0"), gs("AS"), gs("lo")
                },
                FTAggregateOptions.GroupBy.Reducer.quantile("@p", 0.0, "lo").toArgs());
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("QUANTILE"), gs("2"), gs("@p"), gs("1"), gs("AS"), gs("hi")
                },
                FTAggregateOptions.GroupBy.Reducer.quantile("@p", 1.0, "hi").toArgs());
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("QUANTILE"), gs("2"), gs("@p"), gs("0.0001"), gs("AS"), gs("tiny")
                },
                FTAggregateOptions.GroupBy.Reducer.quantile("@p", 0.0001, "tiny").toArgs());
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("QUANTILE"), gs("2"), gs("@p"), gs("0.0000001"), gs("AS"), gs("micro")
                },
                FTAggregateOptions.GroupBy.Reducer.quantile("@p", 1e-7, "micro").toArgs());
        assertArrayEquals(
                new GlideString[] {
                    gs("REDUCE"), gs("QUANTILE"), gs("2"), gs("@p"), gs("0"), gs("AS"), gs("negzero")
                },
                FTAggregateOptions.GroupBy.Reducer.quantile("@p", -0.0, "negzero").toArgs());
    }

    @Test
    public void testReducer_quantileOutOfRangeThrows() {
        assertThrows(
                IllegalArgumentException.class,
                () -> FTAggregateOptions.GroupBy.Reducer.quantile("@price", -0.1, "q"));
        assertThrows(
                IllegalArgumentException.class,
                () -> FTAggregateOptions.GroupBy.Reducer.quantile("@price", 1.1, "q"));
        assertThrows(
                IllegalArgumentException.class,
                () -> FTAggregateOptions.GroupBy.Reducer.quantile("@price", Double.NaN, "q"));
    }
}
