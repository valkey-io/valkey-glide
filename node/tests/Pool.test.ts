/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 *
 * Integration tests for Client-Instance Pooling (Node.js).
 * Parameterized over cluster/standalone for parity with Java/Python/Go.
 */

import { afterAll, beforeAll, describe, expect, it, jest } from "@jest/globals";
import {
    ClientPool,
    ClosingError,
    ConfigurationError,
    GlideClient,
    GlideClientConfiguration,
    ServiceType,
    TimeoutError,
} from "..";
import { ValkeyCluster } from "../../utils/TestUtils.js";
import { connection_request } from "../build-ts/ProtobufMessage";
import {
    getClientConfigurationOption,
    getServerVersion,
    parseEndpoints,
} from "./TestUtilities";

const TIMEOUT = 30_000;
const CLUSTER_TIMEOUT = 60_000;

function makeKey(clusterMode: boolean, prefix: string): string {
    const uid = Math.random().toString(36).slice(2, 10);
    return clusterMode
        ? `{pool-test}-${prefix}-${uid}`
        : `pool-test-${prefix}-${uid}`;
}

async function waitForIdle(
    pool: ClientPool,
    minIdle = 1,
    timeoutMs = 15_000,
): Promise<void> {
    const deadline = Date.now() + timeoutMs;

    while (pool.idleCount < minIdle && Date.now() < deadline) {
        await new Promise((r) => setTimeout(r, 50));
    }
}

/** Polls `observer`'s CLIENT LIST for connection `id` until `done` holds. */
async function waitForClientList(
    observer: GlideClient,
    id: number,
    done: (line: string) => boolean,
    failure: string,
    timeoutMs = 10_000,
): Promise<void> {
    const deadline = Date.now() + timeoutMs;

    while (Date.now() < deadline) {
        const line = String(
            await observer.customCommand(["CLIENT", "LIST", "ID", String(id)]),
        );
        if (done(line)) return;
        await new Promise((r) => setTimeout(r, 50));
    }

    throw new Error(failure);
}

describe("ClientPool", () => {
    let standaloneCluster: ValkeyCluster;

    let standaloneConfig: GlideClientConfiguration;

    beforeAll(async () => {
        const standaloneAddresses = global.STAND_ALONE_ENDPOINT as string;
        standaloneCluster = standaloneAddresses
            ? await ValkeyCluster.initFromExistingCluster(
                  false,
                  parseEndpoints(standaloneAddresses),
                  getServerVersion,
              )
            : await ValkeyCluster.createCluster(false, 1, 1, getServerVersion);

        standaloneConfig = getClientConfigurationOption(
            standaloneCluster.getAddresses(),
            0, // RESP3
            { requestTimeout: 5000 },
        ) as GlideClientConfiguration;
    }, CLUSTER_TIMEOUT);

    afterAll(async () => {
        await standaloneCluster?.close();
    }, TIMEOUT);

    // Negative tests — validate error surfacing
    describe("error handling", () => {
        it(
            "create with bad address rejects immediately",
            async () => {
                const badConfig: GlideClientConfiguration = {
                    addresses: [{ host: "192.0.2.1", port: 1 }], // RFC 5737 TEST-NET
                    requestTimeout: 2000,
                };
                await expect(
                    ClientPool.create(badConfig, { maxSize: 1, minIdle: 1 }),
                ).rejects.toThrow(ClosingError);
            },
            TIMEOUT,
        );

        it(
            "create with cluster mode against standalone rejects",
            async () => {
                await expect(
                    ClientPool.create(standaloneConfig, {
                        maxSize: 1,
                        minIdle: 1,
                        clusterMode: true,
                    }),
                ).rejects.toThrow(ClosingError);
            },
            TIMEOUT,
        );

        it(
            "create with failed authentication rejects with ClosingError",
            async () => {
                const error = await ClientPool.create(
                    {
                        ...standaloneConfig,
                        credentials: {
                            username: `no-such-user-${Date.now()}`,
                            password: "wrong-password",
                        },
                    },
                    { maxSize: 1, minIdle: 1 },
                ).then(
                    (pool) => {
                        pool.close();
                        throw new Error("Expected pool creation to fail");
                    },
                    (error: Error) => error,
                );
                expect(error).toBeInstanceOf(ClosingError);
                expect(error.message).toContain("WRONGPASS");
            },
            TIMEOUT,
        );

        it(
            "create rejects with ConfigurationError when the core refuses the connection request",
            async () => {
                // The TypeScript layer validates libName itself, so change the
                // encoded request to reach the core's own validation.
                const serializeConfig =
                    GlideClient.serializeConfig.bind(GlideClient);
                const spy = jest
                    .spyOn(GlideClient, "serializeConfig")
                    .mockImplementation((options) => {
                        const serialized = serializeConfig(options);
                        const request =
                            connection_request.ConnectionRequest.decode(
                                serialized.bytes,
                            );
                        request.libName = "lib name with spaces";
                        return {
                            ...serialized,
                            bytes: connection_request.ConnectionRequest.encode(
                                request,
                            ).finish(),
                        };
                    });

                try {
                    await expect(
                        ClientPool.create(standaloneConfig, {
                            maxSize: 1,
                            minIdle: 1,
                        }),
                    ).rejects.toThrow(ConfigurationError);
                } finally {
                    spy.mockRestore();
                }
            },
            TIMEOUT,
        );
    });

    // Build parameterized modes dynamically inside the describe
    describe("standalone mode", () => {
        it(
            "create pool and warmup",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 3,
                    minIdle: 1,
                });
                await waitForIdle(pool);
                expect(pool.idleCount).toBeGreaterThanOrEqual(1);
                expect(pool.totalCount).toBeGreaterThanOrEqual(1);
                expect(pool.isClosed).toBe(false);
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "borrow and execute commands",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 3,
                    minIdle: 1,
                });
                await waitForIdle(pool);
                const key = makeKey(false, "borrow");

                const result = await pool.borrow(async (client) => {
                    await client.set(key, "hello");
                    return await client.get(key);
                });

                expect(result).toBe("hello");
                await pool.borrow(async (client) => {
                    await client.del([key]);
                });
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "LIFO reuse",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 3,
                    minIdle: 1,
                });
                await waitForIdle(pool);

                const client1 = await pool.acquire();
                await pool.release(client1);
                await new Promise((r) => setTimeout(r, 50));

                const client2 = await pool.acquire();
                await pool.release(client2);

                // Same client returned (LIFO)
                expect(client1.getClientId()).toBe(client2.getClientId());
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "timeout on exhaustion",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 1,
                    minIdle: 1,
                    acquireTimeoutS: 1,
                });
                await waitForIdle(pool);

                try {
                    const client = await pool.acquire();
                    const error = await pool
                        .acquire(0.5)
                        .catch((e: unknown) => e);
                    expect(error).toBeInstanceOf(TimeoutError);
                    expect((error as Error).message).toMatch(/exhausted/);
                    await pool.release(client);
                } finally {
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "close rejects acquire",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 2,
                    minIdle: 1,
                });
                await waitForIdle(pool);
                pool.close();
                await expect(pool.acquire()).rejects.toThrow(/closed/);
            },
            TIMEOUT,
        );

        it(
            "concurrent access",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 4,
                    minIdle: 2,
                    acquireTimeoutS: 10,
                });
                await waitForIdle(pool);

                const errors: Error[] = [];
                const tasks = Array.from({ length: 8 }, (_, i) =>
                    pool
                        .borrow(async (client) => {
                            const key = makeKey(false, `concurrent-${i}`);
                            await client.set(key, `task-${i}`);
                            const val = await client.get(key);
                            expect(val).toBe(`task-${i}`);
                            await client.del([key]);
                        })
                        .catch((e: Error) => errors.push(e)),
                );
                await Promise.all(tasks);
                expect(errors).toHaveLength(0);
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "pubsub rejection",
            async () => {
                const badConfig = {
                    ...standaloneConfig,
                    pubsubSubscriptions: {
                        channelsAndPatterns: { 0: new Set(["ch"]) },
                        // eslint-disable-next-line @typescript-eslint/no-empty-function
                        callback: () => {},
                        context: null,
                    },
                };
                await expect(
                    // eslint-disable-next-line @typescript-eslint/no-explicit-any
                    ClientPool.create(badConfig as any, {
                        maxSize: 2,
                        minIdle: 1,
                    }),
                ).rejects.toThrow(/pubsub/);
            },
            TIMEOUT,
        );

        it(
            "metrics reflect state",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 3,
                    minIdle: 2,
                });
                await waitForIdle(pool, 1);
                expect(pool.getMetrics().idle).toBeGreaterThanOrEqual(1);
                expect(pool.getMetrics().active).toBe(0);

                const client = await pool.acquire();
                expect(pool.getMetrics().active).toBe(1);
                await pool.release(client);
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "release resets database state",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 1,
                    minIdle: 1,
                });
                await waitForIdle(pool);
                const key = makeKey(false, "db-reset");

                await pool.borrow(async (client) => {
                    await (client as GlideClient).customCommand([
                        "SELECT",
                        "5",
                    ]);
                    await client.set(key, "on-db5");
                });
                await new Promise((r) => setTimeout(r, 50));

                await pool.borrow(async (client) => {
                    const result = await client.get(key);
                    expect(result).toBeNull();
                });

                await pool.borrow(async (client) => {
                    await (client as GlideClient).customCommand([
                        "SELECT",
                        "5",
                    ]);
                    await client.del([key]);
                });
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "pool publish (concurrent)",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 4,
                    minIdle: 2,
                    acquireTimeoutS: 10,
                });
                await waitForIdle(pool, 1);

                const channel = `pool-pub-${Math.random().toString(36).slice(2, 10)}`;
                const errors: Error[] = [];
                const tasks = Array.from({ length: 4 }, (_, i) =>
                    pool
                        .borrow(async (client) => {
                            for (let j = 0; j < 5; j++) {
                                await (client as GlideClient).customCommand([
                                    "PUBLISH",
                                    channel,
                                    `msg-${i}-${j}`,
                                ]);
                            }
                        })
                        .catch((e: Error) => errors.push(e)),
                );
                await Promise.all(tasks);
                expect(errors).toHaveLength(0);
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "blocking commands don't stall other pool clients",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 2,
                    minIdle: 2,
                    acquireTimeoutS: 10,
                });
                await waitForIdle(pool, 2);
                const key = makeKey(false, "blocking");

                const blockingPromise = pool.borrow(async (client) => {
                    return await client.blpop([key], 30);
                });
                await new Promise((r) => setTimeout(r, 50));

                const start = Date.now();
                const result = await pool.borrow(async (client) => {
                    const k = makeKey(false, "nonblocking");
                    await client.set(k, "fast");
                    const val = await client.get(k);
                    await client.del([k]);
                    await client.lpush(key, ["unblock"]);
                    return val;
                });
                const elapsed = Date.now() - start;

                expect(result).toBe("fast");
                expect(elapsed).toBeLessThan(1000);
                const blockingResult = await blockingPromise;
                expect(blockingResult).not.toBeNull();
                pool.close();
            },
            TIMEOUT,
        );

        it(
            "blocking customCommand is not reclaimed by abandon monitor",
            async () => {
                // Use a short abandon timeout to prove blocking detection works
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 2,
                    minIdle: 2,
                    acquireTimeoutS: 10,
                    abandonTimeoutMs: 1000, // 1 second
                });
                await waitForIdle(pool, 2);
                const key = makeKey(false, "blpop-custom");

                try {
                    // BLPOP via customCommand — previously invisible to TS Proxy
                    const blockingPromise = pool.borrow(async (client) => {
                        return await (client as GlideClient).customCommand([
                            "BLPOP",
                            key,
                            "3", // 3 second server timeout
                        ]);
                    });

                    // Wait longer than abandon timeout
                    await new Promise((r) => setTimeout(r, 1500));

                    // Unblock by pushing a value from another client
                    await pool.borrow(async (client) => {
                        await client.lpush(key, ["done"]);
                    });

                    // Blocking command should complete successfully (not be killed)
                    const result = await blockingPromise;
                    expect(result).toEqual([key, "done"]);
                } finally {
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "abandon detection discards inactive clients",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 2,
                    minIdle: 1,
                    abandonTimeoutMs: 1000, // 1 second
                });
                await waitForIdle(pool, 1);

                try {
                    // Acquire and hold without sending commands
                    const client = await pool.acquire();
                    const originalId = client.getClientId();
                    expect(pool.activeCount).toBe(1);

                    // Wait for abandon monitor to discard (timeout + scan interval)
                    await new Promise((r) => setTimeout(r, 2000));

                    // Trigger drain by acquiring again
                    const client2 = await pool.acquire();

                    // Original client should have been discarded
                    expect(client2.getClientId()).not.toBe(originalId);
                    await pool.release(client2);
                } finally {
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "a reclaimed borrow fails with ClosingError and its connection closes",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 1,
                    minIdle: 1,
                    abandonTimeoutMs: 300,
                });
                await waitForIdle(pool, 1);
                const observer =
                    await GlideClient.createClient(standaloneConfig);

                try {
                    const client = (await pool.acquire()) as GlideClient;
                    const connection = String(
                        await client.customCommand(["CLIENT", "ID"]),
                    );
                    const listed = async () =>
                        String(
                            await observer.customCommand([
                                "CLIENT",
                                "LIST",
                                "ID",
                                connection,
                            ]),
                        );

                    const deadline = Date.now() + 5000;

                    while (pool.totalCount > 0 && Date.now() < deadline) {
                        await new Promise((r) => setTimeout(r, 100));
                    }

                    expect(pool.totalCount).toBe(0);
                    await expect(client.ping()).rejects.toThrow(ClosingError);

                    while ((await listed()) && Date.now() < deadline) {
                        await new Promise((r) => setTimeout(r, 100));
                    }

                    expect(await listed()).toBe("");
                    await pool.release(client);
                } finally {
                    observer.close();
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "does not exceed maxSize during concurrent acquire while release is resetting",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 1,
                    minIdle: 1,
                });
                await waitForIdle(pool, 1);

                try {
                    const firstClient = await pool.acquire();

                    // release() is async (state reset). Concurrent acquires should
                    // not create extra clients beyond maxSize.
                    const releasePromise = pool.release(firstClient);
                    const secondClient = await pool.acquire();
                    await releasePromise;

                    expect(pool.getMetrics().total).toBeLessThanOrEqual(1);
                    await pool.release(secondClient);
                } finally {
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "does not exceed maxSize when a borrow burst races warmup",
            async () => {
                const maxSize = 4;
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize,
                    minIdle: maxSize,
                    acquireTimeoutS: 10,
                });

                // Deliberately no waitForIdle: warmup connects asynchronously and
                // racing that window is the point. An acquirer arriving before the
                // warmup connections were counted used to read room below maxSize
                // and spawn a redundant on-demand client, leaving surplus idle
                // connections the pool never reclaimed.
                try {
                    const errors: Error[] = [];
                    await Promise.all(
                        Array.from({ length: 16 }, () =>
                            (async () => {
                                for (let i = 0; i < 5; i++) {
                                    await pool.borrow(async (client) => {
                                        await (client as GlideClient).ping();
                                    });
                                }
                            })().catch((e: Error) => errors.push(e)),
                        ),
                    );
                    expect(errors).toHaveLength(0);

                    // Quiesce so totalCount is settled, not mid-release.
                    const deadline = Date.now() + 5000;

                    while (
                        pool.idleCount !== pool.totalCount &&
                        Date.now() < deadline
                    ) {
                        await new Promise((r) => setTimeout(r, 50));
                    }

                    expect(pool.totalCount).toBeLessThanOrEqual(maxSize);
                    expect(pool.idleCount).toBeLessThanOrEqual(maxSize);
                } finally {
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "release with a blocking command in flight does not lose later data",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 1,
                    minIdle: 1,
                });
                const observer =
                    await GlideClient.createClient(standaloneConfig);
                const key = makeKey(false, "jobs");

                try {
                    await waitForIdle(pool);
                    const first = (await pool.acquire()) as GlideClient;
                    const firstId = Number(
                        await first.customCommand(["CLIENT", "ID"]),
                    );
                    const blocked = first.blpop([key], 0);
                    await waitForClientList(
                        observer,
                        firstId,
                        (line) => line.includes("cmd=blpop "),
                        "BLPOP never blocked",
                    );
                    const abandoned =
                        expect(blocked).rejects.toThrow(ClosingError);
                    await pool.release(first);
                    await abandoned;

                    const second = (await pool.acquire()) as GlideClient;
                    const secondId = Number(
                        await second.customCommand(["CLIENT", "ID"]),
                    );
                    const reply = second.blpop([key], 5);
                    await waitForClientList(
                        observer,
                        secondId,
                        (line) => line.includes("cmd=blpop "),
                        "second BLPOP never blocked",
                    );
                    await observer.lpush(key, ["job-1"]);

                    expect(await reply).toEqual([key, "job-1"]);
                    await pool.release(second);
                } finally {
                    await observer.del([key]);
                    observer.close();
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "close fails a command in flight on a borrowed client",
            async () => {
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 1,
                    minIdle: 1,
                });
                const observer =
                    await GlideClient.createClient(standaloneConfig);
                const key = makeKey(false, "paused");

                try {
                    await waitForIdle(pool);
                    const client = (await pool.acquire()) as GlideClient;
                    const id = Number(
                        await client.customCommand(["CLIENT", "ID"]),
                    );
                    // Shorter than the 5 s requestTimeout, so the SET can't time out.
                    await observer.customCommand([
                        "CLIENT",
                        "PAUSE",
                        "2000",
                        "WRITE",
                    ]);
                    const set = client.set(key, "value");
                    await waitForClientList(
                        observer,
                        id,
                        (line) => line.includes("cmd=set "),
                        "SET never reached the server",
                    );

                    pool.close();

                    await expect(set).rejects.toThrow(ClosingError);
                    await expect(set).rejects.toThrow("Pool was closed");
                } finally {
                    await observer.customCommand(["CLIENT", "UNPAUSE"]);
                    await observer.del([key]);
                    observer.close();
                    pool.close();
                }
            },
            TIMEOUT,
        );

        it(
            "ordinary-client close does not evict pooled clients",
            async () => {
                // On Node the collision damages registry-mediated paths: acquire()
                // resolves the pooled client from the scope registry (pool_build_handle
                // -> scope::get_parent_client), which an ordinary close with a colliding
                // id would have removed. So create and close ordinary clients BEFORE and
                // BETWEEN acquires, and re-resolve each pooled client after a close — not
                // just drive already-built handles, which never touch the registry. The
                // deterministic cross-counter guarantee is the Rust unit test
                // ordinary_and_pooled_ids_share_one_sequence; this is the E2E scenario.
                const pool = await ClientPool.create(standaloneConfig, {
                    maxSize: 3,
                    minIdle: 1,
                });
                await waitForIdle(pool, 1);

                // Open and close ordinary clients up front, advancing the ordinary-id
                // allocator before any pooled id is resolved from the registry.
                for (let i = 0; i < 5; i++) {
                    const ordinary =
                        await GlideClient.createClient(standaloneConfig);
                    ordinary.close();
                }

                // Each borrow re-resolves the pooled client through the registry; a
                // close between borrows must not have evicted it.
                for (let round = 0; round < 3; round++) {
                    const client = await pool.acquire();
                    const key = makeKey(false, `round-${round}`);
                    await client.set(key, "alive");
                    expect(await client.get(key)).toBe("alive");
                    await pool.release(client);

                    const ordinary =
                        await GlideClient.createClient(standaloneConfig);
                    ordinary.close();
                }

                pool.close();
            },
            TIMEOUT,
        );
    });
});

describe("Pool credential provider guard", () => {
    const config = (provider: unknown) =>
        ({
            addresses: [{ host: "invalid.example", port: 1 }],
            credentials: {
                username: "iam-user",
                iamConfig: {
                    clusterName: "cluster",
                    service: ServiceType.Elasticache,
                    region: "us-east-1",
                    credentialProvider: provider,
                },
            },
        }) as unknown as GlideClientConfiguration;

    it("rejects a custom provider before native pool creation", async () => {
        await expect(
            ClientPool.create(
                config(() => ({
                    accessKeyId: "access",
                    secretAccessKey: "secret",
                })),
            ),
        ).rejects.toThrow("cannot use a custom IAM credentials provider");
    });

    it("rejects a malformed provider before native pool creation", async () => {
        await expect(ClientPool.create(config("invalid"))).rejects.toThrow(
            "credentialProvider must be a function",
        );
    });
});
