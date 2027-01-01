/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.configuration;

import edu.umd.cs.findbugs.annotations.SuppressFBWarnings;
import glide.api.models.GlideString;
import glide.api.models.exceptions.RequestException;
import lombok.Getter;
import lombok.NonNull;
import lombok.RequiredArgsConstructor;

/** Request routing configuration. */
public class RequestRoutingConfiguration {

    /**
     * Basic interface. Please use one of the following implementations:
     *
     * <ul>
     *   <li>{@link SimpleMultiNodeRoute}
     *   <li>{@link SimpleSingleNodeRoute}
     *   <li>{@link SlotIdRoute}
     *   <li>{@link SlotKeyRoute}
     *   <li>{@link ByAddressRoute}
     * </ul>
     */
    public interface Route {}

    /** A route that addresses single node. */
    public interface SingleNodeRoute extends Route {}

    /** A route that addresses multiple nodes. */
    public interface MultiNodeRoute extends Route {}

    @RequiredArgsConstructor
    @Getter
    public enum SimpleSingleNodeRoute implements SingleNodeRoute {
        /**
         * Route request to a random node.<br>
         * <b>Warning</b><br>
         * Don't use it with write commands, because they could be randomly routed to a replica (RO)
         * node and fail.
         */
        RANDOM(2);

        private final int ordinal;
    }

    @RequiredArgsConstructor
    @Getter
    public enum SimpleMultiNodeRoute implements MultiNodeRoute {
        /**
         * Route request to all nodes. <b>Warning</b><br>
         * Don't use it with write commands, they could be routed to a replica (RO) node and fail.
         */
        ALL_NODES(0),
        /** Route request to all primary nodes. */
        ALL_PRIMARIES(1);

        private final int ordinal;
    }

    /** Defines type of the node being addressed. */
    public enum SlotType {
        /** Address a primary node. */
        PRIMARY,
        /** Address a replica node. */
        REPLICA,
    }

    /**
     * Request routing configuration overrides the {@link ReadFrom} connection configuration.<br>
     * If {@link SlotType#REPLICA} is used, the request will be routed to a replica, even if the
     * strategy is {@link ReadFrom#PRIMARY}.
     */
    @Getter
    public static class SlotIdRoute implements SingleNodeRoute {
        private final int slotId;

        private final SlotType slotType;

        /**
         * Create a route using a slot ID and a slot type.
         *
         * @param slotId Slot number. There are 16384 slots in a Valkey cluster, and each shard manages
         *     a slot range. A slot ID outside 0 to 16383 fails the request with a {@link
         *     RequestException}. Unless the slot is known, it's better to route using {@link
         *     SlotType#PRIMARY}.
         * @param slotType Defines the type of the node being addressed.
         */
        public SlotIdRoute(int slotId, SlotType slotType) {
            this.slotId = slotId;
            this.slotType = slotType;
        }
    }

    /**
     * Request routing configuration overrides the {@link ReadFrom} connection configuration.<br>
     * If {@link SlotType#REPLICA} is used, the request will be routed to a replica, even if the
     * strategy is {@link ReadFrom#PRIMARY}.
     */
    public static class SlotKeyRoute implements SingleNodeRoute {
        private final GlideString slotKey;

        @Getter private final SlotType slotType;

        /**
         * Create a route using a slot key and a slot type.
         *
         * @param slotKey The request will be sent to nodes managing this key.
         * @param slotType Defines the type of the node being addressed.
         */
        @SuppressFBWarnings(
                value = "CT_CONSTRUCTOR_THROW",
                justification = "Constructor rejects a null slot key before the route is used")
        public SlotKeyRoute(@NonNull String slotKey, SlotType slotType) {
            this(slotKey == null ? null : GlideString.of(slotKey), slotType);
        }

        /**
         * Create a route using a binary slot key and a slot type. The key may hold any bytes, including
         * ones that are not valid UTF-8.
         *
         * @param slotKey The request will be sent to nodes managing this key.
         * @param slotType Defines the type of the node being addressed.
         */
        @SuppressFBWarnings(
                value = "CT_CONSTRUCTOR_THROW",
                justification = "Constructor rejects a null slot key before the route is used")
        public SlotKeyRoute(@NonNull GlideString slotKey, SlotType slotType) {
            this.slotKey = slotKey;
            this.slotType = slotType;
        }

        /**
         * @return The slot key as a <code>String</code>. Use {@link #getBinarySlotKey()} for a key that
         *     is not valid UTF-8.
         */
        public String getSlotKey() {
            return slotKey.getString();
        }

        /**
         * @return The slot key as a {@link GlideString}.
         */
        public GlideString getBinarySlotKey() {
            return slotKey;
        }
    }

    /** Routes a request to a node by its address. */
    @Getter
    public static class ByAddressRoute implements SingleNodeRoute {
        private final String host;

        private final int port;

        /**
         * Create a route using hostname/address and port.
         *
         * @param host The endpoint of the node. If <code>port</code> is not provided, should be in the
         *     <code>"address:port"</code> format, where <code>address</code> is the preferred endpoint
         *     as shown in the output of the <code>CLUSTER SHARDS</code> command.
         * @param port The port to access the node. If port is not provided, <code>host</code> is
         *     assumed to be in the format <code>"address:port"</code>.
         */
        @SuppressFBWarnings(
                value = "CT_CONSTRUCTOR_THROW",
                justification = "Constructor validates input and throws immediately on malformed address")
        public ByAddressRoute(@NonNull String host, int port) {
            this.host = host;
            this.port = port;
        }

        /** Create a route using address string formatted as <code>"address:port"</code>. */
        @SuppressFBWarnings(
                value = "CT_CONSTRUCTOR_THROW",
                justification = "Constructor parses string and fails fast on invalid port format")
        public ByAddressRoute(@NonNull String host) {
            String[] split = host.split(":");
            if (split.length < 2) {
                throw new RequestException(
                        "No port provided, and host is not in the expected format 'hostname:port'. Received: "
                                + host);
            }

            this.host = split[0];

            try {
                this.port = Integer.parseInt(split[1]);
            } catch (NumberFormatException e) {
                throw new RequestException("Port must be a valid integer. Received: " + split[1]);
            }
        }
    }
}
