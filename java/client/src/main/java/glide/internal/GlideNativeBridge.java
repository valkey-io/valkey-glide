/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.internal;

import glide.api.logging.Logger;
import glide.api.models.configuration.AddressResolver;
import glide.api.models.configuration.GlideCredentialProvider;
import glide.ffi.resolvers.NativeUtils;

/**
 * Native bridge for the Valkey client. Methods expose a handle-based API for safe cross-language
 * operations.
 */
public class GlideNativeBridge {

    // Load native library
    static {
        try {
            NativeUtils.loadGlideLib();
        } catch (Exception e) {
            Logger.log(
                    Logger.Level.ERROR,
                    "GlideNativeBridge",
                    "Failed to load native library: " + e.getMessage());
            throw new RuntimeException("Failed to load native library", e);
        }
    }

    /**
     * Create a new native client instance.
     *
     * <p>If an AddressResolver is provided, it will be stored as a global reference on the native
     * side to prevent garbage collection while the client is alive. The resolver will be called from
     * any thread when address resolution is needed.
     *
     * <p>If a GlideCredentialProvider is provided, it will be stored as a global reference on the
     * native side and invoked whenever a new IAM token needs to be signed. When {@code null}, the
     * default AWS credential chain (environment variables, {@code ~/.aws/credentials}, EC2/ECS
     * metadata service, etc.) is used instead.
     *
     * @param connectionRequestBytes Protobuf-encoded ConnectionRequest
     * @param addressResolver The address resolver callback, or null if not needed
     * @param credentialsProvider Custom IAM credentials provider, or null to use default chain
     * @return Native client handle, or 0 on failure
     */
    public static native long createClient(
            byte[] connectionRequestBytes,
            AddressResolver addressResolver,
            GlideCredentialProvider credentialsProvider);

    /** Creates the per-client Java executor used by the native IAM callback. */
    static CredentialsProviderInvoker createCredentialsProviderInvoker(
            GlideCredentialProvider credentialsProvider) {
        return new CredentialsProviderInvoker(credentialsProvider);
    }

    /**
     * Execute a single command asynchronously, passing parameters directly via JNI.
     *
     * @param allowPartialResults when true, a command sent to several nodes returns each node's reply
     *     or error instead of failing on the first node error
     */
    public static native void executeCommandAsync(
            long clientPtr,
            long callbackId,
            int requestType,
            byte[][] args,
            boolean hasRoute,
            int routeType,
            String routeParam,
            boolean expectUtf8Response,
            boolean allowPartialResults,
            long spanPtr);

    /**
     * Execute a batch of commands asynchronously, passing parameters directly via JNI.
     *
     * @param requestTypes array of request type integers, one per command
     * @param args 3D byte array: args[cmdIndex][argIndex] = byte[] argument
     * @param isAtomic whether this is a transaction (atomic) or pipeline
     * @param raiseOnError whether to raise on individual command errors
     * @param timeout batch timeout in ms (0 = no timeout)
     * @param retryServerError whether to retry on server errors
     * @param retryConnectionError whether to retry on connection errors
     * @param hasRoute whether routing is specified
     * @param routeType route type int
     * @param routeParam route parameter string
     */
    public static native void executeBatchAsync(
            long clientPtr,
            long callbackId,
            int[] requestTypes,
            byte[][][] args,
            boolean isAtomic,
            boolean raiseOnError,
            int timeout,
            boolean retryServerError,
            boolean retryConnectionError,
            boolean hasRoute,
            int routeType,
            String routeParam,
            boolean expectUtf8Response,
            long spanPtr);

    /** Update the connection password with optional immediate authentication. */
    public static native void updateConnectionPassword(
            long clientPtr, String password, boolean immediateAuth, long callbackId);

    /** Refresh the IAM authentication token. */
    public static native void refreshIamToken(long clientPtr, long callbackId);

    /** Check if the native client is connected */
    public static native boolean isConnected(long clientPtr);

    /** Answer GET from the client-side cache; null means send the command */
    public static native byte[] tryGetCached(long clientPtr, byte[] key, boolean requireUtf8);

    /** Get client information from native layer */
    public static native String getClientInfo(long clientPtr);

    /** Close and release a native client */
    public static native void closeClient(long clientPtr);

    /**
     * Execute script asynchronously using glide-core's invoke_script, or invoke_script_read_only
     * (EVALSHA_RO) when readOnly is set
     */
    public static native void executeScriptAsync(
            long clientPtr,
            long callbackId,
            String hash,
            byte[][] keys,
            byte[][] args,
            boolean hasRoute,
            int routeType,
            String routeParam,
            boolean expectUtf8Response,
            boolean readOnly);

    /** Get glide-core default connection timeout in milliseconds */
    public static native long getGlideCoreDefaultConnectionTimeoutMs();

    /** Get glide-core default request timeout in milliseconds */
    public static native long getGlideCoreDefaultRequestTimeoutMs();

    /** Get glide-core default maximum inflight requests limit */
    public static native int getGlideCoreDefaultMaxInflightRequests();

    /** Execute cluster scan command asynchronously */
    public static native void executeClusterScanAsync(
            long clientPtr,
            String cursorId,
            String matchPattern,
            long count,
            String objectType,
            boolean expectUtf8Response,
            long callbackId);

    /** Mark a callback as timed out on the native side. */
    public static native void markTimedOut(long callbackId);

    /** Get cache metrics */
    public static native void getCacheMetrics(long clientPtr, long callbackId, int metricsType);

    /** Create a MONITOR client; returns a native monitor ID, or 0 on failure. */
    public static native long createMonitorClient(
            byte[] connectionRequestBytes, MonitorCallback callback);

    /** Close a MONITOR client by the ID returned from {@link #createMonitorClient}. */
    public static native void closeMonitorClient(long monitorId);
}
