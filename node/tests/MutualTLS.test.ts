/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */

import { afterAll, beforeAll, describe, expect, it } from "@jest/globals";
import * as fs from "fs";
import { ValkeyCluster } from "../../utils/TestUtils.js";
import {
    GlideClient,
    GlideClusterClient,
    GlideMonitorClient,
    Logger,
    ProtocolVersion,
} from "../build-ts";
import {
    getCaCertificateData,
    getClientConfigurationOption,
} from "./TestUtilities";

const TIMEOUT = 50000;
const CLUSTER_CREATION_TIMEOUT = 120000;
const TLS_REQUEST_TIMEOUT = 10000;

/**
 * Load a PEM file from utils/tls_crts, resolving the path the same way
 * getCaCertificateData does. Kept local since it is only used by these tests.
 */
function readTlsFile(name: string): Buffer {
    return fs.readFileSync(`${process.cwd()}/../utils/tls_crts/${name}`);
}

/**
 * ValkeyCluster.createCluster calls a version-fetch callback right after the
 * cluster comes up. The default getServerVersion opens a client, and any such
 * client on an mTLS-required server has to present a client certificate or
 * the TLS handshake is dropped. Insecure TLS does not help; it only skips
 * server-certificate verification on the client side. This stub satisfies
 * the callback signature without opening a connection.
 */
const skipVersionFetch = async (): Promise<string> => "";

describe("mTLS integration", () => {
    let mtlsCluster: ValkeyCluster;
    let caCertData: Buffer;
    let clientCert: Buffer;
    let clientKey: Buffer;

    beforeAll(async () => {
        mtlsCluster = await ValkeyCluster.createCluster(
            false,
            1,
            0,
            skipVersionFetch,
            true,
            undefined,
            undefined,
            true,
        );

        caCertData = getCaCertificateData();
        clientCert = readTlsFile("server.crt");
        clientKey = readTlsFile("server.key");
    }, CLUSTER_CREATION_TIMEOUT);

    afterAll(async () => {
        try {
            if (mtlsCluster) {
                await mtlsCluster.close();
            }
        } catch (error) {
            Logger.log(
                "warn",
                "MutualTLS",
                "Error closing mTLS cluster",
                error as Error,
            );
        }
    });

    it(
        "client with cert+key accepted by server requiring client cert",
        async () => {
            const client = await GlideClient.createClient({
                ...getClientConfigurationOption(
                    mtlsCluster.getAddresses(),
                    ProtocolVersion.RESP3,
                    { requestTimeout: TLS_REQUEST_TIMEOUT },
                ),
                useTLS: true,
                advancedConfiguration: {
                    tlsAdvancedConfiguration: {
                        rootCertificates: caCertData,
                        mutualTls: {
                            kind: "bytes",
                            clientCertificate: clientCert,
                            clientKey: clientKey,
                        },
                    },
                },
            });

            try {
                const result = await client.ping();
                expect(result).toBe("PONG");
            } finally {
                await client.close();
            }
        },
        TIMEOUT,
    );

    it(
        "monitor client with cert+key receives commands from server requiring client cert",
        async () => {
            const config = {
                ...getClientConfigurationOption(
                    mtlsCluster.getAddresses(),
                    ProtocolVersion.RESP2,
                    { requestTimeout: TLS_REQUEST_TIMEOUT },
                ),
                useTLS: true,
                advancedConfiguration: {
                    tlsAdvancedConfiguration: {
                        rootCertificates: caCertData,
                        mutualTls: {
                            kind: "bytes" as const,
                            clientCertificate: clientCert,
                            clientKey: clientKey,
                        },
                    },
                },
            };
            const monitor = await GlideMonitorClient.create(config);

            try {
                const client = await GlideClient.createClient(config);

                try {
                    const key = `monitor_mtls_${Date.now()}`;
                    await client.set(key, "value");
                    let line = await monitor.getNextMessage();

                    while (line.command.toLowerCase() !== "set") {
                        line = await monitor.getNextMessage();
                    }

                    expect(line.args[0]).toBe(key);
                } finally {
                    client.close();
                }
            } finally {
                await monitor.close();
            }
        },
        TIMEOUT,
    );

    it(
        "client without cert+key rejected by server requiring client cert",
        async () => {
            await expect(
                GlideClient.createClient({
                    ...getClientConfigurationOption(
                        mtlsCluster.getAddresses(),
                        ProtocolVersion.RESP3,
                        { requestTimeout: TLS_REQUEST_TIMEOUT },
                    ),
                    useTLS: true,
                    advancedConfiguration: {
                        tlsAdvancedConfiguration: {
                            rootCertificates: caCertData,
                        },
                    },
                }),
            ).rejects.toThrow();
        },
        TIMEOUT,
    );
});

describe("mTLS integration (cluster)", () => {
    let mtlsCluster: ValkeyCluster;
    let caCertData: Buffer;
    let clientCert: Buffer;
    let clientKey: Buffer;

    beforeAll(async () => {
        mtlsCluster = await ValkeyCluster.createCluster(
            true,
            3,
            1,
            skipVersionFetch,
            true,
            undefined,
            undefined,
            true,
        );

        caCertData = getCaCertificateData();
        clientCert = readTlsFile("server.crt");
        clientKey = readTlsFile("server.key");
    }, CLUSTER_CREATION_TIMEOUT);

    afterAll(async () => {
        try {
            if (mtlsCluster) {
                await mtlsCluster.close();
            }
        } catch (error) {
            Logger.log(
                "warn",
                "MutualTLS",
                "Error closing mTLS cluster",
                error as Error,
            );
        }
    });

    it(
        "cluster client with cert+key accepted by server requiring client cert",
        async () => {
            const client = await GlideClusterClient.createClient({
                ...getClientConfigurationOption(
                    mtlsCluster.getAddresses(),
                    ProtocolVersion.RESP3,
                    { requestTimeout: TLS_REQUEST_TIMEOUT },
                ),
                useTLS: true,
                advancedConfiguration: {
                    tlsAdvancedConfiguration: {
                        rootCertificates: caCertData,
                        mutualTls: {
                            kind: "bytes",
                            clientCertificate: clientCert,
                            clientKey: clientKey,
                        },
                    },
                },
            });

            try {
                const result = await client.ping();
                expect(result).toBe("PONG");
            } finally {
                await client.close();
            }
        },
        TIMEOUT,
    );

    it(
        "cluster client without cert+key rejected by server requiring client cert",
        async () => {
            await expect(
                GlideClusterClient.createClient({
                    ...getClientConfigurationOption(
                        mtlsCluster.getAddresses(),
                        ProtocolVersion.RESP3,
                        { requestTimeout: TLS_REQUEST_TIMEOUT },
                    ),
                    useTLS: true,
                    advancedConfiguration: {
                        tlsAdvancedConfiguration: {
                            rootCertificates: caCertData,
                        },
                    },
                }),
            ).rejects.toThrow();
        },
        TIMEOUT,
    );
});
