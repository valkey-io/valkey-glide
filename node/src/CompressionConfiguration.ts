/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */

import { ConfigurationError } from "./Errors";

/**
 * Compression backend to use for automatic value compression.
 */
export enum CompressionBackend {
    /** Use zstd compression backend. */
    ZSTD = 0,
    /** Use lz4 compression backend. */
    LZ4 = 1,
}

/** Minimum allowed value for minCompressionSize (header size + 1). */
const MIN_COMPRESSED_SIZE = 6;

/** Default minimum size in bytes for values to be compressed. */
const DEFAULT_MIN_COMPRESSION_SIZE = 64;

/**
 * Configuration for automatic compression of values sent to the server.
 *
 * When compression is enabled, values that meet the minimum size threshold
 * will be automatically compressed before being sent to the server and
 * decompressed when retrieved.
 *
 * For supported commands, see
 * {@link https://github.com/valkey-io/valkey-glide/blob/main/glide-core/src/request_type.rs|compression_behavior()}.
 *
 * For incompatible commands, see
 * {@link https://github.com/valkey-io/valkey-glide/blob/main/glide-core/src/request_type.rs|compression_incompatibility_reason()}.
 *
 * @example
 * ```typescript
 * // Enable compression with defaults (ZSTD, 64 byte threshold)
 * const config: CompressionConfiguration = { enabled: true };
 *
 * // Enable compression with LZ4 backend and custom threshold
 * const config: CompressionConfiguration = {
 *     enabled: true,
 *     backend: CompressionBackend.LZ4,
 *     minCompressionSize: 128,
 * };
 *
 * // Enable compression with custom max decompressed size limit
 * const config: CompressionConfiguration = {
 *     enabled: true,
 *     maxDecompressedSize: 100 * 1024 * 1024, // 100MB limit
 * };
 * ```
 */
export interface CompressionConfiguration {
    /**
     * Whether compression is enabled. Required; set to `false` to turn compression off.
     */
    enabled: boolean;
    /**
     * The compression backend to use. Defaults to ZSTD.
     */
    backend?: CompressionBackend;
    /**
     * The compression level. If not set, the backend's default level is used.
     * Valid ranges are backend-specific and validated by the Rust core.
     * ZSTD: -131072 to 22 (default 3). LZ4: -128 to 12 (default 0).
     */
    compressionLevel?: number;
    /**
     * Minimum size in bytes for values to be compressed.
     * Values smaller than this will not be compressed.
     * Must be at least 6 bytes. Defaults to 64 bytes.
     */
    minCompressionSize?: number;
    /**
     * Maximum allowed size in bytes for decompressed data.
     * This limit prevents decompression bombs (maliciously crafted compressed data
     * that expands to huge sizes).
     * It applies to each reply as a whole: all compressed values in one MGET or batch reply count toward it together.
     * If not set, defaults to 512MB (matching Valkey's proto-max-bulk-len).
     */
    maxDecompressedSize?: number;
}

/**
 * Validates a CompressionConfiguration and throws ConfigurationError if invalid.
 * @internal
 */
export function validateCompressionConfiguration(
    config: CompressionConfiguration,
): void {
    const minSize = config.minCompressionSize ?? DEFAULT_MIN_COMPRESSION_SIZE;

    if (minSize < MIN_COMPRESSED_SIZE) {
        throw new ConfigurationError(
            `minCompressionSize must be at least ${MIN_COMPRESSED_SIZE} bytes`,
        );
    }

    if (
        config.compressionLevel !== undefined &&
        !Number.isInteger(config.compressionLevel)
    ) {
        throw new ConfigurationError("compressionLevel must be an integer");
    }

    if (
        config.maxDecompressedSize !== undefined &&
        config.maxDecompressedSize <= 0
    ) {
        throw new ConfigurationError("maxDecompressedSize must be positive");
    }
}

/**
 * Converts a CompressionConfiguration to the protobuf format.
 * @internal
 */
export function compressionConfigToProtobuf(
    config: CompressionConfiguration,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    connection_request: any,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
): any {
    validateCompressionConfiguration(config);

    const proto: Record<string, unknown> = {
        enabled: config.enabled,
        backend: config.backend ?? CompressionBackend.ZSTD,
        minCompressionSize:
            config.minCompressionSize ?? DEFAULT_MIN_COMPRESSION_SIZE,
    };

    if (config.compressionLevel !== undefined) {
        proto.compressionLevel = config.compressionLevel;
    }

    // Handle maxDecompressedSize:
    // - undefined = don't set field, let Rust use its default (512MB)
    // - number > 0 = use that value
    if (config.maxDecompressedSize !== undefined) {
        proto.maxDecompressedSize = config.maxDecompressedSize;
    }

    return connection_request.CompressionConfig.create(proto);
}
