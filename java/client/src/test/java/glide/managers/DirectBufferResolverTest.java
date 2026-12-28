/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.managers;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.models.GlideString;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.math.BigInteger;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.LinkedHashMap;
import org.junit.jupiter.api.Test;

public class DirectBufferResolverTest {

    @Test
    void deserializeByteBufferArray_handlesBooleanDoubleAndBigNumberMarkers() throws Exception {
        String bigNumberText = "1234567890123456789012345678901234567890";
        byte[] bigNumberBytes = bigNumberText.getBytes(StandardCharsets.UTF_8);

        ByteBuffer buffer =
                ByteBuffer.allocate(1 + 4 + (1 + 1) + (1 + 8) + (1 + 4 + bigNumberBytes.length) + (1 + 4))
                        .order(ByteOrder.BIG_ENDIAN);

        buffer.put((byte) '*');
        buffer.putInt(4);

        buffer.put((byte) '?');
        buffer.put((byte) 1);

        buffer.put((byte) ',');
        buffer.putDouble(42.25d);

        buffer.put((byte) '(');
        buffer.putInt(bigNumberBytes.length);
        buffer.put(bigNumberBytes);

        buffer.put((byte) '$');
        buffer.putInt(-1);

        buffer.flip();

        Object[] decoded = deserializeByteBufferArray(buffer, false);

        assertEquals(4, decoded.length);
        assertEquals(Boolean.TRUE, decoded[0]);
        assertTrue(decoded[1] instanceof Double);
        assertEquals(42.25d, (Double) decoded[1]);
        assertEquals(new BigInteger(bigNumberText), decoded[2]);
        assertNull(decoded[3]);
    }

    // ==================== Array Bounds Checking Tests ====================

    @Test
    void deserializeByteBufferArray_rejectsNegativeCount() {
        ByteBuffer buffer = ByteBuffer.allocate(5).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '*');
        buffer.putInt(-1);
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferArray(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("negative array count"));
    }

    @Test
    void deserializeByteBufferArray_rejectsTooSmallBuffer() {
        ByteBuffer buffer = ByteBuffer.allocate(3).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '*');
        buffer.putShort((short) 0); // Only 2 bytes instead of 4
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferArray(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Buffer too small"));
    }

    @Test
    void deserializeByteBufferArray_rejectsBulkStringLengthExceedingBuffer() {
        ByteBuffer buffer = ByteBuffer.allocate(10).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '*');
        buffer.putInt(1); // 1 element
        buffer.put((byte) '$'); // bulk string
        buffer.putInt(1000); // claims 1000 bytes but buffer only has a few
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferArray(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("exceeds buffer remaining"));
    }

    @Test
    void deserializeByteBufferArray_rejectsNegativeBulkStringLength() {
        ByteBuffer buffer = ByteBuffer.allocate(10).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '*');
        buffer.putInt(1); // 1 element
        buffer.put((byte) '$'); // bulk string
        buffer.putInt(-5); // negative but not -1 (which means null)
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferArray(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Invalid negative bulk string length"));
    }

    @Test
    void deserializeByteBufferArray_rejectsBufferUnderflowOnTypeMarker() {
        ByteBuffer buffer = ByteBuffer.allocate(5).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '*');
        buffer.putInt(1); // claims 1 element but no data follows
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferArray(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("type marker"));
    }

    // ==================== Map Bounds Checking Tests ====================

    @Test
    void deserializeByteBufferMap_rejectsNegativeCount() {
        ByteBuffer buffer = ByteBuffer.allocate(5).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putInt(-1);
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferMap(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("negative map count"));
    }

    @Test
    void deserializeByteBufferMap_rejectsTooSmallBuffer() {
        ByteBuffer buffer = ByteBuffer.allocate(3).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putShort((short) 0); // Only 2 bytes instead of 4
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferMap(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Buffer too small"));
    }

    @Test
    void deserializeByteBufferMap_rejectsKeyLengthExceedingBuffer() {
        ByteBuffer buffer = ByteBuffer.allocate(9).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putInt(1); // 1 entry
        buffer.putInt(1000); // key length claims 1000 bytes
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferMap(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Key length"));
        assertTrue(ex.getCause().getMessage().contains("exceeds buffer remaining"));
    }

    @Test
    void deserializeByteBufferMap_rejectsNegativeKeyLength() {
        ByteBuffer buffer = ByteBuffer.allocate(9).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putInt(1); // 1 entry
        buffer.putInt(-5); // negative key length
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferMap(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Invalid negative key length"));
    }

    @Test
    void deserializeByteBufferMap_rejectsValueLengthExceedingBuffer() {
        ByteBuffer buffer = ByteBuffer.allocate(16).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putInt(1); // 1 entry
        buffer.putInt(3); // key length = 3
        buffer.put("key".getBytes(StandardCharsets.UTF_8));
        buffer.putInt(1000); // value length claims 1000 bytes
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferMap(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Value length"));
        assertTrue(ex.getCause().getMessage().contains("exceeds buffer remaining"));
    }

    @Test
    void deserializeByteBufferMap_rejectsNegativeValueLength() {
        ByteBuffer buffer = ByteBuffer.allocate(16).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putInt(1); // 1 entry
        buffer.putInt(3); // key length = 3
        buffer.put("key".getBytes(StandardCharsets.UTF_8));
        buffer.putInt(-5); // negative value length
        buffer.flip();

        InvocationTargetException ex =
                assertThrows(
                        InvocationTargetException.class, () -> deserializeByteBufferMap(buffer, false));
        assertTrue(ex.getCause() instanceof IllegalArgumentException);
        assertTrue(ex.getCause().getMessage().contains("Invalid negative value length"));
    }

    @Test
    void deserializeByteBufferMap_validMapDeserializesCorrectly() throws Exception {
        ByteBuffer buffer = ByteBuffer.allocate(50).order(ByteOrder.BIG_ENDIAN);
        buffer.put((byte) '%');
        buffer.putInt(2); // 2 entries

        // Entry 1: "key1" -> "val1"
        buffer.putInt(4);
        buffer.put("key1".getBytes(StandardCharsets.UTF_8));
        buffer.putInt(4);
        buffer.put("val1".getBytes(StandardCharsets.UTF_8));

        // Entry 2: "key2" -> "val2"
        buffer.putInt(4);
        buffer.put("key2".getBytes(StandardCharsets.UTF_8));
        buffer.putInt(4);
        buffer.put("val2".getBytes(StandardCharsets.UTF_8));

        buffer.flip();

        LinkedHashMap<Object, Object> map = deserializeByteBufferMap(buffer, true);

        assertEquals(2, map.size());
        assertEquals("val1", map.get("key1"));
        assertEquals("val2", map.get("key2"));
    }

    // ==================== Heap ByteBuffer.wrap() Normalization Tests ====================

    @Test
    void normalizeDirectBuffer_decodesWrappedBulkStringUtf8AndBinary() {
        byte[] payload = "hello-valkey-🔥".getBytes(StandardCharsets.UTF_8);
        ByteBuffer wrapped = ByteBuffer.wrap("$hello-valkey-🔥".getBytes(StandardCharsets.UTF_8));

        Object utf8 = DirectBufferResolver.normalizeDirectBuffer(wrapped, true);
        assertEquals("hello-valkey-🔥", utf8);

        Object binary = DirectBufferResolver.normalizeDirectBuffer(wrapped, false);
        GlideString gs = assertInstanceOf(GlideString.class, binary);
        assertArrayEquals(payload, gs.getBytes());
    }

    @Test
    void normalizeDirectBuffer_decodesSlicedHeapAndDirectBulkBuffers() {
        byte[] backing = "prefix-$slice-suffix".getBytes(StandardCharsets.UTF_8);
        ByteBuffer slice = ByteBuffer.wrap(backing, 7, 6).slice();
        assertEquals("slice", DirectBufferResolver.normalizeDirectBuffer(slice, true));
        GlideString sliceGs =
                assertInstanceOf(
                        GlideString.class, DirectBufferResolver.normalizeDirectBuffer(slice, false));
        assertArrayEquals("slice".getBytes(StandardCharsets.UTF_8), sliceGs.getBytes());

        byte[] directBytes = "direct-payload".getBytes(StandardCharsets.UTF_8);
        ByteBuffer direct = ByteBuffer.allocateDirect(1 + directBytes.length);
        direct.put((byte) '$').put(directBytes).flip();
        assertEquals("direct-payload", DirectBufferResolver.normalizeDirectBuffer(direct, true));
        GlideString directGs =
                assertInstanceOf(
                        GlideString.class, DirectBufferResolver.normalizeDirectBuffer(direct, false));
        assertArrayEquals(directBytes, directGs.getBytes());
    }

    @Test
    void normalizeDirectBuffer_rejectsUntaggedBuffer() {
        ByteBuffer untagged = ByteBuffer.wrap("plain".getBytes(StandardCharsets.UTF_8));
        IllegalArgumentException ex =
                assertThrows(
                        IllegalArgumentException.class,
                        () -> DirectBufferResolver.normalizeDirectBuffer(untagged, true));
        assertTrue(ex.getMessage().contains("Unknown response buffer marker"));
    }

    @Test
    void normalizeDirectBuffer_decodesWrappedSerializedArray() {
        byte[] itemBytes = "elem".getBytes(StandardCharsets.UTF_8);
        ByteBuffer staging =
                ByteBuffer.allocate(1 + 4 + (1 + 4 + itemBytes.length) + (1 + 8))
                        .order(ByteOrder.BIG_ENDIAN);
        staging.put((byte) '*');
        staging.putInt(2);
        staging.put((byte) '$');
        staging.putInt(itemBytes.length);
        staging.put(itemBytes);
        staging.put((byte) ':');
        staging.putLong(42L);

        ByteBuffer wrapped = ByteBuffer.wrap(staging.array());
        Object[] utf8 =
                assertInstanceOf(Object[].class, DirectBufferResolver.normalizeDirectBuffer(wrapped, true));
        assertEquals(2, utf8.length);
        assertEquals("elem", utf8[0]);
        assertEquals(42L, utf8[1]);

        Object[] binary =
                assertInstanceOf(
                        Object[].class, DirectBufferResolver.normalizeDirectBuffer(wrapped, false));
        assertEquals(2, binary.length);
        assertArrayEquals(itemBytes, assertInstanceOf(GlideString.class, binary[0]).getBytes());
        assertEquals(42L, binary[1]);
    }

    @Test
    void normalizeDirectBuffer_decodesWrappedSerializedMap() {
        byte[] keyBytes = "k1".getBytes(StandardCharsets.UTF_8);
        byte[] valBytes = "v1".getBytes(StandardCharsets.UTF_8);
        ByteBuffer staging =
                ByteBuffer.allocate(1 + 4 + 4 + keyBytes.length + 4 + valBytes.length)
                        .order(ByteOrder.BIG_ENDIAN);
        staging.put((byte) '%');
        staging.putInt(1);
        staging.putInt(keyBytes.length);
        staging.put(keyBytes);
        staging.putInt(valBytes.length);
        staging.put(valBytes);

        ByteBuffer wrapped = ByteBuffer.wrap(staging.array());
        @SuppressWarnings("unchecked")
        LinkedHashMap<Object, Object> utf8 =
                assertInstanceOf(
                        LinkedHashMap.class, DirectBufferResolver.normalizeDirectBuffer(wrapped, true));
        assertEquals(1, utf8.size());
        assertEquals("v1", utf8.get("k1"));

        @SuppressWarnings("unchecked")
        LinkedHashMap<Object, Object> binary =
                assertInstanceOf(
                        LinkedHashMap.class, DirectBufferResolver.normalizeDirectBuffer(wrapped, false));
        assertEquals(1, binary.size());
        assertEquals(GlideString.gs(valBytes), binary.get(GlideString.gs(keyBytes)));
    }

    // ==================== Helper Methods ====================

    private Object[] deserializeByteBufferArray(ByteBuffer buffer, boolean expectUtf8Response)
            throws Exception {
        Method method =
                DirectBufferResolver.class.getDeclaredMethod(
                        "deserializeByteBufferArray", ByteBuffer.class, boolean.class);
        method.setAccessible(true);
        return (Object[]) method.invoke(null, buffer, expectUtf8Response);
    }

    @SuppressWarnings("unchecked")
    private LinkedHashMap<Object, Object> deserializeByteBufferMap(
            ByteBuffer buffer, boolean expectUtf8Response) throws Exception {
        Method method =
                DirectBufferResolver.class.getDeclaredMethod(
                        "deserializeByteBufferMap", ByteBuffer.class, boolean.class);
        method.setAccessible(true);
        return (LinkedHashMap<Object, Object>) method.invoke(null, buffer, expectUtf8Response);
    }
}
