/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.configuration;

import static org.junit.jupiter.api.Assertions.assertThrows;

import glide.api.models.GlideString;
import glide.api.models.configuration.RequestRoutingConfiguration.SlotKeyRoute;
import glide.api.models.configuration.RequestRoutingConfiguration.SlotType;
import org.junit.jupiter.api.Test;

public class RequestRoutingConfigurationTest {

    @Test
    public void slot_key_route_rejects_a_null_key() {
        // The native layer reads a missing route parameter as a multi-node route.
        assertThrows(
                NullPointerException.class, () -> new SlotKeyRoute((String) null, SlotType.PRIMARY));
    }

    @Test
    public void binary_slot_key_route_rejects_a_null_key() {
        assertThrows(
                NullPointerException.class, () -> new SlotKeyRoute((GlideString) null, SlotType.PRIMARY));
    }
}
