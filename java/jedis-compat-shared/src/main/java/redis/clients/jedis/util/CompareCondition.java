/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis.util;

import java.util.Arrays;
import java.util.Objects;
import redis.clients.jedis.Protocol.Keyword;

/**
 * A compare condition for commands that support conditional value checks, such as {@code DELEX}.
 *
 * <p>Only value-based comparisons ({@code IFEQ} and {@code IFNE}) are supported. Digest-based
 * comparisons are not supported by Valkey.
 *
 * @see <a href="https://valkey.io/commands/delex/">valkey.io</a> for details.
 * @since Valkey 9.2.0
 */
public final class CompareCondition {

    /** The kind of condition represented by a {@link CompareCondition}. */
    public enum Condition {
        /** The current value must equal the provided value. */
        VALUE_EQUAL(Keyword.IFEQ),
        /** The current value must not equal the provided value. */
        VALUE_NOT_EQUAL(Keyword.IFNE);

        private final Keyword keyword;

        Condition(Keyword keyword) {
            this.keyword = keyword;
        }

        /**
         * Returns the protocol keyword emitted for this condition.
         *
         * @return the protocol keyword
         */
        public Keyword getKeyword() {
            return keyword;
        }
    }

    private final Condition condition;
    private final Object payload; // String or byte[]

    private CompareCondition(Condition condition, Object payload) {
        if (payload == null) {
            throw new IllegalArgumentException("value must not be null");
        }
        this.condition = condition;
        this.payload = payload;
    }

    /**
     * Creates a condition that matches when the current value equals {@code value}.
     *
     * @param value the value to compare against
     * @return the compare condition
     */
    public static CompareCondition valueEq(String value) {
        return new CompareCondition(Condition.VALUE_EQUAL, value);
    }

    /**
     * Creates a condition that matches when the current value does not equal {@code value}.
     *
     * @param value the value to compare against
     * @return the compare condition
     */
    public static CompareCondition valueNe(String value) {
        return new CompareCondition(Condition.VALUE_NOT_EQUAL, value);
    }

    /**
     * Creates a condition that matches when the current value equals {@code value}.
     *
     * @param value the value to compare against
     * @return the compare condition
     */
    public static CompareCondition valueEq(byte[] value) {
        return new CompareCondition(Condition.VALUE_EQUAL, value);
    }

    /**
     * Creates a condition that matches when the current value does not equal {@code value}.
     *
     * @param value the value to compare against
     * @return the compare condition
     */
    public static CompareCondition valueNe(byte[] value) {
        return new CompareCondition(Condition.VALUE_NOT_EQUAL, value);
    }

    /**
     * Returns the kind of this condition.
     *
     * @return the condition kind
     */
    public Condition getCondition() {
        return condition;
    }

    /**
     * Returns the payload for this condition.
     *
     * @return the payload, either a {@link String} or a {@code byte[]}
     */
    public Object getPayload() {
        return payload;
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (o == null || getClass() != o.getClass()) return false;
        CompareCondition that = (CompareCondition) o;
        if (condition != that.condition) return false;
        if (payload instanceof byte[] && that.payload instanceof byte[]) {
            return Arrays.equals((byte[]) payload, (byte[]) that.payload);
        }
        return Objects.equals(payload, that.payload);
    }

    @Override
    public int hashCode() {
        int result = Objects.hash(condition);
        if (payload instanceof byte[]) {
            result = 31 * result + Arrays.hashCode((byte[]) payload);
        } else {
            result = 31 * result + Objects.hashCode(payload);
        }
        return result;
    }

    @Override
    public String toString() {
        return "CompareCondition{condition=" + condition + ", payload=" + payload + '}';
    }
}
