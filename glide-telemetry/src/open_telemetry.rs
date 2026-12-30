use crate::Telemetry;
use glide_logger::log_warn;
use once_cell::sync::OnceCell;
use opentelemetry::global::{BoxedSpan, BoxedTracer};
use opentelemetry::metrics::{Counter, Gauge, Meter, MeterProvider};
use opentelemetry::trace::{
    Span, SpanContext, SpanId, SpanKind, TraceContextExt, TraceFlags, TraceId, TraceState, Tracer,
    TracerProvider,
};
use opentelemetry::{Context, global};
use opentelemetry_otlp::{MetricExporter, Protocol, WithExportConfig};
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::runtime::Tokio;
use opentelemetry_sdk::trace::{
    BatchConfig, BatchSpanProcessor, SdkTracerProvider, SpanExporter,
    span_processor_with_async_runtime::BatchSpanProcessor as AsyncBatchSpanProcessor,
};
use std::io::{Error, ErrorKind};
use std::path::PathBuf;
use std::ptr;
use std::str::FromStr;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use thiserror::Error;
use url::Url;

const SPAN_WRITE_LOCK_ERR: &str = "Failed to acquire span write lock";
const SPAN_READ_LOCK_ERR: &str = "Failed to acquire span read lock";
const TRACE_SCOPE: &str = "valkey_glide";

// Metric names
const TIMEOUT_ERROR_METRIC: &str = "glide.timeout_errors";
const RETRIES_METRIC: &str = "glide.retry_attempts";
const MOVED_ERROR_METRIC: &str = "glide.moved_errors";
const SUBSCRIPTION_OUT_OF_SYNC_METRIC: &str = "glide.subscription_out_of_sync_count";
const SUBSCRIPTION_LAST_SYNC_TIMESTAMP_METRIC: &str = "glide.subscription_last_sync_timestamp";

/// Custom error type for OpenTelemetry errors in Glide
#[derive(Debug, Error)]
pub enum GlideOTELError {
    #[error("Glide OpenTelemetry exporter build error: {0}")]
    ExporterBuildError(#[from] opentelemetry_otlp::ExporterBuildError),

    #[error("Glide OpenTelemetry SDK error: {0}")]
    SdkError(#[from] OTelSdkError),

    #[error("Glide OpenTelemetry trace error: {0}")]
    TraceError(String),

    #[error("Glide OpenTelemetry error: Failed to acquire read lock")]
    ReadLockError,

    #[error("Glide OpenTelemetry error: Failed to acquire write lock")]
    WriteLockError,

    #[error("Other error: {0}")]
    Other(String),
}

/// Default interval in milliseconds for flushing open telemetry data to the collector.
pub const DEFAULT_FLUSH_SIGNAL_INTERVAL_MS: u32 = 5000;
const SHUTDOWN_TIMEOUT_SECS: u64 = 5;

/// Default trace sampling percentage for sending OpenTelemetry data to the collector.
pub const DEFAULT_TRACE_SAMPLE_PERCENTAGE: u32 = 1;

/// Default filename for the file exporter.
pub const DEFAULT_SIGNAL_FILENAME: &str = "signals.json";

pub enum GlideSpanStatus {
    Ok,
    Error(String),
}

#[derive(Clone, Debug)]
/// Defines the method that exporter connects to the collector. It can be:
/// gRPC or HTTP. The third type (i.e. "File") defines an exporter that does not connect to a collector
/// instead, it writes the collected signals to files.
pub enum GlideOpenTelemetrySignalsExporter {
    /// Collector is listening on grpc
    Grpc(String),
    /// Collector is listening on http
    Http(String),
    /// No collector. Instead, write the signals collected to a file. The contained value "PathBuf"
    /// points to the folder where the collected data should be placed.
    File(PathBuf),
}

/// Signal types supported when reading protocol configuration from the
/// environment.
#[derive(Clone, Copy)]
enum OtelSignal {
    Traces,
    Metrics,
}

/// Parse the OTLP protocol environment variables for the given signal. Returns
/// `Some(Protocol)` when the environment specifies a supported protocol,
/// otherwise `None`.
fn protocol_from_env(signal: OtelSignal) -> Option<Protocol> {
    fn parse(value: &str) -> Option<Protocol> {
        match value.to_ascii_lowercase().as_str() {
            "grpc" => Some(Protocol::Grpc),
            "http/protobuf" | "http/binary" | "http" | "http_proto" => Some(Protocol::HttpBinary),
            "http/json" => Some(Protocol::HttpJson),
            _ => None,
        }
    }

    let specific = match signal {
        OtelSignal::Traces => "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        OtelSignal::Metrics => "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
    };

    if let Ok(val) = std::env::var(specific) {
        parse(&val)
    } else if let Ok(val) = std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL") {
        parse(&val)
    } else {
        None
    }
}

impl std::str::FromStr for GlideOpenTelemetrySignalsExporter {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_endpoint(s)
    }
}

fn parse_endpoint(endpoint: &str) -> Result<GlideOpenTelemetrySignalsExporter, Error> {
    // Parse the URL using the `url` crate to validate it
    let url = Url::parse(endpoint)
        .map_err(|_| Error::new(ErrorKind::InvalidInput, format!("Parse error. {endpoint}")))?;

    match url.scheme() {
        "http" | "https" => Ok(GlideOpenTelemetrySignalsExporter::Http(
            endpoint.to_string(),
        )), // HTTP/HTTPS endpoint
        "grpc" => Ok(GlideOpenTelemetrySignalsExporter::Grpc(
            endpoint.to_string(),
        )), // gRPC endpoint
        "file" => {
            // For file, we need to extract the path without the 'file://' prefix
            let file_prefix = "file://";
            if !endpoint.starts_with(file_prefix) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "File path must start with 'file://'",
                ));
            }

            // Extract the path by removing the 'file://' prefix
            let path = endpoint.strip_prefix(file_prefix).ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    "Failed to extract path from file URL",
                )
            })?;

            let path_buf = PathBuf::from(path);

            // Determine if this is a directory path or a file path
            let final_path = if path_buf.is_dir() || path_buf.extension().is_none() {
                // If it's a directory or doesn't have an extension, treat it as a directory
                // and append the default filename
                path_buf.join(DEFAULT_SIGNAL_FILENAME)
            } else {
                path_buf
            };

            // Check if the parent directory exists and is a directory
            if let Some(parent_dir) = final_path.parent() {
                match parent_dir.try_exists() {
                    Ok(exists) => {
                        if !exists || !parent_dir.is_dir() {
                            return Err(Error::new(
                                ErrorKind::InvalidInput,
                                format!(
                                    "The directory does not exist or is not a directory: {}",
                                    parent_dir.display()
                                ),
                            ));
                        }
                    }
                    Err(e) => {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            format!("Error checking if parent directory exists: {}", e),
                        ));
                    }
                }
            }

            Ok(GlideOpenTelemetrySignalsExporter::File(final_path))
        } // file endpoint
        _ => Err(Error::new(ErrorKind::InvalidInput, endpoint)),
    }
}

#[derive(Clone, Debug)]
struct GlideSpanInner {
    span: Arc<RwLock<BoxedSpan>>,
    #[cfg(test)]
    reference_count: Arc<AtomicUsize>,
}

impl GlideSpanInner {
    /// Create new span with no parent.
    pub fn new(name: &str) -> Self {
        let span = Arc::new(RwLock::new(Context::map_current(|cx| start_span(name, cx))));

        GlideSpanInner {
            span,
            #[cfg(test)]
            reference_count: Arc::new(AtomicUsize::new(1)),
        }
    }

    /// Create new span as a child of `parent`, returning an error if the parent span lock is poisoned.
    pub fn new_with_parent(name: &str, parent: &GlideSpanInner) -> Result<Self, GlideOTELError> {
        let parent_span_ctx = parent
            .span
            .read()
            .map_err(|_| GlideOTELError::TraceError(SPAN_READ_LOCK_ERR.to_string()))?
            .span_context()
            .clone();

        let parent_context =
            opentelemetry::Context::new().with_remote_span_context(parent_span_ctx);

        let span = Arc::new(RwLock::new(start_span(name, &parent_context)));
        Ok(GlideSpanInner {
            span,
            #[cfg(test)]
            reference_count: Arc::new(AtomicUsize::new(1)),
        })
    }

    /// Create a new span as a child of a remote span context identified by raw hex IDs.
    ///
    /// This is used for cross-process context propagation, e.g. when a Node.js OTel SDK
    /// passes its active span context to the Rust core.
    pub fn new_with_remote_context(
        name: &str,
        trace_id_hex: &str,
        span_id_hex: &str,
        trace_flags: u8,
        trace_state: Option<&str>,
    ) -> Result<Self, GlideOTELError> {
        let trace_id = TraceId::from_hex(trace_id_hex).map_err(|_| {
            GlideOTELError::TraceError(format!("Invalid trace_id hex: {trace_id_hex}"))
        })?;
        let span_id = SpanId::from_hex(span_id_hex).map_err(|_| {
            GlideOTELError::TraceError(format!("Invalid span_id hex: {span_id_hex}"))
        })?;

        let trace_state = match trace_state {
            Some(s) => TraceState::from_str(s)
                .map_err(|_| GlideOTELError::TraceError(format!("Invalid trace_state: {s}")))?,
            None => TraceState::default(),
        };

        let remote_span_context = SpanContext::new(
            trace_id,
            span_id,
            TraceFlags::new(trace_flags),
            true, // is_remote
            trace_state,
        );

        let parent_context =
            opentelemetry::Context::new().with_remote_span_context(remote_span_context);

        let span = Arc::new(RwLock::new(start_span(name, &parent_context)));
        Ok(GlideSpanInner {
            span,
            #[cfg(test)]
            reference_count: Arc::new(AtomicUsize::new(1)),
        })
    }

    /// Attach event with name and list of attributes to this span.
    pub fn add_event(&self, name: &str, attributes: Option<&Vec<(&str, &str)>>) {
        let attributes: Vec<opentelemetry::KeyValue> = if let Some(attributes) = attributes {
            attributes
                .iter()
                .map(|(k, v)| opentelemetry::KeyValue::new(k.to_string(), v.to_string()))
                .collect()
        } else {
            Vec::<opentelemetry::KeyValue>::default()
        };
        self.span
            .write()
            .expect(SPAN_WRITE_LOCK_ERR)
            .add_event_with_timestamp(name.to_string(), std::time::SystemTime::now(), attributes);
    }

    pub fn set_status(&self, status: GlideSpanStatus) {
        match status {
            GlideSpanStatus::Ok => self
                .span
                .write()
                .expect(SPAN_WRITE_LOCK_ERR)
                .set_status(opentelemetry::trace::Status::Ok),
            GlideSpanStatus::Error(error_message) => {
                self.span.write().expect(SPAN_WRITE_LOCK_ERR).set_status(
                    opentelemetry::trace::Status::Error {
                        description: error_message.into(),
                    },
                )
            }
        }
    }

    /// Set a string attribute on this span.
    pub fn set_attribute(&self, key: &str, value: impl Into<opentelemetry::Value>) {
        self.span
            .write()
            .expect(SPAN_WRITE_LOCK_ERR)
            .set_attribute(opentelemetry::KeyValue::new(key.to_string(), value.into()));
    }

    /// Set an integer attribute on this span.
    pub fn set_attribute_i64(&self, key: &str, value: i64) {
        self.span
            .write()
            .expect(SPAN_WRITE_LOCK_ERR)
            .set_attribute(opentelemetry::KeyValue::new(key.to_string(), value));
    }

    /// Create new span, add it as a child to this span and return it.
    /// Returns an error if the child span creation fails.
    pub fn add_span(&self, name: &str) -> Result<GlideSpanInner, GlideOTELError> {
        let child = GlideSpanInner::new_with_parent(name, self)?;
        {
            let child_span = child
                .span
                .read()
                .map_err(|_| GlideOTELError::TraceError(SPAN_READ_LOCK_ERR.to_string()))?;
            self.span
                .write()
                .expect(SPAN_WRITE_LOCK_ERR)
                .add_link(child_span.span_context().clone(), Vec::default());
        }
        Ok(child)
    }

    /// Return the span ID
    pub fn id(&self) -> String {
        self.span
            .read()
            .expect(SPAN_READ_LOCK_ERR)
            .span_context()
            .span_id()
            .to_string()
    }

    /// Finishes the `Span`.
    pub fn end(&self) {
        self.span.write().expect(SPAN_READ_LOCK_ERR).end()
    }

    #[cfg(test)]
    pub fn get_reference_count(&self) -> usize {
        self.reference_count.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub fn increment_reference_count(&self) {
        self.reference_count.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn decrement_reference_count(&self) {
        self.reference_count.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
impl Drop for GlideSpanInner {
    fn drop(&mut self) {
        // Only print debug info if the reference count is non-zero
        let current_count = self.reference_count.load(Ordering::SeqCst);
        if current_count > 0 {
            self.decrement_reference_count();
        } else {
            panic!("Span reference count is 0");
        }
    }
}

#[derive(Clone, Debug)]
pub struct GlideSpan {
    inner: GlideSpanInner,
}

impl GlideSpan {
    pub fn new(name: &str) -> Self {
        GlideSpan {
            inner: GlideSpanInner::new(name),
        }
    }

    /// Create a new span as a child of a remote span context identified by raw hex IDs.
    pub fn new_with_remote_context(
        name: &str,
        trace_id_hex: &str,
        span_id_hex: &str,
        trace_flags: u8,
        trace_state: Option<&str>,
    ) -> Result<Self, GlideOTELError> {
        Ok(GlideSpan {
            inner: GlideSpanInner::new_with_remote_context(
                name,
                trace_id_hex,
                span_id_hex,
                trace_flags,
                trace_state,
            )?,
        })
    }

    /// Attach event with name to this span.
    pub fn add_event(&self, name: &str) {
        self.inner.add_event(name, None)
    }

    /// Attach event with name and attributes to this span.
    pub fn add_event_with_attributes(&self, name: &str, attributes: &Vec<(&str, &str)>) {
        self.inner.add_event(name, Some(attributes))
    }

    pub fn set_status(&self, status: GlideSpanStatus) {
        self.inner.set_status(status)
    }

    /// Set a string attribute on this span.
    pub fn set_attribute(&self, key: &str, value: impl Into<opentelemetry::Value>) {
        self.inner.set_attribute(key, value)
    }

    /// Set an integer attribute on this span.
    pub fn set_attribute_i64(&self, key: &str, value: i64) {
        self.inner.set_attribute_i64(key, value)
    }

    /// Add child span to this span and return it
    pub fn add_span(&self, name: &str) -> Result<GlideSpan, GlideOTELError> {
        let inner_span = self.inner.add_span(name).map_err(|err| {
            GlideOTELError::TraceError(format!("Failed to create child span '{}': {}", name, err))
        })?;

        Ok(GlideSpan { inner: inner_span })
    }

    pub fn id(&self) -> String {
        self.inner.id()
    }

    /// Finishes the `Span`.
    pub fn end(&self) {
        self.inner.end()
    }

    #[cfg(test)]
    pub fn add_reference(&self) {
        self.inner.increment_reference_count();
    }

    #[cfg(test)]
    pub fn get_reference_count(&self) -> usize {
        self.inner.get_reference_count()
    }
}

/// OpenTelemetry configuration object. Use `GlideOpenTelemetryConfigBuilder` to construct it:
///
/// ```text
/// let config = GlideOpenTelemetryConfigBuilder::default()
///    .with_flush_interval(std::time::Duration::from_millis(100))
///    .build();
/// GlideOpenTelemetry::initialise(config);
/// ```
#[derive(Clone, Debug)]
pub struct GlideOpenTelemetryConfig {
    /// Default delay interval between two consecutive exports.
    flush_interval_ms: Duration,
    traces: Option<GlideOpenTelemetryTracesConfig>,
    metrics: Option<GlideOpenTelemetryMetricsConfig>,
}

#[derive(Clone, Debug)]
pub struct GlideOpenTelemetryTracesConfig {
    /// Specifies how the exporter sends telemetry data to the collector, and holds the endpoint information.
    trace_exporter: GlideOpenTelemetrySignalsExporter,
    /// The percentage of requests to sample and create a span for, used to measure command duration.
    trace_sample_percentage: u32,
}

#[derive(Clone, Debug)]
pub struct GlideOpenTelemetryMetricsConfig {
    /// Specifies how the exporter sends telemetry data to the collector, and holds the endpoint information.
    metrics_exporter: GlideOpenTelemetrySignalsExporter,
}

/// Builder for configuring OpenTelemetry in GLIDE
///
/// This struct allows you to configure how telemetry data (traces and metrics) is exported.
/// - `flush_interval_ms`: Sets the interval between consecutive exports of telemetry data.
/// - `traces_config`: Optional configuration for exporting trace data. If `None`, trace data will not be exported.
/// - `metrics_config`: Optional configuration for exporting metrics data. If `None`, metrics data will not be exported.
///
/// If both `traces_config` and `metrics_config` are `None`, no telemetry data will be exported.
#[derive(Clone, Debug)]
pub struct GlideOpenTelemetryConfigBuilder {
    /// The interval between consecutive exports of telemetry data.
    flush_interval_ms: Duration,
    /// Optional configuration for exporting trace data. If `None`, trace data will not be exported.
    traces_config: Option<GlideOpenTelemetryTracesConfig>,
    /// Optional configuration for exporting metrics data. If `None`, metrics data will not be exported.
    metrics_config: Option<GlideOpenTelemetryMetricsConfig>,
}

impl Default for GlideOpenTelemetryConfigBuilder {
    fn default() -> Self {
        GlideOpenTelemetryConfigBuilder {
            flush_interval_ms: Duration::from_millis(DEFAULT_FLUSH_SIGNAL_INTERVAL_MS as u64),
            traces_config: None,
            metrics_config: None,
        }
    }
}

impl GlideOpenTelemetryConfigBuilder {
    /// Configure the flush interval in milliseconds
    ///
    /// - `duration`: The duration between consecutive exports of telemetry data.
    pub fn with_flush_interval(mut self, duration: Duration) -> Self {
        self.flush_interval_ms = duration;
        self
    }

    /// Configure the trace exporter
    ///
    /// - `exporter`: The exporter endpoint to use for trace data.
    /// - `sample_percentage`: The percentage of requests to sample and create a span for, used to measure command duration.
    ///   If `None`, the default value of `DEFAULT_TRACE_SAMPLE_PERCENTAGE` will be used.
    pub fn with_trace_exporter(
        mut self,
        exporter: GlideOpenTelemetrySignalsExporter,
        sample_percentage: Option<u32>,
    ) -> Self {
        self.traces_config = Some(GlideOpenTelemetryTracesConfig {
            trace_exporter: exporter,
            trace_sample_percentage: sample_percentage.unwrap_or(DEFAULT_TRACE_SAMPLE_PERCENTAGE),
        });
        self
    }

    /// Configure the metrics exporter
    ///
    /// - `exporter`: The exporter endpoint to use for metrics data.
    pub fn with_metrics_exporter(mut self, exporter: GlideOpenTelemetrySignalsExporter) -> Self {
        self.metrics_config = Some(GlideOpenTelemetryMetricsConfig {
            metrics_exporter: exporter,
        });
        self
    }

    pub fn build(self) -> GlideOpenTelemetryConfig {
        GlideOpenTelemetryConfig {
            flush_interval_ms: self.flush_interval_ms,
            traces: self.traces_config,
            metrics: self.metrics_config,
        }
    }
}

/// Build a dedicated-thread batch span processor. Used for the file exporter,
/// whose `export` performs only synchronous IO and is therefore safe under the
/// processor's internal `block_on`.
fn build_file_span_processor(
    batch_config: BatchConfig,
    exporter: impl SpanExporter + 'static,
) -> BatchSpanProcessor {
    BatchSpanProcessor::builder(exporter)
        .with_batch_config(batch_config)
        .build()
}

/// Build a Tokio async-runtime batch span processor. Required for the OTLP
/// exporters, which use an async HTTP client (`reqwest-client`) / tonic and need
/// a running Tokio reactor to export. The dedicated-thread processor cannot
/// drive these async transports.
fn build_otlp_span_processor(
    batch_config: BatchConfig,
    exporter: impl SpanExporter + 'static,
) -> AsyncBatchSpanProcessor<Tokio> {
    AsyncBatchSpanProcessor::builder(exporter, Tokio)
        .with_batch_config(batch_config)
        .build()
}

#[derive(Clone)]
pub struct GlideOpenTelemetry {}

/// The configuration of the first successful [`GlideOpenTelemetry::initialise`].
static OTEL: OnceCell<GlideOpenTelemetryConfig> = OnceCell::new();

/// Points to the slot that holds this process's [`Pipeline`]. Null until `initialise`.
///
/// `fork()` copies only the calling thread, so a child inherits a pipeline
/// whose export threads and tasks do not exist there, and nothing it records
/// would be exported. On Linux the slot has a page of its own, marked
/// `MADV_WIPEONFORK`, so the kernel clears it in every forked child. Elsewhere,
/// and wherever `mmap` or `madvise` fails, a `pthread_atfork` child handler
/// clears it. A child that finds the slot clear builds its own pipeline from
/// the saved configuration and leaks the inherited one, whose locks and
/// threads are in an undefined state.
static PIPELINE_SLOT: AtomicPtr<AtomicPtr<Pipeline>> = AtomicPtr::new(ptr::null_mut());

/// What exports this process's telemetry.
#[derive(Default)]
struct Pipeline {
    tracer: Option<BoxedTracer>,
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    instruments: Option<Instruments>,
    /// Stops the runtime a forked child starts for its OTLP exporters. Last,
    /// so the providers above shut down while that runtime still runs.
    _stop_export_runtime: Option<tokio::sync::oneshot::Sender<()>>,
}

/// The instruments GLIDE records its metrics with.
struct Instruments {
    timeouts: Counter<u64>,
    retries: Counter<u64>,
    moved: Counter<u64>,
    subscription_out_of_sync: Counter<u64>,
    subscription_last_sync: Gauge<u64>,
    pool_hits: Counter<u64>,
    pool_misses: Counter<u64>,
    scope_acquires: Counter<u64>,
    scope_releases: Counter<u64>,
}

/// This process's pipeline, or `None` before `initialise`.
#[inline]
fn pipeline() -> Option<&'static Pipeline> {
    // Safety: a published slot and a published pipeline are never freed.
    let slot = unsafe { PIPELINE_SLOT.load(Ordering::Acquire).as_ref() }?;
    match unsafe { slot.load(Ordering::Acquire).as_ref() } {
        Some(pipeline) => Some(pipeline),
        None => build_in_forked_child(slot),
    }
}

#[inline]
fn instruments() -> Option<&'static Instruments> {
    pipeline()?.instruments.as_ref()
}

/// Build this forked child's pipeline. Concurrent callers get one pipeline; a
/// caller that loses the race drops the one it built.
#[cold]
fn build_in_forked_child(slot: &'static AtomicPtr<Pipeline>) -> Option<&'static Pipeline> {
    // Unset only if the fork came while another thread was initialising.
    let config = OTEL.get()?;
    let pipeline = Pipeline::build(config, true).unwrap_or_else(|e| {
        log_warn(
            "opentelemetry",
            format!("Failed to rebuild telemetry in a forked child, which exports none: {e}"),
        );
        Pipeline::default()
    });
    let fresh = Box::into_raw(Box::new(pipeline));
    match slot.compare_exchange(ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(unsafe { &*fresh }),
        Err(winner) => {
            // Safety: `fresh` was never published.
            drop(unsafe { Box::from_raw(fresh) });
            Some(unsafe { &*winner })
        }
    }
}

/// Make forked children clear the pipeline slot. `initialise` runs this before
/// it publishes the slot, so every child of a fork that starts later runs it.
#[cfg(unix)]
fn clear_pipeline_slot_in_forked_children() -> Result<(), GlideOTELError> {
    extern "C" fn clear() {
        // Safety: a published slot is never freed.
        if let Some(slot) = unsafe { PIPELINE_SLOT.load(Ordering::Acquire).as_ref() } {
            slot.store(ptr::null_mut(), Ordering::Release);
        }
    }
    match unsafe { libc::pthread_atfork(None, None, Some(clear)) } {
        0 => Ok(()),
        _ => Err(GlideOTELError::Other(
            "Failed to register the OpenTelemetry fork handler".to_owned(),
        )),
    }
}

/// Publish the parent's pipeline. Runs once, inside `initialise`.
fn publish_pipeline(pipeline: Pipeline) {
    let slot = new_pipeline_slot();
    slot.store(Box::into_raw(Box::new(pipeline)), Ordering::Release);
    PIPELINE_SLOT.store(ptr::from_ref(slot).cast_mut(), Ordering::Release);
}

fn new_pipeline_slot() -> &'static AtomicPtr<Pipeline> {
    #[cfg(target_os = "linux")]
    unsafe {
        let len = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let page = libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        if page != libc::MAP_FAILED {
            // A new anonymous page is all zeros, so the slot starts null. If
            // madvise fails, the fork handler still clears it.
            libc::madvise(page, len, libc::MADV_WIPEONFORK);
            return &*page.cast::<AtomicPtr<Pipeline>>();
        }
    }
    Box::leak(Box::new(AtomicPtr::new(ptr::null_mut())))
}

/// Start a GLIDE span on this process's pipeline, or on the global tracer
/// provider when traces are not configured.
fn start_span(name: &str, parent: &Context) -> BoxedSpan {
    match pipeline().and_then(|pipeline| pipeline.tracer.as_ref()) {
        Some(tracer) => tracer
            .span_builder(name.to_string())
            .with_kind(SpanKind::Client)
            .start_with_context(tracer, parent),
        None => {
            let tracer = global::tracer(TRACE_SCOPE);
            tracer
                .span_builder(name.to_string())
                .with_kind(SpanKind::Client)
                .start_with_context(&tracer, parent)
        }
    }
}

/// Start a current-thread runtime on a thread of its own, running until the
/// returned sender is dropped.
fn start_export_runtime()
-> Result<(tokio::runtime::Handle, tokio::sync::oneshot::Sender<()>), GlideOTELError> {
    let failed = |e: &dyn std::fmt::Display| {
        GlideOTELError::Other(format!(
            "Failed to start the OpenTelemetry export runtime: {e}"
        ))
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("glide-otel".to_string())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    let _ = send.send(Ok(runtime.handle().clone()));
                    let _ = runtime.block_on(stopped);
                }
                Err(e) => {
                    let _ = send.send(Err(e));
                }
            }
        })
        .map_err(|e| failed(&e))?;
    let handle = receive
        .recv()
        .map_err(|e| failed(&e))?
        .map_err(|e| failed(&e))?;
    Ok((handle, stop))
}

impl Pipeline {
    /// Build a pipeline for `config`. The OTLP exporters spawn their batch
    /// tasks on the current Tokio runtime; `in_forked_child` gives them a
    /// runtime of their own, since the parent's runtime threads are gone.
    fn build(
        config: &GlideOpenTelemetryConfig,
        in_forked_child: bool,
    ) -> Result<Self, GlideOTELError> {
        let trace_exporter = config.traces.as_ref().map(|t| &t.trace_exporter);
        let metrics_exporter = config.metrics.as_ref().map(|m| &m.metrics_exporter);
        let export_runtime = (in_forked_child
            && [trace_exporter, metrics_exporter]
                .into_iter()
                .flatten()
                .any(|exporter| !matches!(exporter, GlideOpenTelemetrySignalsExporter::File(_))))
        .then(start_export_runtime)
        .transpose()?;
        let (tracer_provider, meter_provider) = {
            let _entered = export_runtime.as_ref().map(|(handle, _)| handle.enter());
            let tracer_provider = trace_exporter
                .map(|exporter| {
                    GlideOpenTelemetry::build_tracer_provider(config.flush_interval_ms, exporter)
                })
                .transpose()?;
            let meter_provider = metrics_exporter
                .map(|exporter| {
                    GlideOpenTelemetry::build_meter_provider(config.flush_interval_ms, exporter)
                })
                .transpose()?;
            (tracer_provider, meter_provider)
        };
        Ok(Pipeline {
            tracer: tracer_provider
                .as_ref()
                .map(|provider| BoxedTracer::new(Box::new(provider.tracer(TRACE_SCOPE)))),
            instruments: meter_provider
                .as_ref()
                .map(|provider| Instruments::new(&provider.meter(TRACE_SCOPE))),
            tracer_provider,
            meter_provider,
            _stop_export_runtime: export_runtime.map(|(_, stop)| stop),
        })
    }
}

impl Instruments {
    fn new(meter: &Meter) -> Self {
        let counter = |name: &'static str, description: &'static str| {
            meter
                .u64_counter(name)
                .with_description(description)
                .with_unit("1")
                .build()
        };
        Instruments {
            timeouts: counter(TIMEOUT_ERROR_METRIC, "Number of timeout errors encountered"),
            retries: counter(RETRIES_METRIC, "Number of retry attempts made"),
            moved: counter(MOVED_ERROR_METRIC, "Number of moved errors encountered"),
            subscription_out_of_sync: counter(
                SUBSCRIPTION_OUT_OF_SYNC_METRIC,
                "Number of times subscriptions were detected as out of sync",
            ),
            subscription_last_sync: meter
                .u64_gauge(SUBSCRIPTION_LAST_SYNC_TIMESTAMP_METRIC)
                .with_description(
                    "Unix timestamp (in milliseconds) of the last time subscriptions were in sync",
                )
                .with_unit("ms")
                .build(),
            pool_hits: counter(
                "glide.pool.hits",
                "Number of pool acquire hits (client found in idle)",
            ),
            pool_misses: counter(
                "glide.pool.misses",
                "Number of pool acquire misses (no idle client)",
            ),
            scope_acquires: counter(
                "glide.scope.acquires",
                "Number of scope connections acquired",
            ),
            scope_releases: counter(
                "glide.scope.releases",
                "Number of scope connections released",
            ),
        }
    }
}

/// Our interface to OpenTelemetry
impl GlideOpenTelemetry {
    /// Validate if a span pointer is valid
    ///
    /// # Arguments
    /// * `span_ptr` - The u64 span pointer to validate
    ///
    /// # Returns
    /// * `true` - If the span pointer is valid (non-zero and within reasonable bounds)
    /// * `false` - If the span pointer is invalid (zero, out of bounds, or potentially corrupted)
    ///
    /// # Safety
    /// This function performs basic validation but cannot guarantee the pointer points to valid memory.
    /// It only checks for obvious invalid values like null pointers and unreasonable addresses.
    pub unsafe fn is_span_pointer_valid(span_ptr: u64) -> bool {
        // Check for null pointer
        if span_ptr == 0 {
            glide_logger::log_warn("OpenTelemetry", "Invalid span pointer - null pointer (0)");
            return false;
        }

        // Check for obviously invalid pointer values
        // Pointers should be aligned to at least 8 bytes on 64-bit systems
        if !span_ptr.is_multiple_of(8) {
            glide_logger::log_warn(
                "OpenTelemetry",
                format!(
                    "Invalid span pointer - misaligned pointer: 0x{:x}",
                    span_ptr
                ),
            );
            return false;
        }

        // Check for unreasonably small addresses (likely corrupted)
        // Valid heap addresses are typically much higher than this
        const MIN_VALID_ADDRESS: u64 = 0x1000; // 4KB, below this is likely invalid
        if span_ptr < MIN_VALID_ADDRESS {
            glide_logger::log_warn(
                "OpenTelemetry",
                format!("Invalid span pointer - address too low: 0x{:x}", span_ptr),
            );
            return false;
        }

        // Check for unreasonably high addresses (on 64-bit systems, user space is limited)
        // This is a conservative check for obviously corrupted pointers
        // On most 64-bit systems, user space is limited to the lower half of the address space
        const MAX_VALID_ADDRESS: u64 = 0x7FFF_FFFF_FFFF_FFF8; // Max user space on most 64-bit systems
        if span_ptr > MAX_VALID_ADDRESS {
            glide_logger::log_warn(
                "OpenTelemetry",
                format!("Invalid span pointer - address too high: 0x{:x}", span_ptr),
            );
            return false;
        }

        true
    }

    /// Convert a span pointer to a GlideSpan with validation
    ///
    /// # Arguments
    /// * `span_ptr` - The u64 span pointer to convert
    ///
    /// # Returns
    /// * `Ok(GlideSpan)` - If the pointer is valid and conversion succeeds
    /// * `Err(TraceError)` - If the pointer is invalid or conversion fails
    ///
    /// # Safety
    /// This function validates the pointer before attempting conversion, but still uses unsafe code
    pub unsafe fn span_from_pointer(span_ptr: u64) -> Result<GlideSpan, GlideOTELError> {
        // First validate the pointer
        if !unsafe { Self::is_span_pointer_valid(span_ptr) } {
            return Err(GlideOTELError::TraceError(format!(
                "Invalid span pointer: 0x{:x} failed validation checks",
                span_ptr
            )));
        }

        // Attempt to convert the pointer safely
        // This follows the same pattern as get_unsafe_span_from_ptr in FFI layer
        let span = unsafe {
            // Increment strong count to prevent premature deallocation
            std::sync::Arc::increment_strong_count(span_ptr as *const GlideSpan);

            // Convert pointer back to Arc and clone the span
            (*std::sync::Arc::from_raw(span_ptr as *const GlideSpan)).clone()
        };

        Ok(span)
    }

    /// Initialise the open telemetry library with a file system exporter
    ///
    /// This method should be called once for the given **process**
    /// If OpenTelemetry is already initialized, this method will return Ok(()) without reinitializing
    pub fn initialise(config: GlideOpenTelemetryConfig) -> Result<(), GlideOTELError> {
        OTEL.get_or_try_init(|| {
            Self::validate_config(config.clone())?;
            #[cfg(unix)]
            clear_pipeline_slot_in_forked_children()?;
            let pipeline = Pipeline::build(&config, false)?;
            // GLIDE records through `pipeline()`; the globals stay set for code that reads them.
            if let Some(provider) = &pipeline.tracer_provider {
                global::set_text_map_propagator(TraceContextPropagator::new());
                global::set_tracer_provider(provider.clone());
            }
            if let Some(provider) = &pipeline.meter_provider {
                global::set_meter_provider(provider.clone());
            }
            publish_pipeline(pipeline);
            Ok::<_, GlideOTELError>(config)
        })?;

        Ok(())
    }

    /// Validate the configuration
    ///
    /// - `config`: The OpenTelemetry configuration to validate.
    ///
    /// Returns an error if the configuration is invalid:
    /// - `flush_interval_ms` cannot be zero
    /// - `trace_sample_percentage` must be between 0 and 100
    /// - at least one of `traces` or `metrics` must be provided
    fn validate_config(config: GlideOpenTelemetryConfig) -> Result<(), GlideOTELError> {
        // Validate flush_interval_ms
        if config.flush_interval_ms.is_zero() {
            return Err(GlideOTELError::Other(
                "InvalidInput: flushIntervalMs cannot be zero".to_string(),
            ));
        }

        // Validate trace_sample_percentage
        if let Some(traces_config) = config.traces.as_ref()
            && traces_config.trace_sample_percentage > 100
        {
            return Err(GlideOTELError::Other(
                "Trace sample percentage must be between 0 and 100".into(),
            ));
        }

        // At least one of traces or metrics must be provided
        if config.traces.is_none() && config.metrics.is_none() {
            return Err(GlideOTELError::Other(
                "At least one of traces or metrics must be provided for OpenTelemetry configuration"
                    .to_string(),
            ));
        }

        Ok(())
    }

    /// Build the tracer provider for the configured trace exporter.
    fn build_tracer_provider(
        flush_interval_ms: Duration,
        trace_exporter: &GlideOpenTelemetrySignalsExporter,
    ) -> Result<SdkTracerProvider, GlideOTELError> {
        let batch_config = opentelemetry_sdk::trace::BatchConfigBuilder::default()
            .with_scheduled_delay(flush_interval_ms)
            .build();

        let env_protocol = protocol_from_env(OtelSignal::Traces);
        // The file exporter uses the dedicated-thread span processor while the
        // OTLP exporters use the Tokio async-runtime processor (their async
        // transports require a reactor). Those processors are different concrete
        // types, so the `SdkTracerProvider` is built inside each arm.
        let provider = match trace_exporter {
            GlideOpenTelemetrySignalsExporter::File(p) => {
                let exporter = crate::SpanExporterFile::new(p.clone()).map_err(|e| {
                    GlideOTELError::Other(format!("Failed to create traces exporter: {}", e))
                })?;
                SdkTracerProvider::builder()
                    .with_span_processor(build_file_span_processor(batch_config, exporter))
                    .build()
            }
            GlideOpenTelemetrySignalsExporter::Http(url) => {
                let processor = match env_protocol.unwrap_or(Protocol::HttpBinary) {
                    Protocol::Grpc => {
                        let exporter = opentelemetry_otlp::SpanExporter::builder()
                            .with_tonic()
                            .with_endpoint(url)
                            .with_protocol(Protocol::Grpc)
                            .build()?;
                        build_otlp_span_processor(batch_config, exporter)
                    }
                    protocol => {
                        let exporter = opentelemetry_otlp::SpanExporter::builder()
                            .with_http()
                            .with_endpoint(url)
                            .with_protocol(protocol)
                            .build()?;
                        build_otlp_span_processor(batch_config, exporter)
                    }
                };
                SdkTracerProvider::builder()
                    .with_span_processor(processor)
                    .build()
            }
            GlideOpenTelemetrySignalsExporter::Grpc(url) => {
                let protocol = env_protocol.unwrap_or(Protocol::Grpc);
                if protocol != Protocol::Grpc {
                    log_warn(
                        "opentelemetry",
                        format!(
                            "Inconsistent configuration: The endpoint URL '{url}' suggests gRPC, but the protocol is set to '{protocol:?}' via environment variables. The environment variable setting will be used."
                        ),
                    );
                }
                let processor = match protocol {
                    Protocol::Grpc => {
                        let exporter = opentelemetry_otlp::SpanExporter::builder()
                            .with_tonic()
                            .with_endpoint(url)
                            .with_protocol(Protocol::Grpc)
                            .build()?;
                        build_otlp_span_processor(batch_config, exporter)
                    }
                    protocol => {
                        let exporter = opentelemetry_otlp::SpanExporter::builder()
                            .with_http()
                            .with_endpoint(url)
                            .with_protocol(protocol)
                            .build()?;
                        build_otlp_span_processor(batch_config, exporter)
                    }
                };
                SdkTracerProvider::builder()
                    .with_span_processor(processor)
                    .build()
            }
        };

        Ok(provider)
    }

    /// Build the meter provider for the configured metrics exporter.
    fn build_meter_provider(
        flush_interval_ms: Duration,
        metrics_exporter: &GlideOpenTelemetrySignalsExporter,
    ) -> Result<SdkMeterProvider, GlideOTELError> {
        let env_protocol = protocol_from_env(OtelSignal::Metrics);
        // The async-runtime `PeriodicReader<E>` is generic over the exporter
        // type, so the file and OTLP readers are distinct concrete types. Build
        // the `SdkMeterProvider` inside each arm to keep the reader type local.
        let meter_provider = match metrics_exporter {
            GlideOpenTelemetrySignalsExporter::File(p) => {
                let exporter = crate::FileMetricExporter::new(p.clone()).map_err(|e| {
                    GlideOTELError::Other(format!("Failed to create metrics exporter: {}", e))
                })?;
                // The file exporter performs synchronous IO, so the
                // dedicated-thread `PeriodicReader` (the 0.32 default) drives it
                // reliably on the configured interval without needing the async
                // runtime.
                let reader = opentelemetry_sdk::metrics::PeriodicReader::builder(exporter)
                    .with_interval(flush_interval_ms)
                    .build();
                SdkMeterProvider::builder().with_reader(reader).build()
            }
            GlideOpenTelemetrySignalsExporter::Http(url) => {
                let protocol = env_protocol.unwrap_or(Protocol::HttpBinary);
                let exporter = match protocol {
                    Protocol::Grpc => MetricExporter::builder()
                        .with_tonic()
                        .with_endpoint(url)
                        .with_protocol(Protocol::Grpc)
                        .build()?,
                    p => MetricExporter::builder()
                        .with_http()
                        .with_endpoint(url)
                        .with_protocol(p)
                        .build()?,
                };
                let reader = opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader::builder(exporter, Tokio)
                    .with_interval(flush_interval_ms)
                    .build();
                SdkMeterProvider::builder().with_reader(reader).build()
            }
            GlideOpenTelemetrySignalsExporter::Grpc(url) => {
                let protocol = env_protocol.unwrap_or(Protocol::Grpc);
                if protocol != Protocol::Grpc {
                    log_warn(
                        "opentelemetry",
                        format!(
                            "Inconsistent configuration: The endpoint URL '{url}' suggests gRPC, but the protocol is set to '{protocol:?}' via environment variables. The environment variable setting will be used."
                        ),
                    );
                }
                let exporter = match protocol {
                    Protocol::Grpc => MetricExporter::builder()
                        .with_tonic()
                        .with_endpoint(url)
                        .with_protocol(Protocol::Grpc)
                        .build()?,
                    p => MetricExporter::builder()
                        .with_http()
                        .with_endpoint(url)
                        .with_protocol(p)
                        .build()?,
                };
                let reader = opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader::builder(exporter, Tokio)
                    .with_interval(flush_interval_ms)
                    .build();
                SdkMeterProvider::builder().with_reader(reader).build()
            }
        };

        Ok(meter_provider)
    }

    /// Record a timeout error
    ///
    /// If metrics are not configured, this method does nothing.
    pub fn record_timeout_error() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.timeouts.add(1, &[]);
        }
        Ok(())
    }

    /// Record a retry attempt
    ///
    /// If metrics are not configured, this method does nothing.
    pub fn record_retry_attempt() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.retries.add(1, &[]);
        }
        Ok(())
    }

    /// Record a moved error
    ///
    /// If metrics are not configured, this method does nothing.
    pub fn record_moved_error() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.moved.add(1, &[]);
        }
        Ok(())
    }

    /// Record that subscriptions are out of sync
    ///
    /// If metrics are not configured, this method only updates the in-process statistics.
    pub fn record_subscription_out_of_sync() -> Result<(), GlideOTELError> {
        Telemetry::incr_subscription_out_of_sync();
        if let Some(instruments) = instruments() {
            instruments.subscription_out_of_sync.add(1, &[]);
        }
        Ok(())
    }

    /// Record a pool acquire hit (client found in idle list).
    pub fn record_pool_hit() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.pool_hits.add(1, &[]);
        }
        Ok(())
    }

    /// Record a pool acquire miss (no idle client available).
    pub fn record_pool_miss() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.pool_misses.add(1, &[]);
        }
        Ok(())
    }

    /// Record a scope connection acquire.
    pub fn record_scope_acquire() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.scope_acquires.add(1, &[]);
        }
        Ok(())
    }

    /// Record a scope connection release.
    pub fn record_scope_release() -> Result<(), GlideOTELError> {
        if let Some(instruments) = instruments() {
            instruments.scope_releases.add(1, &[]);
        }
        Ok(())
    }

    /// Update the timestamp of when subscriptions were last in sync
    ///
    /// Records the current system time as a Unix timestamp in milliseconds.
    ///
    /// If metrics are not configured, this method only updates the in-process statistics.
    pub fn update_subscription_last_sync_timestamp() -> Result<(), GlideOTELError> {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| GlideOTELError::Other(format!("Failed to get system time: {}", e)))?
            .as_millis() as u64;

        Telemetry::update_subscription_last_sync_timestamp(timestamp);

        if let Some(instruments) = instruments() {
            instruments.subscription_last_sync.record(timestamp, &[]);
        }
        Ok(())
    }

    /// Get the flush interval milliseconds
    pub fn get_flush_interval_ms(config: GlideOpenTelemetryConfig) -> Duration {
        config.flush_interval_ms
    }

    /// Create new span
    pub fn new_span(name: &str) -> GlideSpan {
        GlideSpan::new(name)
    }

    /// Run one provider's shutdown on its own thread and return a receiver for the result.
    fn start_shutdown(
        signal: &'static str,
        shutdown: impl FnOnce() -> Result<(), OTelSdkError> + Send + 'static,
    ) -> std::io::Result<std::sync::mpsc::Receiver<Result<(), OTelSdkError>>> {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name(format!("glide-{signal}-shutdown"))
            .spawn(move || {
                let _ = send.send(shutdown());
            })?;
        Ok(receive)
    }

    /// Shut down this process's tracer and meter providers, flushing pending telemetry.
    ///
    /// Traces and metrics share a single five-second deadline. In the process
    /// that called [`Self::initialise`], OTLP exporters need the Tokio runtime
    /// it ran on to keep running. Calling this on that runtime's only thread
    /// can prevent export until the deadline expires. In that case shutdown
    /// returns without guaranteeing delivery of pending telemetry.
    pub fn shutdown() {
        use std::sync::mpsc::RecvTimeoutError;

        let Some(pipeline) = pipeline() else {
            return;
        };
        // An async exporter may need the same runtime thread that called shutdown.
        // Start both providers before waiting so they share one deadline.
        let deadline = std::time::Instant::now() + Duration::from_secs(SHUTDOWN_TIMEOUT_SECS);
        let traces = pipeline
            .tracer_provider
            .as_ref()
            .map(|provider| Self::start_shutdown("traces", move || provider.shutdown()));
        let metrics = pipeline
            .meter_provider
            .as_ref()
            .map(|provider| Self::start_shutdown("metrics", move || provider.shutdown()));

        for (signal, pending) in [("traces", traces), ("metrics", metrics)] {
            let Some(pending) = pending else { continue };
            let error = match pending {
                Ok(receive) => match receive
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                {
                    Ok(Ok(())) => continue,
                    Ok(Err(error)) => error.to_string(),
                    Err(RecvTimeoutError::Timeout) => {
                        log_warn(
                            "opentelemetry",
                            format!(
                                "Shutdown timed out after {SHUTDOWN_TIMEOUT_SECS} s. Pending {signal} may not have been exported."
                            ),
                        );
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        "shutdown worker disconnected".to_string()
                    }
                },
                Err(error) => error.to_string(),
            };
            log_warn(
                "opentelemetry",
                format!("Failed to shut down {signal} provider: {error}"),
            );
        }
    }

    /// Check if OpenTelemetry is initialized
    pub fn is_initialized() -> bool {
        OTEL.get().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic;
    use std::sync::OnceLock;
    use tokio::runtime::Runtime;
    use tokio::time::sleep;

    const SPANS_JSON: &str = "/tmp/spans.json";
    const METRICS_JSON: &str = "/tmp/metrics.json";

    fn shared_runtime() -> &'static Runtime {
        static RUNTIME: OnceLock<Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| Runtime::new().expect("Failed to create runtime"))
    }

    fn string_property_to_u64(json: &serde_json::Value, prop: &str) -> u64 {
        let s = json[prop].to_string().replace('"', "");
        s.parse::<u64>().unwrap()
    }

    /// Helper function to find a metric by name in the metrics array
    fn find_metric_by_name<'a>(
        metric_json: &'a serde_json::Value,
        metric_name: &str,
    ) -> Option<&'a serde_json::Value> {
        metric_json["scope_metrics"][0]["metrics"]
            .as_array()?
            .iter()
            .find(|m| m["name"] == metric_name)
    }

    async fn init_otel() -> Result<(), GlideOTELError> {
        let config = GlideOpenTelemetryConfigBuilder::default()
            .with_flush_interval(Duration::from_millis(2000))
            .with_trace_exporter(
                GlideOpenTelemetrySignalsExporter::File(PathBuf::from(SPANS_JSON)),
                Some(100),
            )
            .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(PathBuf::from(
                METRICS_JSON,
            )))
            .build();
        if let Err(e) = GlideOpenTelemetry::initialise(config) {
            panic!("Failed to initialize OpenTelemetry: {}", e);
        }
        Ok(())
    }

    async fn create_test_spans() {
        // Clear the file
        let _ = std::fs::remove_file(SPANS_JSON);

        let span = GlideOpenTelemetry::new_span("Root_Span_1");
        span.add_event("Event1");
        span.set_status(GlideSpanStatus::Ok);

        let child1 = span.add_span("Network_Span").unwrap();

        // Simulate some work
        sleep(Duration::from_millis(100)).await;
        child1.end();

        // Simulate that the parent span is still doing some work
        sleep(Duration::from_millis(100)).await;
        span.end();

        let span = GlideOpenTelemetry::new_span("Root_Span_2");
        span.add_event("Event1");
        span.add_event("Event2");
        span.set_status(GlideSpanStatus::Ok);
        drop(span); // writes the span

        sleep(Duration::from_millis(2100)).await;
    }

    #[test]
    fn test_span_json_exporter() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(SPANS_JSON);

            init_otel().await.unwrap();
            create_test_spans().await;

            let file_content = std::fs::read_to_string(SPANS_JSON).unwrap();
            let lines: Vec<&str> = file_content
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();

            // Parse all spans and find the ones we created by name
            let mut network_span: Option<serde_json::Value> = None;
            let mut root_span_1: Option<serde_json::Value> = None;
            let mut root_span_2: Option<serde_json::Value> = None;

            for line in lines {
                if let Ok(span) = serde_json::from_str::<serde_json::Value>(line) {
                    match span["name"].as_str() {
                        Some("Network_Span") if network_span.is_none() => network_span = Some(span),
                        Some("Root_Span_1") if span["status"] == "Ok" && root_span_1.is_none() => {
                            root_span_1 = Some(span)
                        }
                        Some("Root_Span_2") if root_span_2.is_none() => root_span_2 = Some(span),
                        _ => {}
                    }
                }
            }

            let network_span = network_span.expect("Network_Span not found");
            let root_span_1 = root_span_1.expect("Root_Span_1 not found");
            let root_span_2 = root_span_2.expect("Root_Span_2 not found");

            // Verify Network_Span timing
            let network_span_id = network_span["span_id"].to_string();
            let network_span_start_time = string_property_to_u64(&network_span, "start_time");
            let network_span_end_time = string_property_to_u64(&network_span, "end_time");

            // Because of the sleep above, the network span should be at least 100ms (units are microseconds)
            assert!(network_span_end_time - network_span_start_time >= 100_000);

            // Verify Root_Span_1 has the network span as a child
            assert_eq!(root_span_1["links"].as_array().unwrap().len(), 1); // we expect 1 child
            let root_1_span_start_time = string_property_to_u64(&root_span_1, "start_time");
            let root_1_span_end_time = string_property_to_u64(&root_span_1, "end_time");

            // The network span started *after* its parent
            assert!(network_span_start_time >= root_1_span_start_time);

            // The parent span ends *after* the child span (by at least 100ms)
            assert!(root_1_span_end_time - network_span_end_time >= 100_000);

            let child_span_id = root_span_1["links"][0]["span_id"].to_string();
            assert_eq!(child_span_id, network_span_id);

            // Verify Root_Span_2 has 2 events
            assert_eq!(root_span_2["events"].as_array().unwrap().len(), 2); // we expect 2 events
        });
    }

    /// Run `fork` and require the child to see the pipeline slot clear.
    #[cfg(target_os = "linux")]
    fn assert_slot_clear_in_child(fork: impl FnOnce() -> libc::pid_t) {
        let pid = fork();
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // Only atomic loads and _exit: the child must not touch locks
            // the parent's other threads may hold.
            let slot = unsafe { &*PIPELINE_SLOT.load(Ordering::Acquire) };
            let clear = slot.load(Ordering::Acquire).is_null();
            unsafe { libc::_exit(if clear { 0 } else { 1 }) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "the child inherited the parent's pipeline (raw wait status {status})"
        );
    }

    /// A raw `clone()` runs no `pthread_atfork` handlers, so only the
    /// wipe-on-fork page can clear the slot in this child.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_wipe_on_fork_page_clears_the_pipeline_slot() {
        shared_runtime().block_on(init_otel()).unwrap();
        assert_slot_clear_in_child(|| unsafe {
            libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0) as libc::pid_t
        });
    }

    /// Where the page is not wiped on fork (macOS, or a failed `madvise`),
    /// the fork handler clears the slot.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_fork_handler_clears_the_pipeline_slot() {
        shared_runtime().block_on(init_otel()).unwrap();
        let page = PIPELINE_SLOT.load(Ordering::Acquire).cast::<libc::c_void>();
        let len = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        assert_eq!(
            unsafe { libc::madvise(page, len, libc::MADV_KEEPONFORK) },
            0
        );
        assert_slot_clear_in_child(|| unsafe { libc::fork() });
        assert_eq!(
            unsafe { libc::madvise(page, len, libc::MADV_WIPEONFORK) },
            0
        );
    }

    #[test]
    fn test_span_reference_count() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(SPANS_JSON);
            init_otel().await.unwrap();
            let span = GlideOpenTelemetry::new_span("Root_Span_1");
            span.add_reference();
            assert_eq!(span.get_reference_count(), 2);
            drop(span);
        });
    }

    #[test]
    fn test_record_timeout_error() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(METRICS_JSON);
            init_otel().await.unwrap();
            GlideOpenTelemetry::record_timeout_error().unwrap();
            sleep(Duration::from_millis(2100)).await;
            GlideOpenTelemetry::record_timeout_error().unwrap();
            GlideOpenTelemetry::record_timeout_error().unwrap();

            // Add a sleep to wait for the metrics to be flushed
            sleep(Duration::from_millis(2100)).await;

            let file_content = std::fs::read_to_string(METRICS_JSON).unwrap();
            let lines: Vec<&str> = file_content
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();

            let metric_json: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
            assert_eq!(
                metric_json["scope_metrics"][0]["metrics"][0]["name"],
                "glide.timeout_errors"
            );
            assert_eq!(
                metric_json["scope_metrics"][0]["metrics"][0]["data_points"][0]["value"],
                1
            );
            let metric_json: serde_json::Value =
                serde_json::from_str(lines[lines.len() - 1]).unwrap();
            assert_eq!(
                metric_json["scope_metrics"][0]["metrics"][0]["data_points"][0]["value"],
                3
            );
        });
    }

    #[test]
    fn test_record_retry_attempts() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(METRICS_JSON);
            init_otel().await.unwrap();
            GlideOpenTelemetry::record_retry_attempt().unwrap();
            sleep(Duration::from_millis(2100)).await;
            GlideOpenTelemetry::record_retry_attempt().unwrap();
            GlideOpenTelemetry::record_retry_attempt().unwrap();

            // Add a sleep to wait for the metrics to be flushed
            sleep(Duration::from_millis(2100)).await;

            let file_content = std::fs::read_to_string(METRICS_JSON).unwrap();
            let lines: Vec<&str> = file_content
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();

            let metric_json: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
            let retry_metric = find_metric_by_name(&metric_json, "glide.retry_attempts")
                .expect("glide.retry_attempts metric not found");
            assert_eq!(retry_metric["data_points"][0]["value"], 1);

            let metric_json: serde_json::Value =
                serde_json::from_str(lines[lines.len() - 1]).unwrap();
            let retry_metric = find_metric_by_name(&metric_json, "glide.retry_attempts")
                .expect("glide.retry_attempts metric not found");
            assert_eq!(retry_metric["data_points"][0]["value"], 3);
        });
    }

    #[test]
    fn test_record_moved_error() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(METRICS_JSON);
            init_otel().await.unwrap();
            GlideOpenTelemetry::record_moved_error().unwrap();
            sleep(Duration::from_millis(2100)).await;
            GlideOpenTelemetry::record_moved_error().unwrap();
            GlideOpenTelemetry::record_moved_error().unwrap();

            // Add a sleep to wait for the metrics to be flushed
            sleep(Duration::from_millis(2100)).await;

            let file_content = std::fs::read_to_string(METRICS_JSON).unwrap();
            let lines: Vec<&str> = file_content
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();

            let metric_json: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
            let moved_metric = find_metric_by_name(&metric_json, "glide.moved_errors")
                .expect("glide.moved_errors metric not found");
            assert_eq!(moved_metric["data_points"][0]["value"], 1);

            let metric_json: serde_json::Value =
                serde_json::from_str(lines[lines.len() - 1]).unwrap();
            let moved_metric = find_metric_by_name(&metric_json, "glide.moved_errors")
                .expect("glide.moved_errors metric not found");
            assert_eq!(moved_metric["data_points"][0]["value"], 3);
        });
    }

    #[test]
    fn test_set_status_ok() {
        let rt = shared_runtime();
        rt.block_on(async {
            // Clear the file
            let _ = std::fs::remove_file(SPANS_JSON);

            init_otel().await.unwrap();
            let span = GlideOpenTelemetry::new_span("Root_Span_1");
            span.add_event("Event1");
            span.set_status(GlideSpanStatus::Ok);

            let child1 = span.add_span("Network_Span").unwrap();

            // Simulate some work
            sleep(Duration::from_millis(100)).await;
            child1.end();

            // Simulate that the parent span is still doing some work
            sleep(Duration::from_millis(100)).await;
            span.end();

            let span = GlideOpenTelemetry::new_span("Root_Span_2");
            span.add_event("Event1");
            span.add_event("Event2");
            span.set_status(GlideSpanStatus::Error("simple error".to_string())); // Fixed typo in "simple"
            drop(span); // writes the span

            sleep(Duration::from_millis(2100)).await;

            let file_content = std::fs::read_to_string(SPANS_JSON).unwrap();
            let lines: Vec<&str> = file_content
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();

            // Find the specific spans by name and status
            let mut ok_span: Option<serde_json::Value> = None;
            let mut error_span: Option<serde_json::Value> = None;

            for line in lines {
                if let Ok(span) = serde_json::from_str::<serde_json::Value>(line) {
                    if span["name"] == "Root_Span_1" && span["status"] == "Ok" {
                        ok_span = Some(span);
                    } else if span["name"] == "Root_Span_2" {
                        let status = span["status"].as_str().unwrap_or("");
                        if status.starts_with("Error") {
                            error_span = Some(span);
                        }
                    }
                }
            }

            let ok_span = ok_span.expect("Root_Span_1 with Ok status not found");
            assert_eq!(ok_span["status"], "Ok");

            let error_span = error_span.expect("Root_Span_2 with Error status not found");
            let status = error_span["status"].as_str().unwrap_or("");
            assert!(status.starts_with("Error"));
            assert!(status.contains("simple error"));
        });
    }

    #[test]
    fn test_protocol_from_env() {
        unsafe {
            std::env::remove_var("OTEL_EXPORTER_OTLP_PROTOCOL");
            std::env::remove_var("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL");
            std::env::remove_var("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL");
        }

        // default: None
        assert!(protocol_from_env(OtelSignal::Traces).is_none());

        unsafe { std::env::set_var("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc") };
        assert_eq!(protocol_from_env(OtelSignal::Traces), Some(Protocol::Grpc));

        unsafe { std::env::set_var("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "http/protobuf") };
        assert_eq!(
            protocol_from_env(OtelSignal::Metrics),
            Some(Protocol::HttpBinary)
        );

        unsafe {
            std::env::remove_var("OTEL_EXPORTER_OTLP_PROTOCOL");
            std::env::set_var("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json");
        }
        assert_eq!(
            protocol_from_env(OtelSignal::Traces),
            Some(Protocol::HttpJson)
        );
        unsafe {
            std::env::remove_var("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL");
            std::env::remove_var("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL");
        }
    }

    #[test]
    fn test_span_pointer_validation() {
        // Test null pointer validation
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0) });

        // Test misaligned pointer validation
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0x1001) }); // Not 8-byte aligned
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0x1002) }); // Not 8-byte aligned
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0x1007) }); // Not 8-byte aligned

        // Test address too low validation
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0x800) }); // Below MIN_VALID_ADDRESS
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0x100) }); // Way too low

        // Test address too high validation
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0x8000_0000_0000_0000) }); // Above MAX_VALID_ADDRESS
        assert!(unsafe { !GlideOpenTelemetry::is_span_pointer_valid(0xFFFF_FFFF_FFFF_FFFF) }); // Maximum u64

        // Test valid pointer ranges
        assert!(unsafe { GlideOpenTelemetry::is_span_pointer_valid(0x1000) }); // Minimum valid
        assert!(unsafe { GlideOpenTelemetry::is_span_pointer_valid(0x10000) }); // Reasonable heap address
        assert!(unsafe { GlideOpenTelemetry::is_span_pointer_valid(0x7FFF_FFFF_FFFF_FFF8) }); // Near maximum valid
    }

    #[test]
    fn test_span_from_pointer_validation() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            // Test with null pointer
            let result = unsafe { GlideOpenTelemetry::span_from_pointer(0) };
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid span pointer")
            );

            // Test with misaligned pointer
            let result = unsafe { GlideOpenTelemetry::span_from_pointer(0x1001) };
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("failed validation checks")
            );

            // Test with address too low
            let result = unsafe { GlideOpenTelemetry::span_from_pointer(0x800) };
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("failed validation checks")
            );

            // Note: We don't test with very high addresses that would cause segfaults
            // The validation function will catch these, but we can't safely test Arc conversion
        });
    }

    #[test]
    fn test_new_with_parent_creates_child_span() {
        let rt = shared_runtime();
        rt.block_on(async {
            let _ = std::fs::remove_file(SPANS_JSON);
            init_otel().await.unwrap();

            // Create parent span
            let parent_span = GlideOpenTelemetry::new_span("parent_span");

            // Create child span using new_with_parent
            let child_span_result =
                GlideSpanInner::new_with_parent("child_span", &parent_span.inner);
            assert!(
                child_span_result.is_ok(),
                "Failed to create child span with parent"
            );

            let child_span = child_span_result.unwrap();

            // Verify child span has different ID from parent
            let parent_id = parent_span.id();
            let child_id = child_span.id();
            assert_ne!(
                parent_id, child_id,
                "Child span should have different ID from parent"
            );

            // End spans to trigger export
            child_span.end();
            parent_span.end();

            // Wait for export
            sleep(Duration::from_millis(2100)).await;

            // Verify spans were exported
            let file_content = std::fs::read_to_string(SPANS_JSON).unwrap();
            let lines: Vec<&str> = file_content
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .collect();

            assert!(lines.len() >= 2, "Expected at least 2 spans to be exported");

            // Find child and parent spans in export
            let mut child_found = false;
            let mut parent_found = false;

            for line in lines {
                let span_json: serde_json::Value = serde_json::from_str(line).unwrap();
                let span_name = span_json["name"].as_str().unwrap();

                if span_name == "child_span" {
                    child_found = true;
                    // Verify child span has parent context
                    assert!(
                        span_json["parent_span_id"].is_string(),
                        "Child span should have parent_span_id"
                    );
                } else if span_name == "parent_span" {
                    parent_found = true;
                }
            }

            assert!(child_found, "Child span should be found in export");
            assert!(parent_found, "Parent span should be found in export");
        });
    }

    #[test]
    fn test_new_with_parent_error_handling() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            // Create a parent span
            let parent_span = GlideOpenTelemetry::new_span("error_test_parent");

            // Test creating child with empty name (should still work)
            let child_result = GlideSpanInner::new_with_parent("", &parent_span.inner);
            assert!(
                child_result.is_ok(),
                "Should be able to create child span with empty name"
            );

            // Test creating child with very long name (should still work)
            let long_name = "a".repeat(1000);
            let child_result = GlideSpanInner::new_with_parent(&long_name, &parent_span.inner);
            assert!(
                child_result.is_ok(),
                "Should be able to create child span with long name"
            );

            // Clean up
            if let Ok(child) = child_result {
                child.end();
            }
            parent_span.end();
        });
    }

    #[test]
    fn test_span_from_pointer_error_messages() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            // Test null pointer error message
            let result = unsafe { GlideOpenTelemetry::span_from_pointer(0) };
            assert!(result.is_err());
            let error_msg = result.unwrap_err().to_string();
            assert!(
                error_msg.contains("Invalid span pointer"),
                "Error message should mention invalid span pointer"
            );
            assert!(
                error_msg.contains("0x0"),
                "Error message should include the pointer value"
            );

            // Test misaligned pointer error message
            let result = unsafe { GlideOpenTelemetry::span_from_pointer(0x1001) };
            assert!(result.is_err());
            let error_msg = result.unwrap_err().to_string();
            assert!(
                error_msg.contains("failed validation checks"),
                "Error message should mention validation failure"
            );
            assert!(
                error_msg.contains("0x1001"),
                "Error message should include the pointer value"
            );

            // Test address too low error message
            let result = unsafe { GlideOpenTelemetry::span_from_pointer(0x800) };
            assert!(result.is_err());
            let error_msg = result.unwrap_err().to_string();
            assert!(
                error_msg.contains("failed validation checks"),
                "Error message should mention validation failure"
            );
        });
    }

    #[test]
    fn test_new_with_remote_context_valid_inputs() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            let result = GlideSpanInner::new_with_remote_context(
                "remote_child",
                "0af7651916cd43dd8448eb211c80319c", // valid 32-char hex trace ID
                "b7ad6b7169203331",                 // valid 16-char hex span ID
                1,                                  // trace flags
                None,
            );
            assert!(result.is_ok(), "Valid inputs should return Ok");

            let span = result.unwrap();
            span.end();
        });
    }

    #[test]
    fn test_new_with_remote_context_invalid_trace_id() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            let result = GlideSpanInner::new_with_remote_context(
                "remote_child",
                "not_valid_hex",
                "b7ad6b7169203331",
                1,
                None,
            );
            assert!(result.is_err(), "Invalid trace_id should return Err");
        });
    }

    #[test]
    fn test_new_with_remote_context_invalid_span_id() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            let result = GlideSpanInner::new_with_remote_context(
                "remote_child",
                "0af7651916cd43dd8448eb211c80319c",
                "zzzzzzzzzzzzzzzz", // 16 chars but not valid hex
                1,
                None,
            );
            assert!(result.is_err(), "Invalid span_id should return Err");
        });
    }

    #[test]
    fn test_validation_functions_fallback_behavior() {
        let rt = shared_runtime();
        rt.block_on(async {
            init_otel().await.unwrap();

            // Test that validation functions provide proper fallback behavior
            // when given invalid inputs

            let invalid_pointers = vec![
                0,                     // null
                0x1001,                // misaligned
                0x800,                 // too low
                0x8000_0000_0000_0000, // too high
            ];

            for &invalid_ptr in &invalid_pointers {
                // Validation should return false
                assert!(
                    unsafe { !GlideOpenTelemetry::is_span_pointer_valid(invalid_ptr) },
                    "Pointer 0x{:x} should be invalid",
                    invalid_ptr
                );

                // Safe conversion should return error
                let result = unsafe { GlideOpenTelemetry::span_from_pointer(invalid_ptr) };
                assert!(
                    result.is_err(),
                    "Conversion of invalid pointer 0x{:x} should fail",
                    invalid_ptr
                );

                // Error should contain meaningful information
                let error_msg = result.unwrap_err().to_string();
                assert!(
                    error_msg.contains("Invalid span pointer")
                        || error_msg.contains("failed validation"),
                    "Error message should be meaningful for pointer 0x{:x}: {}",
                    invalid_ptr,
                    error_msg
                );
            }
        });
    }

    #[test]
    fn test_validate_config_rejects_no_exporter() {
        let config = GlideOpenTelemetryConfigBuilder::default()
            .with_flush_interval(Duration::from_millis(1000))
            .build();
        let result = GlideOpenTelemetry::validate_config(config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains(
                "At least one of traces or metrics must be provided for OpenTelemetry configuration"
            ),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_config_accepts_traces_only() {
        let config = GlideOpenTelemetryConfigBuilder::default()
            .with_flush_interval(Duration::from_millis(1000))
            .with_trace_exporter(
                GlideOpenTelemetrySignalsExporter::File(PathBuf::from("/tmp/traces.json")),
                Some(50),
            )
            .build();
        assert!(GlideOpenTelemetry::validate_config(config).is_ok());
    }

    #[test]
    fn test_validate_config_accepts_metrics_only() {
        let config = GlideOpenTelemetryConfigBuilder::default()
            .with_flush_interval(Duration::from_millis(1000))
            .with_metrics_exporter(GlideOpenTelemetrySignalsExporter::File(PathBuf::from(
                "/tmp/metrics.json",
            )))
            .build();
        assert!(GlideOpenTelemetry::validate_config(config).is_ok());
    }
}
