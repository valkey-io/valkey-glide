/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.commands.servermodules;

import static glide.api.models.GlideString.gs;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.mockito.Mockito.mock;

import glide.api.BaseClient;
import glide.api.models.GlideString;
import glide.api.models.commands.FT.FTAggregateOptions;
import glide.api.models.commands.FT.FTHybridCombine;
import glide.api.models.commands.FT.FTHybridOptions;
import glide.api.models.commands.FT.FTHybridSearchArm;
import glide.api.models.commands.FT.FTHybridVsimArm;
import glide.api.models.commands.FT.FTWithCursor;
import java.util.HashMap;
import java.util.Map;
import org.junit.jupiter.api.Test;

/**
 * Unit tests for {@link FT#hybridArgs}, FT.HYBRID's full argv assembly (caller-supplied PARAMS and
 * COMBINE placement), exercised without a live client; and for the {@code withCursor} dispatch
 * split between {@link FT#hybrid} and {@link FT#hybridWithCursor}.
 */
public class FTTest {

    @Test
    public void hybridArgs_paramReferenceVectorEmitsCallerParams() {
        FTHybridSearchArm searchArm = new FTHybridSearchArm("hello");
        FTHybridVsimArm vsimArm = new FTHybridVsimArm("vec", "$myvec");
        Map<String, GlideString> params = new HashMap<>();
        params.put("myvec", gs("rawbytes"));
        FTHybridOptions options = FTHybridOptions.builder().params(params).build();

        GlideString[] args = FT.hybridArgs(gs("myindex"), searchArm, vsimArm, options);

        assertArrayEquals(
                new GlideString[] {
                    gs("FT.HYBRID"),
                    gs("myindex"),
                    gs("SEARCH"),
                    gs("hello"),
                    gs("VSIM"),
                    gs("@vec"),
                    gs("$myvec"),
                    gs("PARAMS"),
                    gs("2"),
                    gs("myvec"),
                    gs("rawbytes")
                },
                args);
    }

    @Test
    public void hybridArgs_combinePlacedRightAfterVsimArmBeforeClauses() {
        FTHybridSearchArm searchArm = FTHybridSearchArm.withYieldScoreAs("goodbye", "ss");
        FTHybridVsimArm vsimArm = new FTHybridVsimArm("vec", "$q", 5, null);
        Map<String, GlideString> params = new HashMap<>();
        params.put("q", gs("rawbytesforvec"));
        FTHybridOptions options =
                FTHybridOptions.builder()
                        .combine(new FTHybridCombine.Rrf(60.0, null, null))
                        .params(params)
                        .addClause(new FTAggregateOptions.Filter("@ss > 0"))
                        .build();

        GlideString[] args = FT.hybridArgs(gs("myindex"), searchArm, vsimArm, options);

        assertArrayEquals(
                new GlideString[] {
                    gs("FT.HYBRID"),
                    gs("myindex"),
                    gs("SEARCH"),
                    gs("goodbye"),
                    gs("YIELD_SCORE_AS"),
                    gs("ss"),
                    gs("VSIM"),
                    gs("@vec"),
                    gs("$q"),
                    gs("KNN"),
                    gs("2"),
                    gs("K"),
                    gs("5"),
                    // COMBINE must be emitted right after the VSIM arm's own argv, before PARAMS
                    // and any aggregate-tail clause.
                    gs("COMBINE"),
                    gs("RRF"),
                    gs("2"),
                    gs("CONSTANT"),
                    gs("60.0"),
                    gs("PARAMS"),
                    gs("2"),
                    gs("q"),
                    gs("rawbytesforvec"),
                    gs("FILTER"),
                    gs("@ss > 0")
                },
                args);
    }

    @Test
    public void hybrid_rejectsWithCursorSet() {
        BaseClient client = mock(BaseClient.class);
        FTHybridSearchArm searchArm = new FTHybridSearchArm("hello");
        FTHybridVsimArm vsimArm = new FTHybridVsimArm("vec", "$q");
        FTHybridOptions options = FTHybridOptions.builder().withCursor(new FTWithCursor(10)).build();

        IllegalArgumentException e =
                assertThrows(
                        IllegalArgumentException.class,
                        () -> FT.hybrid(client, "myindex", searchArm, vsimArm, options));
        assertTrue(e.getMessage().contains("FT.hybridWithCursor"));
    }

    @Test
    public void hybridWithCursor_rejectsWithCursorUnset() {
        BaseClient client = mock(BaseClient.class);
        FTHybridSearchArm searchArm = new FTHybridSearchArm("hello");
        FTHybridVsimArm vsimArm = new FTHybridVsimArm("vec", "$q");
        FTHybridOptions options = FTHybridOptions.builder().build();

        IllegalArgumentException e =
                assertThrows(
                        IllegalArgumentException.class,
                        () -> FT.hybridWithCursor(client, "myindex", searchArm, vsimArm, options));
        assertTrue(e.getMessage().contains("FT.hybrid"));
    }
}
