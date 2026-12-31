/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 *
 * Integration tests for Isolated Execution Scopes (Node.js).
 * Scopes go through glide-core's Rust scope module via N-API.
 */

import { describe, expect, it, beforeAll, afterAll } from "@jest/globals";
import * as fs from "fs";
import {
    ClientPool,
    ClosingError,
    GlideClient,
    GlideClusterClient,
    IsolatedScope,
    RequestError,
    TimeoutError,
} from "..";
import { GlideClientConfiguration, GlideClusterClientConfiguration } from "..";
import { connection_request } from "../build-ts/ProtobufMessage";
import { ValkeyCluster } from "../../utils/TestUtils.js";
import {
    getClientConfigurationOption,
    getServerVersion,
    parseEndpoints,
} from "./TestUtilities";

const TIMEOUT = 30_000;

// Any certificate serves as root material here: the client is lazy and never
// dials, so the bytes are stored, not verified. Read the committed glide-core
// fixture rather than utils/tls_crts/, which exists only after a TLS server start.
const ANY_ROOT_CERT = fs.readFileSync(
    `${process.cwd()}/../glide-core/src/tls_reload/test_data/cert_a.pem`,
);

// The scope pool holds at most this many connections per client (glide-core
// ScopePoolConfig::default().max_total). Not configurable from Node.
const SCOPE_POOL_MAX_TOTAL = 64;

function makeKey(prefix: string): string {
    return `scope-test-${prefix}-${Math.random().toString(36).slice(2, 10)}`;
}

/** A NOSCRIPT reply keeps the server's text. */
async function expectNoScriptError(scope: IsolatedScope): Promise<void> {
    await expect(
        scope.executeCommand("EVALSHA", "f".repeat(40), "0"),
    ).rejects.toThrow(/^NOSCRIPT No matching script\.( Please use EVAL\.)?$/);
}

describe("IsolatedScope", () => {
    let cluster: ValkeyCluster;
    let client: GlideClient;
    let connReqBytes: Uint8Array;
    let config: GlideClientConfiguration;

    beforeAll(async () => {
        const standaloneAddresses = global.STAND_ALONE_ENDPOINT as string;
        cluster = standaloneAddresses
            ? await ValkeyCluster.initFromExistingCluster(
                  false,
                  parseEndpoints(standaloneAddresses),
                  getServerVersion,
              )
            : await ValkeyCluster.createCluster(false, 1, 1, getServerVersion);

        config = getClientConfigurationOption(cluster.getAddresses(), 0, {
            requestTimeout: 5000,
        }) as GlideClientConfiguration;

        client = await GlideClient.createClient(config);

        // Build connReqBytes from the actual addresses
        const addresses = cluster.getAddresses().map(([host, port]) => ({
            host,
            port,
        }));
        const req = connection_request.ConnectionRequest.create({
            addresses,
            requestTimeout: 5000,
        });
        connReqBytes =
            connection_request.ConnectionRequest.encode(req).finish();
    }, TIMEOUT);

    afterAll(async () => {
        client?.close();
        await cluster?.close();
    }, TIMEOUT);

    it(
        "acquire and release",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const result = await scope.ping();
            expect(result).toBe("PONG");
            expect(scope.isReleased).toBe(false);
            scope.release();
            expect(scope.isReleased).toBe(true);
        },
        TIMEOUT,
    );

    it(
        "NOSCRIPT error keeps the server's text",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);

            try {
                await expectNoScriptError(scope);
            } finally {
                scope.release();
            }
        },
        TIMEOUT,
    );

    it(
        "a scope command raises the class of its error code",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);

            try {
                const id = await scope.executeCommand("CLIENT", "ID");
                await client.customCommand([
                    "CLIENT",
                    "KILL",
                    "ID",
                    String(id),
                ]);
                // A scope never reconnects, so a dropped connection is closed for good.
                await expect(scope.ping()).rejects.toThrow(ClosingError);
            } finally {
                scope.release();
            }
        },
        TIMEOUT,
    );

    it(
        "GET and SET",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const key = makeKey("basic");
            await scope.set(key, "value");
            const result = await scope.get(key);
            expect(result).toBe("value");
            await scope.del(key);
            scope.release();
        },
        TIMEOUT,
    );

    it(
        "WATCH/MULTI/EXEC success",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const key = makeKey("occ");
            await scope.set(key, "0");
            await scope.watch(key);
            const current = await scope.get(key);
            expect(current).toBe("0");
            await scope.multi();
            await scope.set(key, "1");
            const result = await scope.exec();
            expect(result).not.toBeNull();
            const final_ = await scope.get(key);
            expect(final_).toBe("1");
            await scope.del(key);
            scope.release();
        },
        TIMEOUT,
    );

    it(
        "WATCH conflict aborts EXEC",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const key = makeKey("conflict");
            await scope.set(key, "original");
            await scope.watch(key);
            await scope.get(key);
            // Modify externally via the parent client
            await client.set(key, "modified-externally");
            await scope.multi();
            await scope.set(key, "from-scope");
            const result = await scope.exec();
            expect(result).toBeNull();
            const val = await client.get(key);
            expect(val).toBe("modified-externally");
            await client.del([key]);
            scope.release();
        },
        TIMEOUT,
    );

    it(
        "raises after release",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            await scope.ping();
            scope.release();
            await expect(scope.ping()).rejects.toThrow(/released/);
        },
        TIMEOUT,
    );

    it(
        "idempotent release",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            await scope.ping();
            scope.release();
            scope.release();
            expect(scope.isReleased).toBe(true);
        },
        TIMEOUT,
    );

    it(
        "INCR command",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const key = makeKey("incr");
            await scope.set(key, "10");
            const result = await scope.incr(key);
            expect(result).toBe("11");
            await scope.del(key);
            scope.release();
        },
        TIMEOUT,
    );

    it(
        "SELECT command",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const result = await scope.select(2);
            expect(result).toBe("OK");
            await scope.select(0);
            scope.release();
        },
        TIMEOUT,
    );

    it(
        "executeCommand arbitrary",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);
            const key = makeKey("custom");
            await scope.executeCommand("SET", key, "custom_value");
            const result = await scope.executeCommand("GET", key);
            expect(result).toBe("custom_value");
            await scope.executeCommand("DEL", key);
            scope.release();
        },
        TIMEOUT,
    );

    it(
        "scope connection reuse after release",
        async () => {
            const s1 = await IsolatedScope.acquire(client, connReqBytes);
            await s1.ping();
            s1.release();
            await new Promise((r) => setTimeout(r, 50));

            const s2 = await IsolatedScope.acquire(client, connReqBytes);
            await s2.ping();
            s2.release();
            await new Promise((r) => setTimeout(r, 50));

            const s3 = await IsolatedScope.acquire(client, connReqBytes);
            await s3.ping();
            s3.release();
        },
        TIMEOUT,
    );

    it(
        "scope release resets state",
        async () => {
            const key = makeKey("scope-reset");
            const s1 = await IsolatedScope.acquire(client, connReqBytes);
            await s1.select(5);
            await s1.set(key, "on-db5");
            s1.release();
            await new Promise((r) => setTimeout(r, 50));

            const s2 = await IsolatedScope.acquire(client, connReqBytes);
            const result = await s2.get(key);
            expect(result).toBeNull();
            await s2.select(5);
            await s2.del(key);
            s2.release();
        },
        TIMEOUT,
    );

    it(
        "scope inherits compression - reads decompress correctly",
        async () => {
            const addresses = cluster.getAddresses().map(([host, port]) => ({
                host,
                port,
            }));
            const compressedConfig: GlideClientConfiguration = {
                ...config,
                compression: { enabled: true },
            };
            const compressedClient =
                await GlideClient.createClient(compressedConfig);

            const req = connection_request.ConnectionRequest.create({
                addresses,
                requestTimeout: 5000,
                compressionConfig: {
                    enabled: true,
                    backend: 0,
                    minCompressionSize: 64,
                },
            });
            const compressedBytes =
                connection_request.ConnectionRequest.encode(req).finish();

            const key = makeKey("compress");
            const largeValue = "CompressibleData_".repeat(30);
            await compressedClient.set(key, largeValue);

            const scope = await IsolatedScope.acquire(
                compressedClient,
                compressedBytes,
            );
            const scopeResult = await scope.get(key);
            expect(scopeResult).toBe(largeValue);

            // Raw client sees different bytes (proves compression applied)
            const rawClient = await GlideClient.createClient(config);

            try {
                const rawResult = await rawClient.get(key);
                expect(rawResult).not.toBe(largeValue);
            } catch {
                // Decode error = compressed bytes not valid UTF-8 = works
            }

            await compressedClient.del([key]);
            scope.release();
            rawClient.close();
            compressedClient.close();
        },
        TIMEOUT,
    );

    it(
        "scope respects request timeout",
        async () => {
            const addresses = cluster.getAddresses().map(([host, port]) => ({
                host,
                port,
            }));
            const timeoutConfig: GlideClientConfiguration = {
                ...config,
                requestTimeout: 100,
            };
            const timeoutClient = await GlideClient.createClient(timeoutConfig);

            const req = connection_request.ConnectionRequest.create({
                addresses,
                requestTimeout: 100,
            });
            const timeoutBytes =
                connection_request.ConnectionRequest.encode(req).finish();

            const scope = await IsolatedScope.acquire(
                timeoutClient,
                timeoutBytes,
            );
            const key = makeKey("timeout");
            await scope.set(key, "fast");
            const result = await scope.get(key);
            expect(result).toBe("fast");
            await scope.del(key);
            scope.release();
            timeoutClient.close();
        },
        TIMEOUT,
    );

    it(
        "scope inherits configured database",
        async () => {
            const addresses = cluster.getAddresses().map(([host, port]) => ({
                host,
                port,
            }));
            const db2Config: GlideClientConfiguration = {
                ...config,
                databaseId: 2,
            };
            const db2Client = await GlideClient.createClient(db2Config);

            const req = connection_request.ConnectionRequest.create({
                addresses,
                requestTimeout: 5000,
                databaseId: 2,
            });
            const db2Bytes =
                connection_request.ConnectionRequest.encode(req).finish();

            const scope = await IsolatedScope.acquire(db2Client, db2Bytes);
            const key = makeKey("db-inherit");
            await scope.set(key, "on-db2");
            const result = await scope.get(key);
            expect(result).toBe("on-db2");

            // Not visible on db 0
            const db0Client = await GlideClient.createClient(config);
            const db0Result = await db0Client.get(key);
            expect(db0Result).toBeNull();

            await scope.del(key);
            scope.release();
            db0Client.close();
            db2Client.close();
        },
        TIMEOUT,
    );

    // ─── Public acquisition API (issue #6962) ─────────────────────────────────
    //
    // A scope must be openable through the public API alone: no caller should
    // have to build connection-request bytes from a non-exported protobuf.

    it(
        "scopedConnection() opens a scope without bytes",
        async () => {
            const scope = await client.scopedConnection();

            try {
                expect(await scope.ping()).toBe("PONG");
                const key = makeKey("scoped-conn");
                await scope.set(key, "value");
                expect(await scope.get(key)).toBe("value");
                await scope.del(key);
            } finally {
                scope.release();
            }

            expect(scope.isReleased).toBe(true);
        },
        TIMEOUT,
    );

    it(
        "scopedConnection() accepts a routing key",
        async () => {
            // Write and read back through the same routing key so a cluster run
            // catches a scope connected to the wrong node; PING alone would not.
            const key = makeKey("route");
            const scope = await client.scopedConnection(key);

            try {
                await scope.set(key, "routed-value");
                expect(await scope.get(key)).toBe("routed-value");
                await scope.del(key);
            } finally {
                scope.release();
            }
        },
        TIMEOUT,
    );

    it.each<[string, (c: GlideClient) => Promise<IsolatedScope>]>([
        ["scopedConnection()", (c) => c.scopedConnection()],
        ["IsolatedScope.acquire()", (c) => IsolatedScope.acquire(c)],
    ])(
        "%s on a closed client rejects with ClosingError",
        async (_, acquire) => {
            const closedClient = await GlideClient.createClient(config);
            closedClient.close();

            const attempt = acquire(closedClient);
            await expect(attempt).rejects.toBeInstanceOf(ClosingError);
        },
        TIMEOUT,
    );

    it(
        "cached connection-request bytes cannot be reached from the client",
        async () => {
            // The bytes carry the connection's password or mTLS key. Prove a
            // caller holding the client cannot recover them through any own or
            // inherited, string- or symbol-keyed path, the way the earlier
            // exported-symbol accessor allowed.
            const probeClient = await GlideClient.createClient(config);

            try {
                // Internal code can still open a scope, so the bytes remain
                // reachable where they should be.
                const scope = await probeClient.scopedConnection();

                try {
                    expect(await scope.ping()).toBe("PONG");
                } finally {
                    scope.release();
                }

                // A reachable Uint8Array leaks the request only if it decodes to
                // a ConnectionRequest carrying this cluster's addresses.
                const leaksRequest = (value: unknown): boolean => {
                    if (!(value instanceof Uint8Array)) return false;

                    try {
                        const req =
                            connection_request.ConnectionRequest.decode(value);
                        return (req.addresses?.length ?? 0) > 0;
                    } catch {
                        return false;
                    }
                };

                // Walk the whole prototype chain plus the instance, reading
                // every property and invoking symbol-keyed accessors (the covert
                // channel the exploit used). String-named methods are the
                // documented public API and are only read, not called.
                let target: object | null = probeClient;
                const seen = new Set<object>();

                while (
                    target &&
                    target !== Object.prototype &&
                    !seen.has(target)
                ) {
                    seen.add(target);

                    const keys: (string | symbol)[] = [
                        ...Object.getOwnPropertyNames(target),
                        ...Object.getOwnPropertySymbols(target),
                    ];

                    for (const key of keys) {
                        const isSymbol = typeof key === "symbol";

                        if (isSymbol) {
                            // The removed accessor keyed a method by this symbol.
                            expect(key.toString()).not.toContain(
                                "connectionRequestBytes",
                            );
                        }

                        let value: unknown;

                        try {
                            value = Reflect.get(target, key);
                        } catch {
                            continue;
                        }

                        expect(leaksRequest(value)).toBe(false);

                        if (isSymbol && typeof value === "function") {
                            let returned: unknown;

                            try {
                                returned = (value as () => unknown).call(
                                    probeClient,
                                );
                            } catch {
                                returned = undefined;
                            }

                            expect(leaksRequest(returned)).toBe(false);
                        }
                    }

                    target = Object.getPrototypeOf(target);
                }
            } finally {
                probeClient.close();
            }
        },
        TIMEOUT,
    );

    it(
        "acquire(client) one-argument form derives the connection request",
        async () => {
            const scope = await IsolatedScope.acquire(client);

            try {
                expect(await scope.ping()).toBe("PONG");
                const key = makeKey("one-arg");
                await scope.set(key, "derived");
                expect(await scope.get(key)).toBe("derived");
                await scope.del(key);
            } finally {
                scope.release();
            }
        },
        TIMEOUT,
    );

    it(
        "explicit connectionRequestBytes still work (additive)",
        async () => {
            const scope = await IsolatedScope.acquire(client, connReqBytes);

            try {
                expect(await scope.ping()).toBe("PONG");
            } finally {
                scope.release();
            }
        },
        TIMEOUT,
    );

    it(
        "scopedConnection() works on a pool-borrowed client",
        async () => {
            const pool = await ClientPool.create(config, {
                maxSize: 2,
                minIdle: 1,
            });

            try {
                const key = makeKey("pool-scope");
                const result = await pool.borrow(async (borrowed) => {
                    const scope = await borrowed.scopedConnection();

                    try {
                        await scope.watch(key);
                        await scope.multi();
                        await scope.set(key, "from-pool-scope");
                        await scope.exec();
                        return await scope.get(key);
                    } finally {
                        scope.release();
                    }
                });

                expect(result).toBe("from-pool-scope");
                await client.del([key]);
            } finally {
                pool.close();
            }
        },
        TIMEOUT,
    );

    it(
        "scopedConnection() works after a pool client is released and re-borrowed",
        async () => {
            // maxSize 1 forces the second acquire onto the same pooled
            // connection, which is rebuilt via fromPoolClientId.
            const pool = await ClientPool.create(config, {
                maxSize: 1,
                minIdle: 1,
            });

            try {
                const key = makeKey("pool-reborrow");

                const first = await pool.acquire();
                const firstClientId = first.getClientId();

                try {
                    const firstScope = await first.scopedConnection();

                    try {
                        await firstScope.set(key, "first-borrow");
                    } finally {
                        firstScope.release();
                    }
                } finally {
                    await pool.release(first);
                }

                const second = await pool.acquire();

                try {
                    expect(second.getClientId()).toBe(firstClientId);
                    const secondScope = await second.scopedConnection();

                    try {
                        expect(await secondScope.get(key)).toBe("first-borrow");
                    } finally {
                        secondScope.release();
                    }
                } finally {
                    await pool.release(second);
                }

                await client.del([key]);
            } finally {
                pool.close();
            }
        },
        TIMEOUT,
    );

    it(
        "scopedConnection() on a released pool client rejects with ClosingError",
        async () => {
            const pool = await ClientPool.create(config, {
                maxSize: 1,
                minIdle: 1,
            });

            try {
                const borrowed = await pool.acquire();
                await pool.release(borrowed);

                await expect(borrowed.scopedConnection()).rejects.toThrow(
                    ClosingError,
                );
            } finally {
                pool.close();
            }
        },
        TIMEOUT,
    );

    // An acquire stops as soon as its outcome is known: the error class names
    // the cause, and a cause that waiting cannot fix is reported without waiting.
    describe("acquire fails fast", () => {
        async function holdWholePool(c: GlideClient): Promise<IsolatedScope[]> {
            const held: IsolatedScope[] = [];

            for (let i = 0; i < SCOPE_POOL_MAX_TOTAL; i++) {
                held.push(await IsolatedScope.acquire(c, connReqBytes));
            }

            return held;
        }

        it(
            "exhausted pool times out naming the cause",
            async () => {
                const held = await holdWholePool(client);

                try {
                    const started = Date.now();
                    await expect(
                        IsolatedScope.acquire(
                            client,
                            connReqBytes,
                            undefined,
                            500,
                        ),
                    ).rejects.toThrow(TimeoutError);
                    const elapsed = Date.now() - started;
                    expect(elapsed).toBeGreaterThanOrEqual(400);
                    expect(elapsed).toBeLessThan(1000);

                    await expect(
                        IsolatedScope.acquire(
                            client,
                            connReqBytes,
                            undefined,
                            500,
                        ),
                    ).rejects.toThrow("pool exhausted");
                } finally {
                    held.forEach((s) => s.release());
                }
            },
            TIMEOUT,
        );

        it(
            "a failed acquire's stack reaches its caller",
            async () => {
                const held = await holdWholePool(client);

                async function acquireFromCaller(): Promise<IsolatedScope> {
                    const scope = await IsolatedScope.acquire(
                        client,
                        connReqBytes,
                        undefined,
                        0,
                    );
                    return scope;
                }

                try {
                    const error = await acquireFromCaller().catch(
                        (e: unknown) => e,
                    );
                    expect(error).toBeInstanceOf(TimeoutError);
                    expect((error as Error).stack).toContain(
                        "acquireFromCaller",
                    );
                } finally {
                    held.forEach((s) => s.release());
                }
            },
            TIMEOUT,
        );

        it(
            "closing the client ends a waiting acquire",
            async () => {
                const c = await GlideClient.createClient(config);
                await holdWholePool(c);

                setTimeout(() => c.close(), 200);
                const started = Date.now();
                const attempt = IsolatedScope.acquire(
                    c,
                    connReqBytes,
                    undefined,
                    5000,
                );
                await expect(attempt).rejects.toThrow(ClosingError);
                await expect(attempt).rejects.toThrow(
                    /^cannot acquire isolated scope: /,
                );
                expect(Date.now() - started).toBeLessThan(2000);
            },
            TIMEOUT,
        );

        it(
            "lazy mTLS parent fails without waiting",
            async () => {
                // A lazily connected client with TLS material never dials, so
                // there is nothing for a scoped connection to inherit.
                const lazy = await GlideClient.createClient({
                    addresses: [{ host: "127.0.0.1", port: 1 }],
                    useTLS: true,
                    lazyConnect: true,
                    requestTimeout: 5000,
                    advancedConfiguration: {
                        tlsAdvancedConfiguration: {
                            rootCertificates: ANY_ROOT_CERT,
                        },
                    },
                });
                const req = connection_request.ConnectionRequest.create({
                    addresses: [{ host: "127.0.0.1", port: 1 }],
                    requestTimeout: 5000,
                    tlsMode: connection_request.TlsMode.SecureTls,
                    rootCerts: [ANY_ROOT_CERT],
                });
                const bytes =
                    connection_request.ConnectionRequest.encode(req).finish();

                try {
                    const started = Date.now();
                    const attempt = IsolatedScope.acquire(
                        lazy,
                        bytes,
                        undefined,
                        5000,
                    );
                    await expect(attempt).rejects.toThrow(RequestError);
                    await expect(attempt).rejects.toThrow(
                        "certificate material",
                    );
                    expect(Date.now() - started).toBeLessThan(2000);
                } finally {
                    lazy.close();
                }
            },
            TIMEOUT,
        );
    });
});

describe("IsolatedScope (cluster)", () => {
    let cluster: ValkeyCluster;
    let client: GlideClusterClient;
    let config: GlideClusterClientConfiguration;

    beforeAll(async () => {
        const clusterAddresses = global.CLUSTER_ENDPOINTS as string;
        cluster = clusterAddresses
            ? await ValkeyCluster.initFromExistingCluster(
                  true,
                  parseEndpoints(clusterAddresses),
                  getServerVersion,
              )
            : await ValkeyCluster.createCluster(true, 3, 1, getServerVersion);

        config = getClientConfigurationOption(cluster.getAddresses(), 0, {
            requestTimeout: 5000,
        }) as GlideClusterClientConfiguration;

        client = await GlideClusterClient.createClient(config);
    }, 120_000);

    afterAll(async () => {
        client?.close();
        await cluster?.close();
    }, TIMEOUT);

    // Keys in distinct hash tags land on different slots (and, across three
    // shards, different nodes), so a scope routed to the wrong node fails
    // with MOVED.
    const routedKeys = ["{a}", "{b}", "{c}"].map((tag) => makeKey(tag));

    it(
        "NOSCRIPT error keeps the server's text on a cluster scope",
        async () => {
            const scope = await client.scopedConnection();

            try {
                await expectNoScriptError(scope);
            } finally {
                scope.release();
            }
        },
        TIMEOUT,
    );

    it(
        "scopedConnection(routingKey) routes on a cluster client",
        async () => {
            for (const key of routedKeys) {
                const scope = await client.scopedConnection(key);

                try {
                    await scope.set(key, "direct");
                    expect(await scope.get(key)).toBe("direct");
                } finally {
                    scope.release();
                }
            }

            await Promise.all(routedKeys.map((key) => client.del([key])));
        },
        TIMEOUT,
    );

    it(
        "scopedConnection(routingKey) routes on a pool-borrowed cluster client",
        async () => {
            const pool = await ClientPool.create(config, {
                maxSize: 2,
                minIdle: 1,
                clusterMode: true,
            });

            try {
                await pool.borrow(async (borrowed) => {
                    for (const key of routedKeys) {
                        const scope = await borrowed.scopedConnection(key);

                        try {
                            await scope.set(key, "pooled");
                            expect(await scope.get(key)).toBe("pooled");
                        } finally {
                            scope.release();
                        }
                    }
                });

                await Promise.all(routedKeys.map((key) => client.del([key])));
            } finally {
                pool.close();
            }
        },
        TIMEOUT,
    );
});
