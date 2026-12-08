/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.commands.FT;

import static glide.api.models.GlideString.gs;

import glide.api.models.GlideString;
import java.util.ArrayList;
import java.util.Arrays;
import lombok.NonNull;

/**
 * The VSIM arm of an FT.HYBRID query: a vector similarity search against a vector field, run
 * alongside the SEARCH arm and fused with it.
 *
 * <p>The query vector is an explicit {@code $name} string referencing an entry the caller manages
 * in {@link FTHybridOptions}' params, exactly like {@code FTSearchOptions}/{@code
 * FTAggregateOptions} params work for every other PARAMS-driven query.
 */
public class FTHybridVsimArm {
    private final GlideString field;
    private final GlideString vectorParamRef;
    private final Integer k;
    private final Integer efRuntime;
    private final GlideString yieldScoreAs;
    private final FTHybridVsimFilter filter;

    private FTHybridVsimArm(
            GlideString field,
            GlideString vectorParamRef,
            Integer k,
            Integer efRuntime,
            GlideString yieldScoreAs,
            FTHybridVsimFilter filter) {
        if (efRuntime != null && filter != null && filter.getPolicy() == HybridFilterPolicy.ADHOC) {
            throw new IllegalArgumentException(
                    "efRuntime is not supported with filter.policy=HybridFilterPolicy.ADHOC "
                            + "(the server rejects this combination: "
                            + "\"EF_RUNTIME is irrelevant for POLICY ADHOC\").");
        }
        this.field = field;
        this.vectorParamRef = vectorParamRef;
        this.k = k;
        this.efRuntime = efRuntime;
        this.yieldScoreAs = yieldScoreAs;
        this.filter = filter;
    }

    /**
     * Initialize a new instance referencing a {@code $name} parameter the caller manages in {@link
     * FTHybridOptions}' params.
     *
     * @param field The vector field's identifier, without the leading {@code @} (added
     *     automatically).
     * @param vectorParamRef The {@code $name} parameter reference. Must start with {@code $}.
     */
    public FTHybridVsimArm(@NonNull String field, @NonNull String vectorParamRef) {
        this(gs(field), requireParamReference(vectorParamRef), null, null, null, null);
    }

    /**
     * Initialize a new instance referencing a {@code $name} parameter, with KNN options.
     *
     * @param field The vector field's identifier, without the leading {@code @}.
     * @param vectorParamRef The {@code $name} parameter reference. Must start with {@code $}.
     * @param k The number of nearest neighbours to return. Omitting the whole KNN block (when {@code
     *     k} and {@code efRuntime} are both {@code null}) defaults to 10 server-side.
     * @param efRuntime HNSW search-time effort parameter. Only valid when the KNN block is written.
     */
    public FTHybridVsimArm(
            @NonNull String field, @NonNull String vectorParamRef, Integer k, Integer efRuntime) {
        this(gs(field), requireParamReference(vectorParamRef), k, efRuntime, null, null);
    }

    /**
     * Initialize a new instance referencing a {@code $name} parameter, with every option.
     *
     * @param field The vector field's identifier, without the leading {@code @}.
     * @param vectorParamRef The {@code $name} parameter reference. Must start with {@code $}.
     * @param k The number of nearest neighbours to return.
     * @param efRuntime HNSW search-time effort parameter.
     * @param yieldScoreAs Exposes this arm's score (the vector similarity, not the raw distance)
     *     under the given column name.
     */
    public FTHybridVsimArm(
            @NonNull String field,
            @NonNull String vectorParamRef,
            Integer k,
            Integer efRuntime,
            GlideString yieldScoreAs) {
        this(gs(field), requireParamReference(vectorParamRef), k, efRuntime, yieldScoreAs, null);
    }

    /**
     * Initialize a new instance referencing a {@code $name} parameter, with every option including a
     * VSIM pre-filter.
     *
     * @param field The vector field's identifier, without the leading {@code @}.
     * @param vectorParamRef The {@code $name} parameter reference. Must start with {@code $}.
     * @param k The number of nearest neighbours to return.
     * @param efRuntime HNSW search-time effort parameter.
     * @param yieldScoreAs Exposes this arm's score (the vector similarity, not the raw distance)
     *     under the given column name.
     * @param filter A pre-filter on the vector search. See {@link FTHybridVsimFilter}.
     * @throws IllegalArgumentException If {@code efRuntime} is set while {@code filter.policy} is
     *     {@code HybridFilterPolicy.ADHOC} -- the server rejects that combination outright.
     */
    public FTHybridVsimArm(
            @NonNull String field,
            @NonNull String vectorParamRef,
            Integer k,
            Integer efRuntime,
            GlideString yieldScoreAs,
            FTHybridVsimFilter filter) {
        this(gs(field), requireParamReference(vectorParamRef), k, efRuntime, yieldScoreAs, filter);
    }

    /**
     * Returns a builder referencing a {@code $name} parameter the caller manages in {@link
     * FTHybridOptions}' params.
     *
     * @param field The vector field's identifier, without the leading {@code @} (added
     *     automatically).
     * @param vectorParamRef The {@code $name} parameter reference. Must start with {@code $}.
     */
    public static Builder builder(@NonNull String field, @NonNull String vectorParamRef) {
        return new Builder(gs(field), requireParamReference(vectorParamRef));
    }

    /** Builder for {@link FTHybridVsimArm}, returned by {@link #builder(String, String)}. */
    public static final class Builder {
        private final GlideString field;
        private final GlideString vectorParamRef;
        private Integer k;
        private Integer efRuntime;
        private GlideString yieldScoreAs;
        private FTHybridVsimFilter filter;

        private Builder(GlideString field, GlideString vectorParamRef) {
            this.field = field;
            this.vectorParamRef = vectorParamRef;
        }

        /**
         * The number of nearest neighbours to return. Omitting the whole KNN block (when {@code k} and
         * {@code efRuntime} are both unset) defaults to 10 server-side.
         */
        public Builder k(int k) {
            this.k = k;
            return this;
        }

        /** HNSW search-time effort parameter. Only valid when the KNN block is written. */
        public Builder efRuntime(int efRuntime) {
            this.efRuntime = efRuntime;
            return this;
        }

        /**
         * Exposes this arm's score (the vector similarity, not the raw distance) under the given column
         * name.
         */
        public Builder yieldScoreAs(@NonNull String yieldScoreAs) {
            this.yieldScoreAs = gs(yieldScoreAs);
            return this;
        }

        /**
         * Exposes this arm's score (the vector similarity, not the raw distance) under the given column
         * name.
         */
        public Builder yieldScoreAs(@NonNull GlideString yieldScoreAs) {
            this.yieldScoreAs = yieldScoreAs;
            return this;
        }

        /** A pre-filter on the vector search. See {@link FTHybridVsimFilter}. */
        public Builder filter(@NonNull FTHybridVsimFilter filter) {
            this.filter = filter;
            return this;
        }

        /**
         * Builds the {@link FTHybridVsimArm}.
         *
         * @throws IllegalArgumentException If {@code efRuntime} is set while {@code filter.policy} is
         *     {@code HybridFilterPolicy.ADHOC} -- the server rejects that combination outright.
         */
        public FTHybridVsimArm build() {
            return new FTHybridVsimArm(field, vectorParamRef, k, efRuntime, yieldScoreAs, filter);
        }
    }

    private static GlideString requireParamReference(String vectorParamRef) {
        if (!vectorParamRef.startsWith("$")) {
            throw new IllegalArgumentException(
                    "vectorParamRef must start with '$' -- the server rejects a VSIM vector "
                            + "parameter token that does not.");
        }
        return gs(vectorParamRef);
    }

    /** Get the arguments for the VSIM clause. */
    public GlideString[] toArgs() {
        ArrayList<GlideString> args = new ArrayList<>();
        args.add(gs("VSIM"));
        args.add(gs("@").concat(field));
        args.add(vectorParamRef);
        if (k != null || efRuntime != null) {
            ArrayList<GlideString> subArgs = new ArrayList<>();
            if (k != null) {
                subArgs.add(gs("K"));
                subArgs.add(gs(k.toString()));
            }
            if (efRuntime != null) {
                subArgs.add(gs("EF_RUNTIME"));
                subArgs.add(gs(efRuntime.toString()));
            }
            args.add(gs("KNN"));
            args.add(gs(Integer.toString(subArgs.size())));
            args.addAll(subArgs);
        }
        if (yieldScoreAs != null) {
            args.add(gs("YIELD_SCORE_AS"));
            args.add(yieldScoreAs);
        }
        if (filter != null) {
            args.addAll(Arrays.asList(filter.toArgs()));
        }
        return args.toArray(new GlideString[0]);
    }
}
