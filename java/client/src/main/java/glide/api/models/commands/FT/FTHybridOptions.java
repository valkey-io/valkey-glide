/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.commands.FT;

import static glide.api.models.GlideString.gs;
import static glide.utils.ArrayTransformUtils.toGlideStringArray;

import glide.api.models.GlideString;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import lombok.Builder;
import lombok.NonNull;

/**
 * This class represents the optional arguments for the FT.HYBRID command, applied to the
 * aggregate-suffix tail that follows the mandatory SEARCH, VSIM and optional COMBINE clauses (which
 * are passed directly to {@code FT#hybrid}, not through this class).
 */
@Builder
public class FTHybridOptions {
    private final FTHybridCombine combine;

    @Builder.Default private final boolean loadAll = false;

    private final GlideString[] loadFields;

    /**
     * Entries for the LOAD clause that also rename their field via {@code AS}. Can be freely mixed
     * with {@link #loadFields} in the same {@link #toArgs} call by setting both; the two lists are
     * concatenated, plain fields first.
     */
    private final FTAggregateOptions.LoadField[] loadFieldsWithAlias;

    /**
     * FILTER, LIMIT, GROUPBY, SORTBY and APPLY clauses, reusing {@link
     * FTAggregateOptions.FTAggregateClause} and its subclasses verbatim from the FT.AGGREGATE options
     * module. Every arm alias is reachable from these clauses (APPLY, SORTBY, GROUPBY/REDUCE) unless
     * {@link FTHybridOptions.FTHybridOptionsBuilder#loadAll()} is set: under {@code LOAD *} the
     * server does not let these clauses reference per-arm score aliases, so callers who need those
     * aliases must use an explicit LOAD field list instead. The LOAD clause also has the alias
     * restriction described on {@link FTHybridSearchArm}. FT.HYBRID also applies its own default
     * LIMIT of 10 rows when no {@link FTAggregateOptions.Limit} clause is given here -- FT.AGGREGATE
     * has no such default and returns everything. {@link #toArgs} always emits {@code clauses} after
     * {@code params}'s own serialized arguments (PARAMS is emitted only when the merged params map is
     * non-empty, so this tail can be empty) -- emitting a leading FILTER clause right after the VSIM
     * arm would otherwise let the server's VSIM parser claim it as a VSIM pre-filter instead.
     */
    private final List<FTAggregateOptions.FTAggregateClause> clauses;

    /** Requests a paged reply. See {@link FTWithCursor}. */
    private final FTWithCursor withCursor;

    /**
     * {@code true} if {@link #withCursor} is set. Used by {@code FT#hybrid} to reject {@code
     * withCursor} outright (callers must use {@code FT#hybridWithCursor} instead, which returns the
     * cursor-wrapped {@code [rows, cursorId]} shape honestly).
     */
    public boolean hasWithCursor() {
        return withCursor != null;
    }

    /** Overrides the timeout parameter of the module, in milliseconds. */
    private final Integer timeout;

    /**
     * Param key/value pairs referenced from a VSIM arm's {@code $name} vector reference or any
     * clause's expression text (e.g. {@code @ss > $thresh} in a {@link FTAggregateOptions.Filter}) --
     * confirmed live against both uses. The SEARCH arm's own query text is a different grammar and
     * does NOT substitute a {@code $name} token there: depending on the field type, the server either
     * rejects a bare {@code $name} with a parse error ("Unexpected character") or, for a TAG field
     * (e.g. {@code @tag:{$name}}), silently matches the literal text {@code $name} instead of the
     * param's value -- the same behavior FT.SEARCH has for its own non-vector predicates.
     */
    @Builder.Default private final Map<String, GlideString> params = new HashMap<>();

    /**
     * The COMBINE clause, if set. Used by {@code FT#hybrid}, which emits it directly after the VSIM
     * arm's own argv rather than through {@link #toArgs}.
     */
    public FTHybridCombine getCombine() {
        return combine;
    }

    /** Get the optional arguments for the FT.HYBRID command's aggregate-suffix tail. */
    public GlideString[] toArgs() {
        ArrayList<GlideString> args = new ArrayList<>();
        if (loadAll) {
            args.add(gs("LOAD"));
            args.add(gs("*"));
        } else {
            args.addAll(
                    Arrays.asList(FTAggregateOptions.loadFieldsToArgs(loadFields, loadFieldsWithAlias)));
        }
        if (timeout != null) {
            args.add(gs("TIMEOUT"));
            args.add(gs(timeout.toString()));
        }
        args.addAll(Arrays.asList(FTAggregateOptions.paramsToArgs(params, "PARAMS")));
        if (clauses != null) {
            for (FTAggregateOptions.FTAggregateClause clause : clauses) {
                args.addAll(Arrays.asList(clause.toArgs()));
            }
        }
        if (withCursor != null) {
            args.addAll(Arrays.asList(withCursor.toArgs()));
        }
        return args.toArray(new GlideString[0]);
    }

    public static class FTHybridOptionsBuilder {
        void loadAll(boolean loadAll) {}

        void loadFieldsWithAlias(FTAggregateOptions.LoadField[] loadFieldsWithAlias) {}

        void clauses(List<FTAggregateOptions.FTAggregateClause> clauses) {}

        /** Load every field declared in the index, plus both arms' score aliases automatically. */
        public FTHybridOptionsBuilder loadAll() {
            this.loadAll$value = true;
            this.loadAll$set = true;
            return this;
        }

        /** Load specified fields from the index. */
        public FTHybridOptionsBuilder loadFields(@NonNull String[] fields) {
            this.loadFields = toGlideStringArray(fields);
            this.loadAll$value = false;
            this.loadAll$set = true;
            return this;
        }

        /** Load specified fields from the index. */
        public FTHybridOptionsBuilder loadFields(@NonNull GlideString[] fields) {
            this.loadFields = fields;
            this.loadAll$value = false;
            this.loadAll$set = true;
            return this;
        }

        /**
         * Load specified fields from the index, each optionally renamed via {@code AS}. Can be freely
         * mixed with {@link #loadFields(String[])}/{@link #loadFields(GlideString[])} in the same call.
         */
        public FTHybridOptionsBuilder loadFields(@NonNull FTAggregateOptions.LoadField[] fields) {
            this.loadFieldsWithAlias = fields;
            this.loadAll$value = false;
            this.loadAll$set = true;
            return this;
        }

        /**
         * Add a FILTER, LIMIT, GROUPBY, SORTBY or APPLY clause to the aggregate-suffix tail, that can
         * be repeated multiple times in any order and be freely intermixed.
         */
        public FTHybridOptionsBuilder addClause(@NonNull FTAggregateOptions.FTAggregateClause clause) {
            if (this.clauses == null) this.clauses = new ArrayList<>();
            this.clauses.add(clause);
            return this;
        }
    }
}
