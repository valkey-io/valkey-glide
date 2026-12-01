/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis;

import static glide.api.models.GlideString.gs;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import glide.api.models.GlideString;
import org.junit.jupiter.api.Test;
import redis.clients.jedis.util.CompareCondition;

class CompareConditionConversionTest {

    private static GlideString[] args(CompareCondition condition) {
        return AbstractGlideJedis.convertCompareConditionToDelexOptions(condition).toArgs();
    }

    @Test
    void stringConditionsMapToDelexArgs() {
        assertArrayEquals(
                new GlideString[] {gs("IFEQ"), gs("value")}, args(CompareCondition.valueEq("value")));
        assertArrayEquals(
                new GlideString[] {gs("IFNE"), gs("value")}, args(CompareCondition.valueNe("value")));
    }

    @Test
    void binaryConditionsKeepRawBytes() {
        byte[] raw = {(byte) 0xFF, (byte) 0xFE, 0x00, (byte) 0x80};
        assertArrayEquals(new GlideString[] {gs("IFEQ"), gs(raw)}, args(CompareCondition.valueEq(raw)));
        assertArrayEquals(new GlideString[] {gs("IFNE"), gs(raw)}, args(CompareCondition.valueNe(raw)));
    }

    @Test
    void nullsAreRejected() {
        assertThrows(IllegalArgumentException.class, () -> args(null));
        assertThrows(IllegalArgumentException.class, () -> CompareCondition.valueEq((String) null));
        assertThrows(IllegalArgumentException.class, () -> CompareCondition.valueNe((byte[]) null));
    }
}
