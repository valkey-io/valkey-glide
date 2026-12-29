/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.commands.FT;

import static glide.api.models.GlideString.gs;

import glide.api.models.GlideString;
import java.util.ArrayList;
import lombok.NonNull;

/**
 * A pre-filter on the VSIM arm's vector search, written in the same query language the SEARCH arm
 * uses (e.g. {@code @title:hello}). With a filter present, the VSIM arm becomes an ordinary
 * FT.SEARCH-style vector query under the hood ({@code <filter>=>[KNN ...]}), so the filter decides
 * membership and the arm's score stays the vector similarity -- it is never replaced by a
 * text-relevance score the way a plain hybrid text query's score would be. The similarity is
 * derived from the vector distance (for L2, {@code 1 / (1 + distance)}, so distance 3 scores 0.25),
 * and that similarity, not the raw distance, is what {@code COMBINE FUNCTION} and {@code LINEAR}
 * see. Requires valkey-search 1.3 or later. See the <a
 * href="https://valkey.io/commands/ft.hybrid/">FT.HYBRID documentation</a>.
 */
public class FTHybridVsimFilter {
    private final GlideString expression;
    private final HybridFilterPolicy policy;

    /**
     * Initialize a new instance with no policy (the uncounted extension form).
     *
     * @param expression The filter expression, in the same query language FT.SEARCH uses.
     */
    public FTHybridVsimFilter(@NonNull String expression) {
        this.expression = gs(expression);
        this.policy = null;
    }

    /**
     * Initialize a new instance with no policy (the uncounted extension form).
     *
     * @param expression The filter expression, in the same query language FT.SEARCH uses.
     */
    public FTHybridVsimFilter(@NonNull GlideString expression) {
        this.expression = expression;
        this.policy = null;
    }

    /**
     * Initialize a new instance with a policy.
     *
     * @param expression The filter expression.
     * @param policy Controls how the filter is applied. Setting this forces the wire-level counted
     *     VSIM FILTER form (required for the server to recognise POLICY at all).
     */
    public FTHybridVsimFilter(@NonNull String expression, @NonNull HybridFilterPolicy policy) {
        this.expression = gs(expression);
        this.policy = policy;
    }

    /**
     * Initialize a new instance with a policy.
     *
     * @param expression The filter expression.
     * @param policy Controls how the filter is applied. Setting this forces the wire-level counted
     *     VSIM FILTER form (required for the server to recognise POLICY at all).
     */
    public FTHybridVsimFilter(@NonNull GlideString expression, @NonNull HybridFilterPolicy policy) {
        this.expression = expression;
        this.policy = policy;
    }

    public HybridFilterPolicy getPolicy() {
        return policy;
    }

    /** Get the arguments for the VSIM FILTER clause. */
    public GlideString[] toArgs() {
        ArrayList<GlideString> subArgs = new ArrayList<>();
        if (policy != null) {
            subArgs.add(gs("POLICY"));
            subArgs.add(gs(policy.toString()));
        }
        if (subArgs.isEmpty()) {
            return new GlideString[] {gs("FILTER"), expression};
        }
        int tokenCount = 1 + subArgs.size();
        ArrayList<GlideString> args = new ArrayList<>();
        args.add(gs("FILTER"));
        args.add(gs(Integer.toString(tokenCount)));
        args.add(expression);
        args.addAll(subArgs);
        return args.toArray(new GlideString[0]);
    }
}
