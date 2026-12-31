/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 *
 * Isolated Execution Scope for Node.js.
 *
 * Commands go through glide-core's scope module via N-API:
 * - `scopeAcquire` → `glide_core::scope::acquire_scope_with_watchdog`
 * - `scopeExecute` → `glide_core::scope::execute_scope_command`
 * - `scopeRelease` → `glide_core::scope::release_scope`
 *
 * This gives us state tracking, cluster slot pinning, compression,
 * timeout, and zero-cost release — identical to Java/Python/Go.
 */

import { scopeExecute, scopeRelease } from "../build-ts/native";
import {
    type BaseClient,
    type GlideString,
    getRequestErrorClass,
} from "./BaseClient";
import { ClosingError, RequestError } from "./Errors";
import { acquireScope } from "./ScopeInternal.js";

// ─── Wire Format Serialization ───────────────────────────────────────────────

/**
 * Serialize a command into the wire format expected by glide-core::scope::deserialize_command.
 *
 * Wire format (little-endian):
 *   [4:cmd_name_len][cmd_name][4:num_args][4:arg1_len][arg1]...[4:argN_len][argN]
 */
function serializeCommand(cmdName: string, args: GlideString[]): Uint8Array {
    const encoder = new TextEncoder();
    const cmdBytes = encoder.encode(cmdName);

    let totalSize = 4 + cmdBytes.length + 4;
    const argBuffers: Uint8Array[] = [];

    for (const arg of args) {
        const buf =
            arg instanceof Buffer
                ? new Uint8Array(arg)
                : encoder.encode(arg as string);
        argBuffers.push(buf);
        totalSize += 4 + buf.length;
    }

    const buffer = new Uint8Array(totalSize);
    const view = new DataView(buffer.buffer);
    let offset = 0;

    view.setUint32(offset, cmdBytes.length, true);
    offset += 4;
    buffer.set(cmdBytes, offset);
    offset += cmdBytes.length;

    view.setUint32(offset, argBuffers.length, true);
    offset += 4;

    for (const argBuf of argBuffers) {
        view.setUint32(offset, argBuf.length, true);
        offset += 4;
        buffer.set(argBuf, offset);
        offset += argBuf.length;
    }

    return buffer;
}

// ─── Slot Computation ────────────────────────────────────────────────────────

/**
 * Compute the Redis cluster hash slot for a key (CRC16 mod 16384).
 * Handles hash tags: if the key contains {...}, only the content between
 * the first { and first } is hashed.
 */
function slotForKey(key: Buffer): number {
    const start = key.indexOf(0x7b); // '{'

    if (start !== -1) {
        const end = key.indexOf(0x7d, start + 1); // '}'

        if (end !== -1 && end !== start + 1) {
            key = key.subarray(start + 1, end);
        }
    }

    let crc = 0;

    for (const byte of key) {
        crc ^= byte << 8;

        for (let j = 0; j < 8; j++) {
            if (crc & 0x8000) {
                crc = ((crc << 1) ^ 0x1021) & 0xffff;
            } else {
                crc = (crc << 1) & 0xffff;
            }
        }
    }

    return crc % 16384;
}

// ─── Scope Errors ────────────────────────────────────────────────────────────

/**
 * The native `scopeAcquire` and `scopeExecute` rejections carry the core's
 * numeric `RequestErrorType` as a `<code>: ` prefix on the message (the napi
 * promise path pins the error's `code` to a napi status, so it cannot carry
 * ours). Strip it and give the error the class every other command path uses
 * for it.
 *
 * The native error takes the class's prototype instead of being copied into a
 * new error, as `restoreErrorPrototype` in `BaseClient.ts` does for errors
 * inside a reply: building a second error costs about 3 µs per failed command.
 * Reads `.message` by shape rather than `instanceof Error`: the rejection is
 * created in the addon's realm, so `instanceof` can be false under test runners
 * that isolate realms.
 */
function toScopeError(e: unknown): Error {
    if (typeof e !== "object" || e === null || !("message" in e)) {
        return new RequestError(String(e));
    }

    const error = e as Error;
    const message = String(error.message);
    const prefix = /^(\d+): /.exec(message);
    const ErrorClass = prefix
        ? getRequestErrorClass(Number(prefix[1]))
        : RequestError;

    Object.setPrototypeOf(error, ErrorClass.prototype);

    if (prefix) {
        error.message = message.slice(prefix[0].length);
    }

    return error;
}

// ─── IsolatedScope ───────────────────────────────────────────────────────────

/**
 * An isolated execution scope backed by glide-core's scope module.
 *
 * Each scope has a dedicated TCP connection managed by the Rust core.
 * Commands go through `execute_scope_command` which provides:
 * - Per-connection state tracking (WATCH, MULTI, SELECT, subscriptions)
 * - Cluster slot pinning (first keyed command pins the slot)
 * - Cross-slot rejection in cluster mode
 * - Compression/decompression using parent client settings
 * - Timeout handling via parent client's request_timeout
 * - Zero-cost release when state is clean
 *
 * @example
 * ```typescript
 * const scope = await IsolatedScope.acquire(client);
 * try {
 *     await scope.watch("key");
 *     const val = await scope.get("key");
 *     await scope.multi();
 *     await scope.set("key", "new_value");
 *     const result = await scope.exec();
 * } finally {
 *     scope.release();
 * }
 * ```
 */
export class IsolatedScope {
    private scopeId: number;
    private clientId: number;
    private released = false;

    private constructor(scopeId: number, clientId: number) {
        this.scopeId = scopeId;
        this.clientId = clientId;
    }

    /**
     * Acquire an isolated scope for a client.
     *
     * The core owns the wait: it returns once a connection is available, the
     * timeout passes, or a cause that waiting cannot fix is found.
     *
     * The connection request is taken from the client, whether it was created
     * directly or borrowed from a `ClientPool`.
     *
     * Prefer {@link BaseClient.scopedConnection} for the common case.
     *
     * @param client - A GlideClient or GlideClusterClient instance.
     * @param routingKey - In cluster mode, the key whose hash slot determines which node the scope connects to.
     * @param timeoutMs - Maximum time to wait for a scope, in milliseconds. Default: 5000.
     * @returns A new IsolatedScope.
     * @throws {TimeoutError} if no scope became available within `timeoutMs`.
     * @throws {ClosingError} if the client is closed, or was closed while waiting.
     * @throws {RequestError} if the client's configuration cannot produce a scoped connection.
     */
    static async acquire(
        client: BaseClient,
        routingKey?: string,
        timeoutMs?: number,
    ): Promise<IsolatedScope>;
    /**
     * Acquire an isolated scope for a client using an explicit connection request.
     *
     * @param client - A GlideClient or GlideClusterClient instance.
     * @param connectionRequestBytes - Serialized connection request to use for the scope's connection.
     * @param routingKey - In cluster mode, the key whose hash slot determines which node the scope connects to.
     * @param timeoutMs - Maximum time to wait for a scope, in milliseconds. Default: 5000.
     * @returns A new IsolatedScope.
     * @throws {TimeoutError} if no scope became available within `timeoutMs`.
     * @throws {ClosingError} if the client is closed, or was closed while waiting.
     * @throws {RequestError} if the client's configuration cannot produce a scoped connection.
     */
    static async acquire(
        client: BaseClient,
        connectionRequestBytes: Uint8Array,
        routingKey?: string,
        timeoutMs?: number,
    ): Promise<IsolatedScope>;
    static async acquire(
        client: BaseClient,
        bytesOrRoutingKey?: Uint8Array | string,
        routingKeyOrTimeoutMs?: string | number,
        timeoutMs = 5000,
    ): Promise<IsolatedScope> {
        // Normalize the overloaded arguments. When the second argument is a
        // Uint8Array it is an explicit connection request; otherwise it is the
        // routing key and the bytes are derived from the client.
        let explicitBytes: Uint8Array | undefined;
        let routingKey: string | undefined;

        if (bytesOrRoutingKey instanceof Uint8Array) {
            // acquire(client, bytes, routingKey?, timeoutMs?)
            explicitBytes = bytesOrRoutingKey;
            routingKey = routingKeyOrTimeoutMs as string | undefined;
        } else {
            // acquire(client, routingKey?, timeoutMs?)
            routingKey = bytesOrRoutingKey;

            if (typeof routingKeyOrTimeoutMs === "number") {
                timeoutMs = routingKeyOrTimeoutMs;
            }
        }

        // Get the client_id from the handle (registered in Rust scope registry)
        const clientId = client.getClientId();

        if (clientId < 0) {
            throw new ClosingError(
                "Client does not have a valid handle. Ensure it was created via createClient() or borrowed from a ClientPool, and is still open.",
            );
        }

        // Optional routing key: omitted leaves a cluster scope unconstrained (any
        // primary). An explicit key (including "") is present and hashed, so slot 0
        // is a real value — matching the Python/Java bindings (Go treats "" as
        // absent, forced by its string type).
        const hasRoutingSlot = routingKey !== undefined;
        const routingSlot =
            routingKey !== undefined ? slotForKey(Buffer.from(routingKey)) : 0;

        // The native parameter is a u32; napi truncates, so a negative value
        // would wait ~49 days. Negative means no wait, as in Go and Java.
        const clampedTimeoutMs = Math.min(Math.max(0, timeoutMs), 0xffff_ffff);

        let scopeId: number;

        try {
            scopeId = await acquireScope(
                client,
                clientId,
                hasRoutingSlot,
                routingSlot,
                clampedTimeoutMs,
                explicitBytes,
            );
        } catch (e) {
            // An acquire fails rarely, so it builds a new error to keep the
            // caller's stack, which the native error does not have.
            const error = toScopeError(e);
            throw new (error.constructor as typeof RequestError)(error.message);
        }

        return new IsolatedScope(scopeId, clientId);
    }

    /** Whether this scope has been released. */
    get isReleased(): boolean {
        return this.released;
    }

    /**
     * Execute a command on this scope via glide-core.
     *
     * @param command - Command name (e.g., "GET", "SET", "WATCH").
     * @param args - Command arguments.
     * @returns Result as string, or null for nil.
     * @throws The error class the client raises for the same failure: {@link RequestError}
     * for an error reply, and {@link ClosingError} once the scope's connection is gone.
     */
    async executeCommand(
        command: string,
        ...args: GlideString[]
    ): Promise<string | null> {
        if (this.released) {
            throw new Error("Scope has been released");
        }

        const cmdBytes = serializeCommand(command, args);

        try {
            return await scopeExecute(this.scopeId, this.clientId, cmdBytes);
        } catch (e) {
            throw toScopeError(e);
        }
    }

    // ─── WATCH/MULTI/EXEC ────────────────────────────────────────────────────

    /** WATCH one or more keys for optimistic locking. */
    async watch(...keys: string[]): Promise<string | null> {
        return this.executeCommand("WATCH", ...keys);
    }

    /** UNWATCH all watched keys. */
    async unwatch(): Promise<string | null> {
        return this.executeCommand("UNWATCH");
    }

    /** Begin a MULTI transaction block. */
    async multi(): Promise<string | null> {
        return this.executeCommand("MULTI");
    }

    /**
     * Execute the MULTI transaction.
     * Returns null if WATCH detected a conflict (transaction aborted).
     */
    async exec(): Promise<string | null> {
        return this.executeCommand("EXEC");
    }

    /** DISCARD the current transaction. */
    async discard(): Promise<string | null> {
        return this.executeCommand("DISCARD");
    }

    // ─── Data Commands ───────────────────────────────────────────────────────

    /** GET a key's value. */
    async get(key: string): Promise<string | null> {
        return this.executeCommand("GET", key);
    }

    /** SET a key to a value. */
    async set(key: string, value: string): Promise<string | null> {
        return this.executeCommand("SET", key, value);
    }

    /** INCREMENT a key's integer value by 1. */
    async incr(key: string): Promise<string | null> {
        return this.executeCommand("INCR", key);
    }

    /** DEL one or more keys. */
    async del(...keys: string[]): Promise<string | null> {
        return this.executeCommand("DEL", ...keys);
    }

    // ─── Server Commands ─────────────────────────────────────────────────────

    /** PING the server. */
    async ping(): Promise<string | null> {
        return this.executeCommand("PING");
    }

    /** SELECT a database by index. */
    async select(db: number): Promise<string | null> {
        return this.executeCommand("SELECT", db.toString());
    }

    // ─── Lifecycle ───────────────────────────────────────────────────────────

    /**
     * Release this scope back to the connection pool.
     *
     * Goes through `glide_core::scope::release_scope` which handles:
     * - Zero-cost release if state is clean
     * - Async cleanup (DISCARD + UNWATCH + SELECT) if dirty
     * - Connection returned to pool for reuse
     *
     * Safe to call multiple times (idempotent).
     */
    release(): void {
        if (!this.released) {
            this.released = true;
            scopeRelease(this.scopeId, this.clientId);
        }
    }

    /** Alias for release(). */
    close(): void {
        this.release();
    }
}
