/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */

import {
    GlideClient,
    GlideClientConfiguration,
    Logger,
    PubSubMsg,
} from "@valkey/valkey-glide";

// Standalone mode: list the primary, plus any replicas you want to read from.
// For a cluster, use GlideClusterClient instead; one seed node is enough because
// the client discovers the rest of the topology on its own.
const addresses = [{ host: "localhost", port: 6379 }];

/** Rejects after `ms` milliseconds, so the example never hangs. */
function failAfter(ms: number, what: string): Promise<never> {
    return new Promise((_, reject) => {
        setTimeout(
            () => reject(new Error(`Timed out waiting for ${what}`)),
            ms,
        ).unref();
    });
}

/**
 * Subscriber 1: channels and patterns are set when the client is created,
 * and every incoming message is handed to a callback.
 *
 * Returns the client and a promise that resolves once `expected` messages
 * have arrived, so the caller can wait for them instead of sleeping.
 */
async function createCallbackSubscriber(expected: number) {
    let done!: () => void;
    const allReceived = new Promise<void>((resolve) => (done = resolve));
    let count = 0;

    const client = await GlideClient.createClient({
        addresses,
        // Set request timeout - recommended to configure based on your use case.
        requestTimeout: 500,
        pubsubSubscriptions: {
            channelsAndPatterns: {
                [GlideClientConfiguration.PubSubChannelModes.Exact]: new Set([
                    "news",
                ]),
                [GlideClientConfiguration.PubSubChannelModes.Pattern]: new Set([
                    "alerts.*",
                ]),
            },
            // `context` is passed to every callback call unchanged.
            context: { name: "callback-subscriber" },
            callback: (msg: PubSubMsg, context: { name: string }) => {
                const via = msg.pattern ? ` (pattern ${msg.pattern})` : "";
                Logger.log(
                    "info",
                    context.name,
                    `${msg.channel}${via}: ${msg.message}`,
                );
                if (++count === expected) done();
            },
        },
    });

    return { client, allReceived };
}

/**
 * Subscriber 2: created without subscriptions and subscribed at runtime.
 * With no callback configured, messages are read with getPubSubMessage().
 */
async function createPollingSubscriber() {
    const client = await GlideClient.createClient({
        addresses,
        requestTimeout: 500,
    });
    try {
        // Waits up to 1 second for the server to confirm the subscription.
        await client.subscribe(new Set(["news"]), 1000);
    } catch (error) {
        client.close();
        throw error;
    }

    return client;
}

async function main() {
    Logger.setLoggerConfig("info");

    let callbackSubscriber: GlideClient | undefined;
    let pollingSubscriber: GlideClient | undefined;
    let publisher: GlideClient | undefined;

    try {
        // Expects one message on "news" and one matching "alerts.*".
        const callback = await createCallbackSubscriber(2);
        callbackSubscriber = callback.client;
        pollingSubscriber = await createPollingSubscriber();
        // A subscribed GLIDE client can still run regular commands, so a separate
        // publisher is not required. It is used here to keep the roles apart.
        publisher = await GlideClient.createClient({
            addresses,
            requestTimeout: 500,
        });

        const receivers = await publisher.publish("Hello from GLIDE", "news");
        Logger.log(
            "info",
            "publisher",
            `"news" reached ${receivers} subscriber(s)`,
        );
        // Only the callback subscriber listens on "alerts.*".
        await publisher.publish("Disk almost full", "alerts.disk");

        const polled = await Promise.race([
            pollingSubscriber.getPubSubMessage(),
            failAfter(5000, "the polling subscriber"),
        ]);
        Logger.log(
            "info",
            "polling-subscriber",
            `${polled.channel}: ${polled.message}`,
        );

        await Promise.race([
            callback.allReceived,
            failAfter(5000, "the callback subscriber"),
        ]);
    } finally {
        callbackSubscriber?.close();
        pollingSubscriber?.close();
        publisher?.close();
    }
}

main().catch((error) => console.error(error));
