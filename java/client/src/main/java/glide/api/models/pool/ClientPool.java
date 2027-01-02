/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package glide.api.models.pool;

import glide.api.GlideClient;
import glide.api.GlideClusterClient;
import glide.api.models.configuration.BaseClientConfiguration;
import glide.api.models.configuration.GlideClientConfiguration;
import glide.api.models.configuration.GlideClusterClientConfiguration;
import glide.api.models.configuration.ServerCredentials;
import glide.api.models.exceptions.ClosingException;
import glide.api.models.exceptions.TimeoutException;
import glide.ffi.resolvers.GlidePoolResolver;
import glide.internal.GlideNativeBridge;
import glide.managers.ConnectionManager;
import java.time.Duration;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Client-instance pool backed by the shared Rust core.
 *
 * <p>Callers borrow a client via {@link #acquire()}, use it for commands, and return it via {@link
 * #release(long)}. The pool handles creation, LIFO reuse, bounded size, and background client
 * creation.
 *
 * <p>Usage:
 *
 * <pre>{@code
 * ClientPoolConfig config = ClientPoolConfig.builder()
 *     .maxSize(10)
 *     .minIdle(2)
 *     .clientConfig(GlideClientConfiguration.builder()
 *         .address(NodeAddress.builder().host("localhost").port(6379).build())
 *         .build())
 *     .build();
 *
 * ClientPool pool = ClientPool.create(config);
 * try (PooledGlideClient client = pool.acquire().get()) {
 *     client.set("key", "value").get();
 * }
 * pool.close();
 * }</pre>
 */
public class ClientPool implements AutoCloseable {

    private static final int RUNNING = 0;
    private static final int CLOSED = 1;

    private final long poolId;
    private final ClientPoolConfig config;
    private final byte[] connectionRequestBytes;
    private final AtomicInteger state = new AtomicInteger(RUNNING);

    /** The client of each current borrow, by lease id. A borrow's client is never reused. */
    private final java.util.concurrent.ConcurrentHashMap<Long, GlideClient> borrows =
            new java.util.concurrent.ConcurrentHashMap<>();

    private ClientPool(long poolId, ClientPoolConfig config, byte[] connectionRequestBytes) {
        this.poolId = poolId;
        this.config = config;
        this.connectionRequestBytes = connectionRequestBytes;
    }

    /**
     * Create a new pool.
     *
     * @param config pool configuration
     * @return the pool (clients are created asynchronously in the background)
     */
    public static ClientPool create(ClientPoolConfig config) {
        config.validate();

        // Reject pubsub subscriptions — pool state reset doesn't UNSUBSCRIBE
        if (config.getClientConfig().getSubscriptionConfiguration() != null) {
            throw new IllegalArgumentException(
                    "Pool clients cannot have pubsub subscriptions configured. "
                            + "Use the main client's pubsub API instead.");
        }

        // Reject a custom IAM credentials provider — it is a Java callback handed to native per
        // client, and glidePoolCreate takes only the request bytes with no way to forward it. Failing
        // here beats silently falling back to the core's default AWS credential chain (a different
        // principal).
        ServerCredentials credentials = config.getClientConfig().getCredentials();
        if (credentials != null
                && credentials.getIamConfig() != null
                && credentials.getIamConfig().getCredentialsProvider() != null) {
            throw new IllegalArgumentException(
                    "Pool clients cannot use a custom IAM credentials provider. "
                            + "Configure IAM without a provider to use the default credential chain.");
        }

        // Reject a custom address resolver for the same reason: it is a Java callback forwarded to
        // native per client, and glidePoolCreate cannot receive it. The connectivity probe below runs
        // the resolver and could pass, but pooled connections would then use the untranslated address
        // and fail at runtime — so fail fast here instead.
        if (config.getClientConfig().getAddressResolver().isPresent()) {
            throw new IllegalArgumentException(
                    "Pool clients cannot use a custom address resolver. "
                            + "Resolve addresses before configuring the pool.");
        }

        // Ahead of the connectivity probe below, so a static-config mistake surfaces as a
        // ConfigurationError naming the real reason instead of a probe failure. The serializer below
        // delegates to ConnectionManager's shared builder, so a pooled request carries the same fields
        // a directly-created client's does.
        ConnectionManager.validateClientAz(config.getClientConfig());

        byte[] connectionRequestBytes = serializeConnectionRequest(config.getClientConfig());

        long poolId =
                GlidePoolResolver.glidePoolCreate(
                        config.getMaxSize(),
                        config.getMinIdle(),
                        config.getIdleTimeout().toMillis(),
                        config.getRequestTimeout().toMillis(),
                        config.getAbandonTimeout().toMillis(),
                        connectionRequestBytes);

        if (poolId == -1) throw new IllegalArgumentException("Invalid pool configuration");
        if (poolId < 0) throw new RuntimeException("Pool creation failed: " + poolId);

        ClientPool pool = new ClientPool(poolId, config, connectionRequestBytes);

        // Connectivity probe: create one client to validate the config eagerly.
        // If this fails, propagate the actual connection error (not a timeout).
        try {
            AutoCloseable probeClient;
            if (config.getClientConfig() instanceof GlideClusterClientConfiguration) {
                probeClient =
                        GlideClusterClient.createClient(
                                        (GlideClusterClientConfiguration) config.getClientConfig())
                                .get(10, TimeUnit.SECONDS);
            } else {
                probeClient =
                        GlideClient.createClient((GlideClientConfiguration) config.getClientConfig())
                                .get(10, TimeUnit.SECONDS);
            }
            probeClient.close();
        } catch (Exception e) {
            pool.close();
            throw new RuntimeException("Pool connectivity probe failed", e);
        }

        return pool;
    }

    /** Get the native pool handle. */
    public long getPoolId() {
        return poolId;
    }

    /**
     * Acquire a pooled client with default timeout. Returns a pool-aware wrapper that returns the
     * client to the pool on close() (try-with-resources safe).
     */
    public CompletableFuture<PooledGlideClient> acquire() {
        return acquire(config.getAcquireTimeout());
    }

    /**
     * Acquire a pooled client with custom timeout. Retries with exponential backoff.
     *
     * <p>The returned {@link PooledGlideClient} implements AutoCloseable — its close() returns the
     * client to the pool instead of destroying the native connection.
     *
     * <p>If no client is free within the timeout, the future fails with a {@link TimeoutException}
     * whose cause is a {@link java.util.concurrent.TimeoutException}.
     */
    public CompletableFuture<PooledGlideClient> acquire(Duration timeout) {
        CompletableFuture<PooledGlideClient> result = new CompletableFuture<>();
        if (state.get() != RUNNING) {
            result.completeExceptionally(new ClosingException("Pool is closed"));
            return result;
        }

        // cancel() on a supplyAsync future does not stop the supplier, so the caller gets its own
        // future and a client won after a cancel goes straight back.
        CompletableFuture.supplyAsync(
                        () -> {
                            long deadlineNanos = System.nanoTime() + timeout.toNanos();
                            long backoffMs = 1;

                            while (System.nanoTime() < deadlineNanos) {
                                if (result.isDone()) return null;
                                if (state.get() != RUNNING) {
                                    throw new RuntimeException(new ClosingException("Pool is closed"));
                                }

                                long leaseId = GlidePoolResolver.glidePoolTryAcquire(poolId);
                                if (leaseId >= 0) {
                                    // test_on_borrow: PING to verify connection health
                                    if (config.isTestOnBorrow()) {
                                        try {
                                            GlideClient client = getClient(leaseId);
                                            client.ping().get(2, java.util.concurrent.TimeUnit.SECONDS);
                                        } catch (Exception e) {
                                            // Dead connection — release and retry
                                            release(leaseId);
                                            continue;
                                        }
                                    }
                                    return new PooledGlideClient(getClient(leaseId), ClientPool.this, leaseId);
                                }
                                if (leaseId == -2) throw new RuntimeException("Pool was destroyed");

                                long remainingMs = (deadlineNanos - System.nanoTime()) / 1_000_000;
                                long sleepMs = Math.min(backoffMs, Math.max(remainingMs, 0));
                                if (sleepMs <= 0) break;
                                try {
                                    Thread.sleep(sleepMs);
                                } catch (InterruptedException e) {
                                    Thread.currentThread().interrupt();
                                    throw new RuntimeException("Acquire interrupted", e);
                                }
                                backoffMs = Math.min(backoffMs * 2, 50);
                            }

                            java.util.concurrent.TimeoutException cause =
                                    new java.util.concurrent.TimeoutException(
                                            "Pool exhausted: could not acquire within " + timeout);
                            // getMessage() is the cause's toString(), as for a
                            // RuntimeException that wraps the cause.
                            TimeoutException exhausted = new TimeoutException(cause.toString());
                            exhausted.initCause(cause);
                            throw exhausted;
                        })
                .whenComplete(
                        (client, error) -> {
                            if (error != null) {
                                result.completeExceptionally(error);
                            } else if (client != null && !result.complete(client)) {
                                client.close();
                            }
                        });
        return result;
    }

    /**
     * Get the GlideClient of a current borrow, by the lease id from {@link
     * PooledGlideClient#getClientId()}. Each borrow has its own client, which fails with {@link
     * ClosingException} once the borrow is released or the pool reclaims it.
     *
     * <p><b>Important:</b> Do NOT call {@code close()} on the returned client. The pool manages the
     * client's lifecycle. Call {@link #release(long)} instead to return the client to the pool.
     *
     * @throws ClosingException if the borrow was released or the pool is closed
     */
    public GlideClient getClient(long leaseId) {
        GlideClient borrowed = borrows.get(leaseId);
        if (borrowed != null) return borrowed;
        // Resolve the Java-side inflight limiter and request timeout the same way ConnectionManager
        // does for direct clients, so a pooled client fast-fails excess requests and times out
        // commands per its own config instead of the pool's defaults. The wire ConnectionRequest
        // already carries both values; these govern the host-side AsyncRegistry enforcement.
        //
        // The borrowed client keys its AsyncRegistry inflight counter on a value disjoint from the
        // native handle (see GlideClient.fromPoolHandle), so a pooled id sharing the native id space
        // with a directly-created client's handle no longer shares its inflight counter.
        Integer configuredLimit = config.getClientConfig().getInflightRequestsLimit();
        int maxInflight =
                configuredLimit != null
                        ? configuredLimit
                        : GlideNativeBridge.getGlideCoreDefaultMaxInflightRequests();
        Integer configuredTimeout = config.getClientConfig().getRequestTimeout();
        long requestTimeoutMs =
                configuredTimeout != null
                        ? configuredTimeout
                        : GlideNativeBridge.getGlideCoreDefaultRequestTimeoutMs();
        // Carry the config's credentials so the borrowed client's IAM guards (refreshIamToken,
        // updateConnectionPassword) see them, as they do on a directly-created client.
        ServerCredentials credentials = config.getClientConfig().getCredentials();
        // Keyed on the lease, so this and release() run one at a time per borrow: the lookup
        // either sees the lease current and the release detaches the client, or sees it ended.
        GlideClient client =
                borrows.computeIfAbsent(
                        leaseId,
                        id -> {
                            long clientId = GlidePoolResolver.glidePoolLeaseClient(poolId, id);
                            if (clientId < 0) {
                                throw new ClosingException("Pooled client was returned to the pool");
                            }
                            return GlideClient.fromPoolHandle(
                                    clientId, maxInflight, requestTimeoutMs, credentials, connectionRequestBytes);
                        });
        // close() may have swept borrows before this one was published, and may
        // clear it before the remove below, so detach either way (idempotent).
        if (state.get() != RUNNING) {
            borrows.remove(leaseId, client);
            client.detachFromPool();
            throw new ClosingException("Pool is closed");
        }
        return client;
    }

    /**
     * Release a borrow back to the pool by its lease id. Its client fails from then on. Releasing a
     * borrow that has already ended does nothing.
     */
    public void release(long leaseId) {
        borrows.compute(
                leaseId,
                (id, client) -> {
                    if (client != null) client.detachFromPool();
                    GlidePoolResolver.glidePoolRelease(poolId, id);
                    return null;
                });
    }

    /** Get pool metrics. */
    public int[] getMetrics() {
        return GlidePoolResolver.glidePoolMetrics(poolId);
    }

    public int getIdleCount() {
        int[] m = getMetrics();
        return m != null ? m[0] : 0;
    }

    public int getActiveCount() {
        int[] m = getMetrics();
        return m != null ? m[1] : 0;
    }

    public int getTotalCount() {
        int[] m = getMetrics();
        return m != null ? m[2] : 0;
    }

    @Override
    public void close() {
        if (state.compareAndSet(RUNNING, CLOSED)) {
            GlidePoolResolver.glidePoolDestroy(poolId);
            borrows.values().forEach(GlideClient::detachFromPool);
            borrows.clear();
        }
    }

    // ═══════════════════════════════════════════════════════════════════
    // Internal: protobuf serialization
    // ═══════════════════════════════════════════════════════════════════

    private static byte[] serializeConnectionRequest(BaseClientConfiguration config) {
        // Delegate to the one shared builder so a pooled client's request cannot drift from a
        // directly-created one.
        return ConnectionManager.buildConnectionRequest(config).toByteArray();
    }
}
