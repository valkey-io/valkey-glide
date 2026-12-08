/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.commands.FT;

import static glide.api.models.GlideString.gs;
import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import glide.api.models.commands.FT.FTCreateOptions.NumericField;
import glide.api.models.commands.FT.FTCreateOptions.TagField;
import glide.api.models.commands.FT.FTCreateOptions.TextField;
import java.util.Arrays;
import org.junit.jupiter.api.Test;

/** Argv-serialization tests for the {@code FT.CREATE} field types. */
public class FTCreateFieldSerializationTest {

    @Test
    public void testTextField_threeBooleanConstructorEmitsNoWeightOrSortable() {
        assertArrayEquals(new String[] {"TEXT"}, new TextField(false, false, false).toArgs());
        assertArrayEquals(new String[] {"TEXT", "NOSTEM"}, new TextField(true, false, false).toArgs());
        assertArrayEquals(
                new String[] {"TEXT", "WITHSUFFIXTRIE"}, new TextField(false, true, false).toArgs());
        assertArrayEquals(
                new String[] {"TEXT", "NOSUFFIXTRIE"}, new TextField(false, false, true).toArgs());
        assertThrows(IllegalArgumentException.class, () -> new TextField(false, true, true).toArgs());
    }

    @Test
    @SuppressWarnings("deprecation")
    public void testDeprecatedFieldConstructorsStillEmitWeightAndSortable() {
        assertArrayEquals(
                new String[] {"TEXT", "NOSTEM", "WEIGHT", "2.0", "WITHSUFFIXTRIE", "SORTABLE"},
                new TextField(true, 2.0, true, false, true).toArgs());
        assertArrayEquals(new String[] {"NUMERIC", "SORTABLE"}, new NumericField(true).toArgs());
        assertArrayEquals(
                new String[] {"TAG", "CASESENSITIVE", "SORTABLE"}, new TagField(true, true).toArgs());
        assertArrayEquals(
                new String[] {"TAG", "SEPARATOR", ";", "SORTABLE"},
                new TagField(';', false, true).toArgs());
    }

    @Test
    @SuppressWarnings("deprecation")
    public void testDeprecatedWithOffsetsStillEmitted() {
        assertTrue(
                Arrays.asList(FTCreateOptions.builder().withOffsets(true).build().toArgs())
                        .contains(gs("WITHOFFSETS")));
    }
}
