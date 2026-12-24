// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Compression module providing automatic compression and decompression capabilities
//! for Valkey Glide client operations.

use std::borrow::Cow;
use std::fmt;

use crate::request_type::RequestType;
use glide_logger::log_warn_rate_limited;
use glide_telemetry::Telemetry;

/// Detailed compression error with context for debugging
#[derive(Debug, Clone, PartialEq)]
pub enum CompressionError {
    /// Compression operation failed with detailed context
    CompressionFailed {
        backend: String,
        level: Option<i32>,
        data_size: usize,
        reason: String,
    },
    /// Decompression operation failed with detailed context
    DecompressionFailed {
        backend: String,
        data_size: usize,
        reason: String,
    },
    /// Decompressed size exceeds the configured maximum (decompression bomb protection)
    SizeLimitExceeded(SizeLimitExceeded),
    /// Unsupported compression backend
    UnsupportedBackend { backend_name: String },
    /// Invalid compression configuration
    InvalidConfiguration { backend: String, reason: String },
    /// Command is incompatible with compression
    IncompatibleCommand { command: String, reason: String },
}

impl std::fmt::Display for CompressionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompressionError::CompressionFailed {
                backend,
                level,
                data_size,
                reason,
            } => {
                write!(
                    f,
                    "Compression operation failed: {} encoding failed",
                    backend.to_uppercase()
                )?;
                if let Some(lvl) = level {
                    write!(f, " at level {}", lvl)?;
                }
                write!(f, " for {} data", format_size(*data_size))?;
                if !reason.is_empty() {
                    write!(f, ": {}", reason)?;
                }
                Ok(())
            }
            CompressionError::DecompressionFailed {
                backend,
                data_size,
                reason,
            } => {
                write!(
                    f,
                    "Decompression operation failed: {} decoding failed for {} data",
                    backend.to_uppercase(),
                    format_size(*data_size)
                )?;
                if !reason.is_empty() {
                    write!(f, ": {}", reason)?;
                }
                Ok(())
            }
            CompressionError::SizeLimitExceeded(limit) => limit.fmt(f),
            CompressionError::UnsupportedBackend { backend_name } => {
                write!(f, "Unsupported compression backend: '{}'", backend_name)
            }
            CompressionError::InvalidConfiguration { backend, reason } => {
                write!(
                    f,
                    "Invalid compression configuration for '{}': {}",
                    backend, reason
                )
            }
            CompressionError::IncompatibleCommand { command, reason } => {
                write!(
                    f,
                    "Command '{}' is incompatible with compression: {}",
                    command, reason
                )
            }
        }
    }
}

impl std::error::Error for CompressionError {}

/// Decompressing a reply would exceed `max_decompressed_size`.
///
/// The read path returns this instead of `CompressionError` so that no caller can classify a
/// decompression failure differently from `decompress_or_keep`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeLimitExceeded {
    /// Backend that decoded the value that crossed the limit.
    pub backend: String,
    /// Compressed size of the value that crossed the limit.
    pub compressed_size: usize,
    /// Decompressed size of the reply up to and including that value. ZSTD stops reading soon
    /// after crossing the limit, so for ZSTD this is a lower bound.
    pub decompressed_size: usize,
    /// The configured `max_decompressed_size`.
    pub max_size: usize,
}

impl std::fmt::Display for SizeLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Decompression size limit exceeded: {} decompression of {} data would bring this request's \
            decompressed values to at least {}, exceeding the maximum allowed size of {}. \
            To handle larger values, increase 'maxDecompressedSize' in your compression configuration \
            or read fewer values per call.",
            self.backend.to_uppercase(),
            format_size(self.compressed_size),
            format_size(self.decompressed_size),
            format_size(self.max_size)
        )
    }
}

impl std::error::Error for SizeLimitExceeded {}

impl From<SizeLimitExceeded> for CompressionError {
    fn from(limit: SizeLimitExceeded) -> Self {
        CompressionError::SizeLimitExceeded(limit)
    }
}

impl From<SizeLimitExceeded> for redis::RedisError {
    fn from(limit: SizeLimitExceeded) -> Self {
        redis::RedisError::from((
            redis::ErrorKind::IoError,
            "Decompression error",
            limit.to_string(),
        ))
    }
}

impl CompressionError {
    pub fn compression_failed(
        backend: &str,
        level: Option<i32>,
        data_size: usize,
        reason: impl Into<String>,
    ) -> Self {
        Self::CompressionFailed {
            backend: backend.to_string(),
            level,
            data_size,
            reason: reason.into(),
        }
    }

    pub fn decompression_failed(
        backend: &str,
        data_size: usize,
        reason: impl Into<String>,
    ) -> Self {
        Self::DecompressionFailed {
            backend: backend.to_string(),
            data_size,
            reason: reason.into(),
        }
    }

    pub fn unsupported_backend(backend_name: impl Into<String>) -> Self {
        Self::UnsupportedBackend {
            backend_name: backend_name.into(),
        }
    }

    pub fn invalid_configuration(backend: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidConfiguration {
            backend: backend.into(),
            reason: reason.into(),
        }
    }

    pub fn incompatible_command(command: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::IncompatibleCommand {
            command: command.into(),
            reason: reason.into(),
        }
    }

    pub fn size_limit_exceeded(
        backend: impl Into<String>,
        compressed_size: usize,
        decompressed_size: usize,
        max_size: usize,
    ) -> Self {
        Self::SizeLimitExceeded(SizeLimitExceeded {
            backend: backend.into(),
            compressed_size,
            decompressed_size,
            max_size,
        })
    }

    /// Returns the backend name associated with this error
    pub fn backend(&self) -> &str {
        match self {
            CompressionError::CompressionFailed { backend, .. } => backend,
            CompressionError::DecompressionFailed { backend, .. } => backend,
            CompressionError::SizeLimitExceeded(limit) => &limit.backend,
            CompressionError::InvalidConfiguration { backend, .. } => backend,
            CompressionError::UnsupportedBackend { backend_name } => backend_name,
            CompressionError::IncompatibleCommand { .. } => "",
        }
    }

    /// Returns true if this error is an IncompatibleCommand error.
    /// These errors should be propagated to the user rather than logged and ignored.
    pub fn is_incompatible_command(&self) -> bool {
        matches!(self, CompressionError::IncompatibleCommand { .. })
    }
}

/// Format byte size in human-readable format
fn format_size(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = KB * 1024;
    const GB: usize = MB * 1024;

    if bytes >= GB {
        format!("{:.2}GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2}MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2}KB", bytes as f64 / KB as f64)
    } else {
        format!("{}B", bytes)
    }
}

pub type CompressionResult<T> = Result<T, CompressionError>;

pub trait CompressionBackend: Send + Sync + fmt::Debug {
    fn compress(&self, data: &[u8], level: Option<i32>) -> CompressionResult<Vec<u8>>;
    /// Decompress data with a size limit to prevent decompression bombs.
    /// If the decompressed data would exceed `max_size`, returns an error.
    fn decompress(&self, data: &[u8], max_size: usize) -> CompressionResult<Vec<u8>>;
    fn is_compressed(&self, data: &[u8]) -> bool;
    fn backend_name(&self) -> &'static str;
    fn default_level(&self) -> Option<i32>;
    fn backend_id(&self) -> u8;
    fn validate_compression_level(&self, level: Option<i32>) -> CompressionResult<()>;
}

/// A compression backend.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompressionBackendType {
    Zstd = 0,
    Lz4 = 1,
}

impl CompressionBackendType {
    pub fn backend_id(&self) -> u8 {
        match self {
            CompressionBackendType::Zstd => 0x01,
            CompressionBackendType::Lz4 => 0x02,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            CompressionBackendType::Zstd => "zstd",
            CompressionBackendType::Lz4 => "lz4",
        }
    }

    pub fn default_level(&self) -> Option<i32> {
        match self {
            CompressionBackendType::Zstd => Some(3),
            CompressionBackendType::Lz4 => Some(0), // LZ4 default compression
        }
    }
}

impl std::fmt::Display for CompressionBackendType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.backend_name())
    }
}

impl std::str::FromStr for CompressionBackendType {
    type Err = CompressionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "zstd" => Ok(CompressionBackendType::Zstd),
            "lz4" => Ok(CompressionBackendType::Lz4),
            _ => Err(CompressionError::unsupported_backend(s)),
        }
    }
}

/// Default maximum decompressed size (512MB, matching Valkey's proto-max-bulk-len)
pub const DEFAULT_MAX_DECOMPRESSED_SIZE: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct CompressionConfig {
    pub enabled: bool,
    pub backend: CompressionBackendType,
    pub compression_level: Option<i32>,
    pub min_compression_size: usize,
    /// Maximum allowed size for decompressed data to prevent decompression bombs. It caps the
    /// total decompressed size of one reply: every compressed value of an MGET or batch reply
    /// counts toward it.
    /// Defaults to [`DEFAULT_MAX_DECOMPRESSED_SIZE`].
    pub max_decompressed_size: usize,
}

impl CompressionConfig {
    pub fn new(backend: CompressionBackendType) -> Self {
        Self {
            enabled: true,
            backend,
            compression_level: backend.default_level(),
            min_compression_size: 64,
            max_decompressed_size: DEFAULT_MAX_DECOMPRESSED_SIZE,
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_compression_level(mut self, level: Option<i32>) -> Self {
        self.compression_level = level;
        self
    }

    pub fn with_min_compression_size(mut self, size: usize) -> Self {
        self.min_compression_size = size;
        self
    }

    /// Set the maximum allowed decompressed size.
    /// If None, [`DEFAULT_MAX_DECOMPRESSED_SIZE`] is used.
    pub fn with_max_decompressed_size(mut self, size: Option<usize>) -> Self {
        self.max_decompressed_size = size.unwrap_or(DEFAULT_MAX_DECOMPRESSED_SIZE);
        self
    }

    pub fn validate(&self) -> CompressionResult<()> {
        if self.min_compression_size < MIN_COMPRESSED_SIZE {
            return Err(CompressionError::invalid_configuration(
                self.backend.backend_name(),
                format!(
                    "min_compression_size ({}) must be at least {}",
                    self.min_compression_size, MIN_COMPRESSED_SIZE
                ),
            ));
        }

        Ok(())
    }

    pub fn should_compress(&self, data_size: usize) -> bool {
        self.enabled && data_size >= self.min_compression_size
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandCompressionBehavior {
    CompressValues,
    DecompressValues,
    CompressAndDecompressValues,
    NoCompression,
}

impl CommandCompressionBehavior {
    /// Returns `true` if values in the request should be compressed before sending.
    pub fn is_request_compressed(self) -> bool {
        matches!(
            self,
            CommandCompressionBehavior::CompressValues
                | CommandCompressionBehavior::CompressAndDecompressValues
        )
    }

    /// Returns `true` if values in the response should be decompressed after receiving.
    pub fn is_response_decompressed(self) -> bool {
        matches!(
            self,
            CommandCompressionBehavior::DecompressValues
                | CommandCompressionBehavior::CompressAndDecompressValues
        )
    }

    pub fn description(&self) -> &'static str {
        match self {
            CommandCompressionBehavior::CompressValues => {
                "Compress values before sending to server"
            }
            CommandCompressionBehavior::DecompressValues => {
                "Decompress values after receiving from server"
            }
            CommandCompressionBehavior::CompressAndDecompressValues => {
                "Compress values before sending to server and decompress values after receiving from server"
            }
            CommandCompressionBehavior::NoCompression => "No compression processing required",
        }
    }
}

impl std::fmt::Display for CommandCompressionBehavior {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandCompressionBehavior::CompressValues => write!(f, "CompressValues"),
            CommandCompressionBehavior::DecompressValues => write!(f, "DecompressValues"),
            CommandCompressionBehavior::CompressAndDecompressValues => {
                write!(f, "CompressAndDecompressValues")
            }
            CommandCompressionBehavior::NoCompression => write!(f, "NoCompression"),
        }
    }
}

#[derive(Debug)]
pub struct CompressionManager {
    backend: Box<dyn CompressionBackend>,
    config: CompressionConfig,
}

impl CompressionManager {
    pub fn new(
        backend: Box<dyn CompressionBackend>,
        config: CompressionConfig,
    ) -> CompressionResult<Self> {
        config.validate()?;

        if backend.backend_id() != config.backend.backend_id() {
            return Err(CompressionError::invalid_configuration(
                config.backend.backend_name(),
                format!(
                    "backend mismatch: expected {} (id: {}), got backend with id {}",
                    config.backend.backend_name(),
                    config.backend.backend_id(),
                    backend.backend_id()
                ),
            ));
        }

        // Validate compression level using backend-specific validation
        backend.validate_compression_level(config.compression_level)?;

        Ok(Self { backend, config })
    }

    pub fn should_compress(&self, data: &[u8]) -> bool {
        self.config.should_compress(data.len())
    }

    /// Attempts to compress the value with graceful fallback to original data
    pub fn compress_value<'a>(&self, value: &'a [u8]) -> Cow<'a, [u8]> {
        if !self.config.enabled || !self.should_compress(value) {
            Telemetry::incr_compression_skipped_count(1);
            return Cow::Borrowed(value);
        }

        if self.backend.is_compressed(value) {
            Telemetry::incr_compression_skipped_count(1);
            return Cow::Borrowed(value);
        }

        match self.backend.compress(value, self.config.compression_level) {
            Ok(compressed) => {
                if compressed.len() < value.len() {
                    // Successfully compressed and reduced size
                    Telemetry::incr_total_values_compressed(1);
                    Telemetry::incr_total_original_bytes(value.len());
                    Telemetry::incr_total_bytes_compressed(compressed.len());
                    Cow::Owned(compressed)
                } else {
                    // Compression didn't reduce size, skip it
                    Telemetry::incr_compression_skipped_count(1);
                    Cow::Borrowed(value)
                }
            }
            Err(_) => {
                Telemetry::incr_compression_skipped_count(1);
                Cow::Borrowed(value)
            }
        }
    }

    pub fn decompress_value(&self, value: &[u8]) -> CompressionResult<Vec<u8>> {
        self.decompress_value_within(value, self.config.max_decompressed_size)
    }

    /// Decompresses `value`, failing with `SizeLimitExceeded` once it would produce more than
    /// `max_size` bytes.
    fn decompress_value_within(&self, value: &[u8], max_size: usize) -> CompressionResult<Vec<u8>> {
        if !self.config.enabled {
            return Ok(value.to_vec());
        }

        if !has_magic_header(value) {
            return Ok(value.to_vec());
        }

        // Extract backend ID from header and route to appropriate backend
        if let Some(backend_id) = extract_backend_id(value) {
            // If the data was compressed with our configured backend, use it
            // This respects the client's compression configuration
            let result = if backend_id == self.backend.backend_id() {
                self.backend.decompress(value, max_size)
            } else {
                // Otherwise, use a static backend for decompression
                // Static backends are shared and don't allocate on each call
                // Return error if backend is not supported
                let backend = get_backend_for_decompression(backend_id)?;
                backend.decompress(value, max_size)
            };

            // Update telemetry on successful decompression
            if let Ok(ref decompressed) = result {
                Telemetry::incr_total_values_decompressed(1);
                Telemetry::incr_total_bytes_decompressed(decompressed.len());
            }

            result
        } else {
            Ok(value.to_vec())
        }
    }

    pub fn config(&self) -> &CompressionConfig {
        &self.config
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Attempts to decompress the value with graceful fallback to original data
    pub fn try_decompress_value(&self, value: &[u8]) -> Vec<u8> {
        self.decompress_value(value)
            .unwrap_or_else(|_| value.to_vec())
    }
}

pub mod zstd_backend {
    use super::*;

    #[derive(Debug)]
    pub struct ZstdBackend {
        default_level: i32,
    }

    impl ZstdBackend {
        pub fn new() -> Self {
            Self { default_level: 3 }
        }
    }

    impl Default for ZstdBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CompressionBackend for ZstdBackend {
        fn compress(&self, data: &[u8], level: Option<i32>) -> CompressionResult<Vec<u8>> {
            let compression_level = level.unwrap_or(self.default_level);

            self.validate_compression_level(Some(compression_level))?;

            let compressed_data = zstd::encode_all(data, compression_level).map_err(|e| {
                CompressionError::compression_failed(
                    self.backend_name(),
                    Some(compression_level),
                    data.len(),
                    e.to_string(),
                )
            })?;

            let header = create_header(self.backend_id());

            let mut result = Vec::with_capacity(header.len() + compressed_data.len());
            result.extend_from_slice(&header);
            result.extend_from_slice(&compressed_data);

            Ok(result)
        }

        fn decompress(&self, data: &[u8], max_size: usize) -> CompressionResult<Vec<u8>> {
            if !self.is_compressed(data) {
                return Err(CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    "data is not compressed or has invalid header",
                ));
            }

            let compressed_data = &data[HEADER_SIZE..];

            // Use streaming decompression with size limit to prevent decompression bombs
            use std::io::Read;
            let mut decoder = zstd::Decoder::new(compressed_data).map_err(|e| {
                CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    e.to_string(),
                )
            })?;

            // Read with a size limit
            let mut decompressed = Vec::new();
            let mut buffer = [0u8; 8192];
            let mut total_read = 0usize;

            loop {
                let bytes_read = decoder.read(&mut buffer).map_err(|e| {
                    CompressionError::decompression_failed(
                        self.backend_name(),
                        data.len(),
                        e.to_string(),
                    )
                })?;

                if bytes_read == 0 {
                    break;
                }

                total_read += bytes_read;
                if total_read > max_size {
                    return Err(CompressionError::size_limit_exceeded(
                        self.backend_name(),
                        data.len(),
                        total_read,
                        max_size,
                    ));
                }

                decompressed.extend_from_slice(&buffer[..bytes_read]);
            }

            Ok(decompressed)
        }

        fn is_compressed(&self, data: &[u8]) -> bool {
            has_magic_header(data) && extract_backend_id(data) == Some(self.backend_id())
        }

        fn backend_name(&self) -> &'static str {
            "zstd"
        }

        fn default_level(&self) -> Option<i32> {
            Some(self.default_level)
        }

        fn backend_id(&self) -> u8 {
            CompressionBackendType::Zstd.backend_id()
        }

        fn validate_compression_level(&self, level: Option<i32>) -> CompressionResult<()> {
            if let Some(level) = level {
                let range = zstd::compression_level_range();
                if !range.contains(&level) {
                    return Err(CompressionError::invalid_configuration(
                        self.backend_name(),
                        format!(
                            "compression level {} is out of valid range {}..={}",
                            level,
                            range.start(),
                            range.end()
                        ),
                    ));
                }
            }
            Ok(())
        }
    }
}

pub mod lz4_backend {
    use super::*;

    /// LZ4 compression level ranges:
    /// - Level 0: Default compression (balanced speed/ratio)
    /// - Levels 1-12: High compression mode (higher = better ratio, slower)
    /// - Levels < 0: Fast mode with acceleration (more negative = faster, lower ratio)
    const LZ4_MIN_LEVEL: i32 = -128; // Practical minimum for fast mode
    const LZ4_MAX_LEVEL: i32 = 12; // Maximum for high compression mode
    const LZ4_DEFAULT_LEVEL: i32 = 0;

    /// Upper bound on decompressed bytes per compressed byte of an LZ4 block. A match-length
    /// extension byte adds at most 255 output bytes; a token plus its 2-byte offset yields at
    /// most 18 match bytes for 3 input bytes, and a literal costs one byte per byte.
    const LZ4_MAX_EXPANSION_RATIO: usize = 255;

    #[derive(Debug)]
    pub struct Lz4Backend {
        default_level: i32,
    }

    impl Lz4Backend {
        pub fn new() -> Self {
            Self {
                default_level: LZ4_DEFAULT_LEVEL,
            }
        }
    }

    impl Default for Lz4Backend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CompressionBackend for Lz4Backend {
        fn compress(&self, data: &[u8], level: Option<i32>) -> CompressionResult<Vec<u8>> {
            let compression_level = level.unwrap_or(self.default_level);

            self.validate_compression_level(Some(compression_level))?;

            let original_size =
                i32::try_from(data.len()).map_err(|_| CompressionError::InvalidConfiguration {
                    backend: self.backend_name().to_string(),
                    reason: format!(
                        "Data too large for LZ4: {} bytes (max: {} bytes)",
                        data.len(),
                        i32::MAX
                    ),
                })?;
            let size_bytes = (original_size as u32).to_le_bytes();

            // Choose compression mode based on level:
            // - level > 0: High compression mode
            // - level == 0: Default mode
            // - level < 0: Fast mode with acceleration
            let mode = if compression_level > 0 {
                Some(lz4::block::CompressionMode::HIGHCOMPRESSION(
                    compression_level,
                ))
            } else if compression_level < 0 {
                // Convert negative level to positive acceleration value
                Some(lz4::block::CompressionMode::FAST(-compression_level))
            } else {
                Some(lz4::block::CompressionMode::DEFAULT)
            };

            let compressed_block = lz4::block::compress(data, mode, false).map_err(|e| {
                CompressionError::compression_failed(
                    self.backend_name(),
                    Some(compression_level),
                    data.len(),
                    e.to_string(),
                )
            })?;

            let mut compressed_data = Vec::with_capacity(4 + compressed_block.len());
            compressed_data.extend_from_slice(&size_bytes);
            compressed_data.extend_from_slice(&compressed_block);

            let header = create_header(self.backend_id());

            let mut result = Vec::with_capacity(header.len() + compressed_data.len());
            result.extend_from_slice(&header);
            result.extend_from_slice(&compressed_data);

            Ok(result)
        }

        fn decompress(&self, data: &[u8], max_size: usize) -> CompressionResult<Vec<u8>> {
            if !self.is_compressed(data) {
                return Err(CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    "data is not compressed or has invalid header",
                ));
            }

            let compressed_data = &data[HEADER_SIZE..];

            if compressed_data.len() < 4 {
                return Err(CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    "compressed data too short: missing size header",
                ));
            }

            let size_bytes = &compressed_data[0..4];
            let original_size_u32 =
                u32::from_le_bytes([size_bytes[0], size_bytes[1], size_bytes[2], size_bytes[3]]);
            let compressed_block = &compressed_data[4..];

            // A plain value that collides with the header has arbitrary bytes here. A claim no
            // block of this length could produce is a decode failure, not an oversized value,
            // so it is judged before the size limit.
            let largest_possible_size = compressed_block
                .len()
                .saturating_mul(LZ4_MAX_EXPANSION_RATIO);
            if original_size_u32 as usize > largest_possible_size {
                return Err(CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    format!(
                        "claimed uncompressed size {} bytes exceeds the {} bytes a {}-byte LZ4 block can hold",
                        original_size_u32,
                        largest_possible_size,
                        compressed_block.len()
                    ),
                ));
            }

            // Validate size against max_decompressed_size BEFORE allocation
            // This prevents decompression bombs where a malicious header claims a huge size
            if original_size_u32 as usize > max_size {
                return Err(CompressionError::size_limit_exceeded(
                    self.backend_name(),
                    data.len(),
                    original_size_u32 as usize,
                    max_size,
                ));
            }

            // LZ4 block decompression requires knowing the uncompressed size
            // The API uses i32, so we must reject sizes that don't fit
            let original_size = i32::try_from(original_size_u32).map_err(|_| {
                CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    format!(
                        "Uncompressed size {} bytes exceeds LZ4 block API limit ({} bytes)",
                        original_size_u32,
                        i32::MAX
                    ),
                )
            })?;

            let decompressed_data = lz4::block::decompress(compressed_block, Some(original_size))
                .map_err(|e| {
                CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    e.to_string(),
                )
            })?;

            // The decoder stops at the end of the block and returns what it produced, so a
            // block that ends early is only caught by comparing against the claim.
            if decompressed_data.len() != original_size_u32 as usize {
                return Err(CompressionError::decompression_failed(
                    self.backend_name(),
                    data.len(),
                    format!(
                        "block decoded to {} bytes but claimed {} bytes",
                        decompressed_data.len(),
                        original_size_u32
                    ),
                ));
            }

            Ok(decompressed_data)
        }

        fn is_compressed(&self, data: &[u8]) -> bool {
            has_magic_header(data) && extract_backend_id(data) == Some(self.backend_id())
        }

        fn backend_name(&self) -> &'static str {
            "lz4"
        }

        fn default_level(&self) -> Option<i32> {
            Some(self.default_level)
        }

        fn backend_id(&self) -> u8 {
            CompressionBackendType::Lz4.backend_id()
        }

        fn validate_compression_level(&self, level: Option<i32>) -> CompressionResult<()> {
            if let Some(level) = level
                && !(LZ4_MIN_LEVEL..=LZ4_MAX_LEVEL).contains(&level)
            {
                return Err(CompressionError::invalid_configuration(
                    self.backend_name(),
                    format!(
                        "compression level {} is out of valid range {}..={}",
                        level, LZ4_MIN_LEVEL, LZ4_MAX_LEVEL
                    ),
                ));
            }
            Ok(())
        }
    }
}

pub fn process_command_args_for_compression(
    args: &mut [Vec<u8>],
    request_type: RequestType,
    compression_manager: Option<&CompressionManager>,
) -> CompressionResult<()> {
    let Some(manager) = compression_manager else {
        return Ok(());
    };

    if !manager.is_enabled() {
        return Ok(());
    }

    // Check if the command is incompatible with compression
    if let Some(reason) = request_type.compression_incompatibility_reason(args) {
        return Err(CompressionError::incompatible_command(
            request_type.command_name().unwrap_or("unknown"),
            reason,
        ));
    }

    if !request_type.compression_behavior().is_request_compressed() {
        return Ok(());
    }

    match request_type {
        RequestType::GetSet => compress_single_value_command(args, manager, 1),
        RequestType::MSet => compress_mset_command(args, manager),
        RequestType::MSetNX => compress_mset_command(args, manager),
        RequestType::PSetEx => compress_single_value_command(args, manager, 2),
        RequestType::Set => compress_single_value_command(args, manager, 1),
        RequestType::SetEx => compress_single_value_command(args, manager, 2),
        RequestType::SetNX => compress_single_value_command(args, manager, 1),
        _ => Ok(()),
    }
}

fn compress_single_value_command(
    args: &mut [Vec<u8>],
    manager: &CompressionManager,
    value_index: usize,
) -> CompressionResult<()> {
    if args.len() <= value_index {
        return Ok(());
    }

    let compressed_value = manager.compress_value(&args[value_index]);
    args[value_index] = compressed_value.into_owned();
    Ok(())
}

fn compress_mset_command(
    args: &mut [Vec<u8>],
    manager: &CompressionManager,
) -> CompressionResult<()> {
    // MSET format: key1 value1 key2 value2 ...
    // Values are at indices 1, 3, 5, etc. (odd indices starting from 1)
    let mut i = 1;
    while i < args.len() {
        let compressed_value = manager.compress_value(&args[i]);
        args[i] = compressed_value.into_owned();
        i += 2; // Skip to next value (skip the key)
    }
    Ok(())
}

pub fn process_response_for_decompression(
    value: redis::Value,
    request_type: RequestType,
    compression_manager: Option<&CompressionManager>,
) -> Result<redis::Value, SizeLimitExceeded> {
    use redis::Value;

    let Some(manager) = compression_manager else {
        return Ok(value);
    };

    if !manager.is_enabled() {
        return Ok(value);
    }

    if !request_type
        .compression_behavior()
        .is_response_decompressed()
    {
        return Ok(value);
    }

    if matches!(value, Value::Nil) {
        return Ok(value);
    }

    match request_type {
        RequestType::Get => decompress_single_value_response(value, manager),
        RequestType::MGet => decompress_mget_response(value, manager),
        RequestType::GetEx => decompress_single_value_response(value, manager),
        RequestType::GetDel => decompress_single_value_response(value, manager),
        RequestType::GetSet => decompress_single_value_response(value, manager),
        _ => Ok(value),
    }
}

pub fn decompress_single_value_response(
    value: redis::Value,
    manager: &CompressionManager,
) -> Result<redis::Value, SizeLimitExceeded> {
    let mut budget = manager.config.max_decompressed_size;
    decompress_reply_value(value, manager, &mut budget)
}

/// Decompresses one value of a reply. `budget` is how many bytes the rest of the reply may
/// still decompress to, so one MGET or batch reply cannot exceed `max_decompressed_size` in total.
fn decompress_reply_value(
    value: redis::Value,
    manager: &CompressionManager,
    budget: &mut usize,
) -> Result<redis::Value, SizeLimitExceeded> {
    use redis::Value;

    match value {
        Value::BulkString(bytes) => match decompress_or_keep(&bytes, manager, budget)? {
            Some(decompressed) => Ok(Value::BulkString(decompressed.into())),
            None => Ok(Value::BulkString(bytes)),
        },
        Value::SimpleString(s) => match decompress_or_keep(s.as_bytes(), manager, budget)? {
            Some(decompressed) => Ok(match String::from_utf8(decompressed) {
                Ok(decompressed_string) => Value::SimpleString(decompressed_string),
                Err(e) => Value::BulkString(e.into_bytes().into()),
            }),
            None => Ok(Value::SimpleString(s)),
        },
        other => Ok(other),
    }
}

/// A plain value can begin with the magic header by coincidence, and the client cannot tell
/// that from a corrupted compressed value, so a header that does not decode keeps its stored
/// bytes (`None`). The size check runs first, against what the reply has left of the limit, so
/// such a value fails the reply when its claimed or partly decoded size exceeds that.
fn decompress_or_keep(
    bytes: &[u8],
    manager: &CompressionManager,
    budget: &mut usize,
) -> Result<Option<Vec<u8>>, SizeLimitExceeded> {
    if !has_magic_header(bytes) {
        return Ok(None);
    }
    match manager.decompress_value_within(bytes, *budget) {
        Ok(decompressed) => {
            *budget = budget.saturating_sub(decompressed.len());
            Ok(Some(decompressed))
        }
        Err(CompressionError::SizeLimitExceeded(mut limit)) => {
            // Report the reply against the configured limit, not this value against what was left.
            let max_size = manager.config.max_decompressed_size;
            limit.decompressed_size += max_size - *budget;
            limit.max_size = max_size;
            Err(limit)
        }
        Err(other) => {
            log_warn_rate_limited!(
                "decompression",
                5,
                format!("Keeping stored bytes for a value with a compression header: {other}")
            );
            Ok(None)
        }
    }
}

pub fn decompress_mget_response(
    value: redis::Value,
    manager: &CompressionManager,
) -> Result<redis::Value, SizeLimitExceeded> {
    use redis::Value;

    match value {
        Value::Array(values) => {
            let mut budget = manager.config.max_decompressed_size;
            let decompressed_values: Result<Vec<_>, _> = values
                .into_iter()
                .map(|v| decompress_reply_value(v, manager, &mut budget))
                .collect();
            Ok(Value::Array(decompressed_values?))
        }
        _ => Ok(value),
    }
}

/// Decompress a batch (pipeline/transaction) response.
///
/// This function processes the response from a batch operation and decompresses
/// individual response values using magic header detection. Each element of the
/// batch response is one command's reply; nested arrays within a reply (like an
/// MGET response within a batch) are decompressed element by element. The values the
/// batch returns decompress to at most `max_decompressed_size` in total.
///
/// # Arguments
/// * `response` - The batch response value (typically an array of responses)
/// * `manager` - The compression manager to use for decompression
/// * `raise_on_error` - If `false`, a command reply that would take the batch past the size
///   limit becomes an in-place `Value::ServerError`; if `true`, the batch fails.
///
/// # Returns
/// * `Ok(Value)` - The processed response with decompressed values
/// * `Err(SizeLimitExceeded)` - If `raise_on_error` is `true` and decompressing an element
///   would take the batch's decompressed total past the size limit, or if a non-array
///   response would exceed it
pub fn decompress_batch_response(
    response: redis::Value,
    manager: &CompressionManager,
    raise_on_error: bool,
) -> Result<redis::Value, SizeLimitExceeded> {
    use redis::Value;

    if !manager.is_enabled() {
        return Ok(response);
    }

    let Value::Array(replies) = response else {
        // A non-array response has no per-command position to hold the error.
        return decompress_single_value_response(response, manager);
    };
    let mut budget = manager.config.max_decompressed_size;
    let mut processed = Vec::with_capacity(replies.len());
    for reply in replies {
        processed.push(decompress_batch_reply_or_error(
            reply,
            manager,
            raise_on_error,
            &mut budget,
        )?);
    }
    Ok(Value::Array(processed))
}

fn decompress_batch_reply_or_error(
    reply: redis::Value,
    manager: &CompressionManager,
    raise_on_error: bool,
    budget: &mut usize,
) -> Result<redis::Value, SizeLimitExceeded> {
    let budget_before = *budget;
    match decompress_batch_reply(reply, manager, budget) {
        Err(limit) if !raise_on_error => {
            // The error replaces the whole reply, so its values no longer count.
            *budget = budget_before;
            let error = redis::make_extension_error(
                "DecompressionError".to_string(),
                Some(limit.to_string()),
            );
            // `Value` has no client-origin error variant, so keep this local failure in the
            // command's result slot as a `ServerError`. Converting it back to `RedisError` makes
            // `is_server_reply()` return true, but this path only passes its message to bindings;
            // no caller uses that classification for the in-place error. See #7883.
            Ok(redis::Value::ServerError(error.into()))
        }
        result => result,
    }
}

/// Decompresses one command's reply within a batch response, recursing into nested arrays.
/// The reply fails as a whole if any of its elements would exceed what the batch has left of
/// the size limit.
fn decompress_batch_reply(
    reply: redis::Value,
    manager: &CompressionManager,
    budget: &mut usize,
) -> Result<redis::Value, SizeLimitExceeded> {
    use redis::Value;

    match reply {
        Value::Array(values) => {
            let mut processed = Vec::with_capacity(values.len());
            for value in values {
                processed.push(decompress_batch_reply(value, manager, budget)?);
            }
            Ok(Value::Array(processed))
        }
        other => decompress_reply_value(other, manager, budget),
    }
}

/// Attempts to decompress a batch response if a compression manager is provided.
///
/// This is a convenience wrapper around `decompress_batch_response` that handles
/// the `Option<CompressionManager>` case.
///
/// # Arguments
/// * `value` - The batch response value to decompress
/// * `manager` - Optional compression manager
/// * `raise_on_error` - The batch's `raise_on_error` option; see `decompress_batch_response`
///
/// # Returns
/// * `Ok(Value)` - The decompressed value, or the original value if no manager
/// * `Err(SizeLimitExceeded)` - See `decompress_batch_response`
pub fn try_decompress_batch_response(
    value: redis::Value,
    manager: Option<&CompressionManager>,
    raise_on_error: bool,
) -> Result<redis::Value, SizeLimitExceeded> {
    match manager {
        Some(mgr) => decompress_batch_response(value, mgr, raise_on_error),
        None => Ok(value),
    }
}

/// Magic prefix for compressed data headers (first 3 bytes)
pub const MAGIC_PREFIX: [u8; 3] = [0x00, 0x01, 0x02];

/// Index in header for version byte and backend_id
pub const HEADER_VERSION_INDEX: usize = 3;
pub const HEADER_BACKEND_INDEX: usize = 4;

/// Current compression format version
pub const CURRENT_VERSION: u8 = 0x00;

/// Total header size: 3 bytes magic + 1 byte version + 1 byte backend_id
pub const HEADER_SIZE: usize = 5;
pub const MIN_COMPRESSED_SIZE: usize = HEADER_SIZE + 1;

/// Checks if data has a valid magic header (any version)
pub fn has_magic_header(data: &[u8]) -> bool {
    data.len() >= HEADER_SIZE && data[0..3] == MAGIC_PREFIX
}

/// Extracts the version byte from the header
/// Returns None if the data doesn't have a valid magic header
pub fn extract_version(data: &[u8]) -> Option<u8> {
    if has_magic_header(data) {
        Some(data[HEADER_VERSION_INDEX])
    } else {
        None
    }
}

/// Extracts the backend ID from the header
/// Returns None if the data doesn't have a valid magic header
pub fn extract_backend_id(data: &[u8]) -> Option<u8> {
    if has_magic_header(data) {
        Some(data[HEADER_BACKEND_INDEX])
    } else {
        None
    }
}

/// Checks if the data has a valid magic header with the current version
pub fn has_current_version_header(data: &[u8]) -> bool {
    extract_version(data) == Some(CURRENT_VERSION)
}

/// Creates a compression header with the current version
pub fn create_header(backend_id: u8) -> [u8; HEADER_SIZE] {
    create_header_with_version(backend_id, CURRENT_VERSION)
}

/// Creates a compression header with a specific version
/// This is useful for testing or supporting multiple versions
pub fn create_header_with_version(backend_id: u8, version: u8) -> [u8; HEADER_SIZE] {
    let mut header = [0u8; HEADER_SIZE];
    header[0..3].copy_from_slice(&MAGIC_PREFIX);
    header[HEADER_VERSION_INDEX] = version;
    header[HEADER_BACKEND_INDEX] = backend_id;
    header
}

/// Lazy-initialized static backends for decompression-only operations.
///
/// These backends are shared across all compression managers to avoid repeated allocations
/// when decompressing data from different backends. They are separate from the client's
/// configured backend because:
///
/// 1. **Performance**: Static backends are initialized once and reused, eliminating allocations
/// 2. **Configuration independence**: When decompressing, the compression config (level, etc.)
///    is irrelevant - we only need the decompression algorithm
/// 3. **Client backend priority**: The client's configured backend is still used for its own
///    compressed data, respecting the client's specific configuration
///
/// Thread-safe initialization is guaranteed by `OnceLock`.
mod static_backends {
    use super::*;
    use std::sync::OnceLock;

    static ZSTD_BACKEND: OnceLock<zstd_backend::ZstdBackend> = OnceLock::new();
    static LZ4_BACKEND: OnceLock<lz4_backend::Lz4Backend> = OnceLock::new();

    pub fn get_zstd_backend() -> &'static zstd_backend::ZstdBackend {
        ZSTD_BACKEND.get_or_init(zstd_backend::ZstdBackend::new)
    }

    pub fn get_lz4_backend() -> &'static lz4_backend::Lz4Backend {
        LZ4_BACKEND.get_or_init(lz4_backend::Lz4Backend::new)
    }
}

/// Gets a reference to a static backend for decompression based on backend ID.
/// These backends are shared and initialized once, avoiding repeated allocations.
fn get_backend_for_decompression(
    backend_id: u8,
) -> CompressionResult<&'static dyn CompressionBackend> {
    match backend_id {
        0x01 => Ok(static_backends::get_zstd_backend()),
        0x02 => Ok(static_backends::get_lz4_backend()),
        _ => Err(CompressionError::unsupported_backend(format!(
            "backend ID 0x{:02x}",
            backend_id
        ))),
    }
}
