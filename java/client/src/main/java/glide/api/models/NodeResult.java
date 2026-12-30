/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models;

import glide.api.models.exceptions.CircuitBreakerException;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.ConfigurationError;
import glide.api.models.exceptions.ConnectionException;
import glide.api.models.exceptions.ExecAbortException;
import glide.api.models.exceptions.GlideException;
import glide.api.models.exceptions.RequestException;
import glide.api.models.exceptions.TimeoutException;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.function.Function;

/**
 * One node's entry in the results of a cluster command sent with partial results, such as {@link
 * glide.api.commands.ServerManagementClusterCommands#infoWithPartialResults()}. It is either a
 * {@link Reply} or a {@link Failure}.
 *
 * <p>The class stays closed to these two cases. It will be sealed once the client's minimum Java
 * version is 17. Kinds of error are told apart by the {@link GlideException} subclass, never by new
 * cases.
 */
public abstract class NodeResult {
    private NodeResult() {}

    /** A node that answered. */
    public static final class Reply extends NodeResult {
        private final String reply;

        private Reply(String reply) {
            this.reply = reply;
        }

        /** Gets the node's reply. */
        public String reply() {
            return reply;
        }
    }

    /** A node that failed. */
    public static final class Failure extends NodeResult {
        private final GlideException error;

        private Failure(GlideException error) {
            this.error = error;
        }

        /** Gets the node's error. */
        public GlideException error() {
            return error;
        }
    }

    /**
     * Converts a map from each node address to its reply or its error into a map from each node
     * address to its {@link NodeResult}, in the same order.
     *
     * @throws IllegalStateException if a value is neither a <code>String</code> nor a {@link
     *     GlideException}.
     */
    public static Map<String, NodeResult> ofMultiValue(Map<String, Object> nodes) {
        Map<String, NodeResult> results = new LinkedHashMap<>();
        for (Map.Entry<String, Object> node : nodes.entrySet()) {
            Object value = node.getValue();
            if (value instanceof String) {
                results.put(node.getKey(), new Reply((String) value));
            } else if (value instanceof GlideException) {
                results.put(node.getKey(), new Failure((GlideException) value));
            } else {
                throw new IllegalStateException(
                        "Unexpected partial result for node " + node.getKey() + ": " + value);
            }
        }
        return Collections.unmodifiableMap(results);
    }

    /** Whether the node failed. */
    public boolean isError() {
        return this instanceof Failure;
    }

    /**
     * Gets the node's reply.
     *
     * @throws GlideException if the node failed: a new exception of the same class as {@link
     *     #getError()}, thrown from this call and caused by that error.
     */
    public String getReply() {
        if (this instanceof Failure) {
            throw rethrown(((Failure) this).error);
        }
        return ((Reply) this).reply;
    }

    /** Gets the node's error, or <code>null</code> if the node replied. */
    public GlideException getError() {
        return this instanceof Failure ? ((Failure) this).error : null;
    }

    /**
     * Applies <code>reply</code> to the node's reply, or <code>failure</code> to the node's error.
     */
    public <R> R match(
            Function<? super String, ? extends R> reply,
            Function<? super GlideException, ? extends R> failure) {
        return this instanceof Failure
                ? failure.apply(((Failure) this).error)
                : reply.apply(((Reply) this).reply);
    }

    /**
     * A copy of <code>error</code>, of the same class, whose stack trace starts at the caller and
     * whose cause is <code>error</code>. An unknown class is returned as is, so its type is kept.
     */
    private static GlideException rethrown(GlideException error) {
        Class<?> type = error.getClass();
        String message = error.getMessage();
        GlideException copy;
        if (type == TimeoutException.class) {
            copy = new TimeoutException(message);
        } else if (type == ConnectionException.class) {
            copy = new ConnectionException(message);
        } else if (type == RequestException.class) {
            copy = new RequestException(message);
        } else if (type == ClosingException.class) {
            copy = new ClosingException(message);
        } else if (type == ExecAbortException.class) {
            copy = new ExecAbortException(message);
        } else if (type == CircuitBreakerException.class) {
            copy = new CircuitBreakerException(message);
        } else if (type == ConfigurationError.class) {
            copy = new ConfigurationError(message);
        } else if (type == GlideException.class) {
            copy = new GlideException(message);
        } else {
            return error;
        }
        copy.initCause(error);
        return copy;
    }
}
