use aws_config::BehaviorVersion;
use aws_credential_types::{Credentials, provider::ProvideCredentials};
use aws_sigv4::http_request::{
    SignableBody, SignableRequest, SignatureLocation, SigningSettings, sign,
};
use aws_sigv4::sign::v4;
use glide_logger::{log_debug, log_error, log_info, log_warn};
use rand::Rng;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use std::time::SystemTime;
use strum_macros::IntoStaticStr;
use thiserror::Error;
use tokio::sync::{Notify, RwLock};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};

/// Maximum refresh interval in seconds (12 hours)
const MAX_REFRESH_INTERVAL_SECONDS: u32 = 12 * 60 * 60; // 43200 seconds
/// Default refresh interval in seconds (5 minutes)
const DEFAULT_REFRESH_INTERVAL_SECONDS: u32 = 300; // 300 seconds (5min)
/// Warning threshold for refresh interval in seconds (15 minutes)
/// Setting refresh intervals above this value may have performance consequences
const WARNING_REFRESH_INTERVAL_SECONDS: u32 = 15 * 60; // 900 seconds
/// SigV4 presign expiration (15 minutes)
pub const TOKEN_TTL_SECONDS: u64 = 15 * 60; // 900

/// Exponential backoff settings for token generation
const TOKEN_GEN_MAX_ATTEMPTS: u32 = 8;
const TOKEN_GEN_INITIAL_BACKOFF_MS: u64 = 100;
/// Safety cap so we never sleep unreasonably long between attempts
const TOKEN_GEN_MAX_BACKOFF_MS: u64 = 3_000;

/// Callback type for supplying custom AWS credentials to IAM token signing.
/// Returns `(access_key_id, secret_access_key, session_token, expires_at)` or an error.
pub type CredentialsProvider = Arc<
    dyn Fn() -> Result<
            (
                String,
                String,
                Option<String>,
                Option<std::time::SystemTime>,
            ),
            GlideIAMError,
        > + Send
        + Sync,
>;

type CustomCredentials = (
    String,
    String,
    Option<String>,
    Option<std::time::SystemTime>,
);

fn validate_custom_credentials(
    credentials: CustomCredentials,
) -> Result<CustomCredentials, GlideIAMError> {
    if credentials.0.trim().is_empty() {
        return Err(GlideIAMError::CredentialsError(
            "Custom credentials provider returned a blank access_key_id".to_string(),
        ));
    }
    if credentials.1.trim().is_empty() {
        return Err(GlideIAMError::CredentialsError(
            "Custom credentials provider returned a blank secret_access_key".to_string(),
        ));
    }
    Ok(credentials)
}

/// Custom error type for IAM operations in Glide
#[derive(Clone, Debug, Error)]
pub enum GlideIAMError {
    /// Invalid refresh interval (must be 1 second to 12 hours)
    #[error(
        "IAM authentication error: Invalid refresh interval. Must be between 1 and {max}, got: {actual}"
    )]
    InvalidRefreshInterval { max: u32, actual: u32 },

    /// AWS credentials resolution error
    #[error("IAM authentication error: Failed to get AWS credentials: {0}")]
    CredentialsError(String),

    /// Token generation error
    #[error("IAM authentication error: Token generation failed: {0}")]
    TokenGenerationError(String),

    /// No callback error
    #[error("IAM authentication error: No token refresh callback set")]
    NoCallbackError,
}

/// AWS service type for IAM authentication
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoStaticStr)]
pub enum ServiceType {
    /// Amazon ElastiCache service
    #[strum(serialize = "elasticache")]
    ElastiCache = 0,

    /// Amazon MemoryDB service
    #[strum(serialize = "memorydb")]
    MemoryDB = 1,
}

/// Validate refresh interval (1 second to 12 hours, defaults to 5 minutes)
fn validate_refresh_interval(
    refresh_interval_seconds: Option<u32>,
) -> Result<Option<u32>, GlideIAMError> {
    match refresh_interval_seconds {
        Some(0) => {
            // Reject 0 as an invalid interval
            Err(GlideIAMError::InvalidRefreshInterval {
                max: MAX_REFRESH_INTERVAL_SECONDS,
                actual: 0,
            })
        }
        Some(interval) => {
            if interval >= MAX_REFRESH_INTERVAL_SECONDS {
                return Err(GlideIAMError::InvalidRefreshInterval {
                    max: MAX_REFRESH_INTERVAL_SECONDS,
                    actual: interval,
                });
            }

            // Log warning if interval is above 15 minutes
            if interval >= WARNING_REFRESH_INTERVAL_SECONDS {
                log_warn(
                    "IAM token refresh interval warning",
                    format!(
                        "Refresh interval of {} seconds ({}min) exceeds recommended maximum of {} seconds ({}min). \
                        This may increase the risk of token expiration. \
                        Consider using a shorter interval for better reliability.",
                        interval,
                        interval / 60,
                        WARNING_REFRESH_INTERVAL_SECONDS,
                        WARNING_REFRESH_INTERVAL_SECONDS / 60
                    ),
                );
            }

            Ok(Some(interval))
        }
        None => Ok(Some(DEFAULT_REFRESH_INTERVAL_SECONDS)),
    }
}

/// Get AWS credentials using the default credential chain
async fn get_signing_identity(
    region: &str,
    service_type: ServiceType,
) -> Result<aws_credential_types::Credentials, GlideIAMError> {
    let mut loader = aws_config::defaults(BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()));

    // Honor AWS_ENDPOINT_URL_STS like boto3 does, but require https to avoid
    // leaking credentials in transit. `.use_fips(false)` is needed because the
    // SDK endpoint resolver otherwise rejects URLs not on its FIPS list. Scoped
    // to this loader; SigV4 presigning is unaffected. See #5967.
    if let Ok(sts_endpoint) = std::env::var("AWS_ENDPOINT_URL_STS") {
        let sts_endpoint = sts_endpoint.trim();
        if !sts_endpoint.is_empty() {
            if !sts_endpoint.starts_with("https://") {
                return Err(GlideIAMError::CredentialsError(format!(
                    "AWS_ENDPOINT_URL_STS must use https:// to protect credentials in transit, got: {sts_endpoint}"
                )));
            }
            loader = loader
                .use_fips(false)
                .endpoint_url(sts_endpoint.to_string());
        }
    }

    let config = loader.load().await;

    let provider = config.credentials_provider().ok_or_else(|| {
        GlideIAMError::CredentialsError("No AWS credentials provider found".into())
    })?;

    let creds = provider
        .provide_credentials()
        .await
        .map_err(|e| GlideIAMError::CredentialsError(e.to_string()))?;

    let service_name: &'static str = service_type.into();
    Ok(Credentials::new(
        creds.access_key_id(),
        creds.secret_access_key(),
        creds.session_token().map(|s| s.to_string()),
        creds.expiry(),
        service_name,
    ))
}

/// Internal state structure for IAM token management
#[derive(Clone)]
pub(crate) struct IamTokenState {
    /// AWS region for signing requests
    region: String,
    /// ElastiCache/MemoryDB cluster name
    cluster_name: String,
    /// Username for the connection
    username: String,
    /// Service type (ElastiCache or MemoryDB)
    service_type: ServiceType,
    /// Token refresh interval in seconds
    refresh_interval_seconds: u32,
    /// Optional custom credentials callback.
    ///
    /// When `Some`, this closure is invoked to obtain AWS credentials
    /// `(access_key_id, secret_access_key, session_token, expires_at)` instead of using the
    /// default AWS credential chain. The callback must be `Send + Sync` so that
    /// it can be called from the async background refresh task.
    pub(crate) credentials_provider: Option<CredentialsProvider>,
    /// Shared by every clone, so the refresh task, the reconnect path and the
    /// manager wait on one provider call.
    provider_call: ProviderCall,
}

/// The most custom credentials provider calls that run at once in the process.
/// A call that never returns keeps its slot, so hung providers hold at most this
/// many blocked threads, however many clients are created or refreshed. Half of
/// tokio's default blocking pool, so a healthy burst of creations is not slowed.
const MAX_RUNNING_PROVIDER_CALLS: usize = 256;

/// Rebuilt after `fork()`: a child does not get the threads that hold the
/// parent's slots.
static PROVIDER_CALL_SLOTS: crate::fork_slot::ForkSlot<Arc<tokio::sync::Semaphore>> =
    crate::fork_slot::ForkSlot::new();

/// A provider call and when its first caller stops waiting for it.
struct RunningCall {
    call: JoinHandle<(std::time::Instant, ProviderResult)>,
    deadline: tokio::time::Instant,
}

/// A credentials provider call that is still running after its caller gave up
/// (a timeout or a dropped future). The next caller waits on it instead of calling
/// the provider again, so a provider that never returns holds one blocked thread
/// per manager, and a slow one can finish across callers.
#[derive(Clone, Default)]
struct ProviderCall(Arc<tokio::sync::Mutex<ProviderSlot>>);

#[derive(Default)]
struct ProviderSlot {
    running: Option<RunningCall>,
    /// The last result and when it finished, for callers that queued behind its call.
    last: Option<(std::time::Instant, ProviderResult)>,
}

type ProviderResult = Result<CustomCredentials, GlideIAMError>;

/// Whether a token may use credentials from a provider call that was already
/// running when the token was requested.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderCallSharing {
    /// Creation, background refresh and reconnect share a running or just-finished call.
    Shared,
    /// An explicit refresh waits for a running call, then calls the provider itself,
    /// so it never returns credentials fetched before it was requested.
    OwnCall,
}

impl ProviderCall {
    /// Waits up to `timeout` on a new call. A caller that finds a call running waits
    /// only until that call's first caller gave up, then fails at once, as the
    /// bindings' providers do while an earlier invocation still runs.
    async fn run(
        &self,
        provider: &CredentialsProvider,
        timeout: Duration,
        sharing: ProviderCallSharing,
    ) -> ProviderResult {
        let shared = sharing == ProviderCallSharing::Shared;
        let deadline = tokio::time::Instant::now() + timeout;
        let arrived = std::time::Instant::now();
        let still_running = || {
            GlideIAMError::CredentialsError(
                "Previous credentials provider call is still running".to_string(),
            )
        };
        let mut slot = tokio::time::timeout_at(deadline, self.0.lock())
            .await
            .map_err(|_| still_running())?;
        let slot = &mut *slot;
        // A call that finished while this caller queued behind it answers for it too.
        if shared
            && slot.running.is_none()
            && let Some((finished, result)) = &slot.last
            && *finished >= arrived
        {
            return result.clone();
        }
        let running = &mut slot.running;
        // A result nobody waited for is used only while it is fresh and its
        // credentials have not expired. It leaves the slot before it is awaited, so
        // a panicked call is reported once.
        if let Some(kept) = running.take_if(|kept| kept.call.is_finished()) {
            let (finished, result) = kept.call.await.map_err(provider_panicked)?;
            slot.last = Some((finished, result.clone()));
            if shared && finished.elapsed() <= timeout && !credentials_expired(&result) {
                return result;
            }
        }
        loop {
            let started_here = running.is_none();
            if started_here {
                let slots = PROVIDER_CALL_SLOTS.get_or_init(|| {
                    Arc::new(tokio::sync::Semaphore::new(MAX_RUNNING_PROVIDER_CALLS))
                });
                let permit = tokio::time::timeout_at(deadline, Arc::clone(slots).acquire_owned())
                    .await
                    .map_err(|_| {
                        GlideIAMError::CredentialsError(format!(
                            "Waited {timeout:?} for one of the {MAX_RUNNING_PROVIDER_CALLS} \
                             credentials provider slots; other provider calls in this process \
                             have not returned."
                        ))
                    })?
                    .expect("the provider call semaphore is never closed");
                let provider = Arc::clone(provider);
                *running = Some(RunningCall {
                    call: tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let result = provider();
                        (std::time::Instant::now(), result)
                    }),
                    deadline,
                });
            }
            let kept = running.as_mut().expect("set above");
            let Ok(joined) = tokio::time::timeout_at(kept.deadline, &mut kept.call).await else {
                return Err(if started_here {
                    GlideIAMError::CredentialsError(format!(
                        "Custom credentials callback did not return within {timeout:?}, \
                         counting any wait for an earlier provider call. \
                         Check your GlideCredentialProvider implementation."
                    ))
                } else {
                    still_running()
                });
            };
            *running = None;
            let (finished, result) = joined.map_err(provider_panicked)?;
            slot.last = Some((finished, result.clone()));
            // An explicit refresh that waited for an earlier call now makes its own.
            if shared || started_here {
                return result;
            }
        }
    }
}

fn credentials_expired(result: &ProviderResult) -> bool {
    matches!(result, Ok((.., Some(expires_at))) if *expires_at <= SystemTime::now())
}

fn provider_panicked(error: tokio::task::JoinError) -> GlideIAMError {
    GlideIAMError::CredentialsError(format!("spawn_blocking panicked: {error}"))
}

impl std::fmt::Debug for IamTokenState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IamTokenState")
            .field("region", &self.region)
            .field("cluster_name", &self.cluster_name)
            .field("username", &self.username)
            .field("service_type", &self.service_type)
            .field("refresh_interval_seconds", &self.refresh_interval_seconds)
            .field(
                "credentials_provider",
                &self
                    .credentials_provider
                    .as_ref()
                    .map(|_| "<custom callback>"),
            )
            .finish()
    }
}

/// IAM-based token manager for ElastiCache/MemoryDB.
///
/// - Tokens: valid 15m, refreshed every 5m by default.
/// - Refresh: periodic, uses exponential backoff with ±20% jitter on failures.
/// - Failures: logged only; cached token stays valid until expiry.
/// - Thread-safe via `Arc<RwLock<...>>` for token cache and `Arc<AtomicBool>` for change notification.
pub struct IAMTokenManager {
    /// Cached auth token, stored in an `Arc<RwLock<String>>` to allow many concurrent readers,
    /// safe exclusive writes on refresh, and shared access across async tasks.
    cached_token: Arc<RwLock<String>>,
    /// Timestamp of when the cached token was last generated/refreshed.
    token_created_at: Arc<RwLock<tokio::time::Instant>>,
    /// IAM token state containing all configuration
    iam_token_state: IamTokenState,
    /// Background refresh task handle
    refresh_task: Option<JoinHandle<()>>,
    /// Shutdown signal for graceful task termination
    shutdown_notify: Arc<Notify>,
    /// Atomic flag to signal when token has changed (for efficient change detection)
    token_changed: Arc<AtomicBool>,
    /// Monotonically increasing generation counter, bumped on every successful refresh.
    ///
    /// Unlike `token_changed`, this lets multiple independent consumers (e.g. the
    /// ordinary command path and the scope AUTH path) each track their own
    /// "last seen generation" and detect a rotation without racing to clear a
    /// single shared flag.
    token_generation: Arc<AtomicU64>,
}

/// Custom Debug implementation for IAMTokenManager
impl std::fmt::Debug for IAMTokenManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IAMTokenManager")
            .field("cached_token", &"<RwLock<String>>")
            .field("iam_token_state", &self.iam_token_state)
            .field("refresh_task", &self.refresh_task.is_some())
            .field("shutdown_notify", &"<Notify>")
            .field("token_changed", &self.token_changed.load(Ordering::Relaxed))
            .field(
                "token_generation",
                &self.token_generation.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl IAMTokenManager {
    /// Create a new IAM token manager
    ///
    /// # Arguments
    /// * `cluster_name` - The ElastiCache/MemoryDB cluster name
    /// * `username` - Username for authentication
    /// * `region` - AWS region of the cluster
    /// * `service_type` - Service type (ElastiCache or MemoryDB)
    /// * `refresh_interval_seconds` - Optional refresh interval in seconds. Defaults to 5 minutes (300 seconds).
    ///   Maximum allowed is 12 hours (43200 seconds). Values above 15 minutes (900 seconds) will log a warning
    ///   about potential performance consequences.
    /// * `credentials_provider` - Optional custom callback to retrieve AWS credentials.
    ///   When `Some`, this closure is called instead of the default AWS credential chain.
    ///   Returns `(access_key_id, secret_access_key, session_token, expires_at)` where session token
    ///   may be `None` for long-term credentials.
    ///   When `None`, the default AWS credential chain (environment variables,
    ///   `~/.aws/credentials`, EC2/ECS metadata, etc.) is used.
    pub async fn new(
        cluster_name: String,
        username: String,
        region: String,
        service_type: ServiceType,
        refresh_interval_seconds: Option<u32>,
        credentials_provider: Option<CredentialsProvider>,
    ) -> Result<Self, GlideIAMError> {
        let validated_refresh_interval = validate_refresh_interval(refresh_interval_seconds)?;

        let state = IamTokenState {
            region,
            cluster_name,
            username,
            service_type,
            refresh_interval_seconds: validated_refresh_interval
                .unwrap_or(DEFAULT_REFRESH_INTERVAL_SECONDS),
            credentials_provider,
            provider_call: ProviderCall::default(),
        };

        // Generate initial token using the state
        let initial_token =
            Self::generate_token_with_backoff(&state, ProviderCallSharing::Shared).await?;

        Ok(Self {
            cached_token: Arc::new(RwLock::new(initial_token)),
            token_created_at: Arc::new(RwLock::new(tokio::time::Instant::now())),
            iam_token_state: state,
            refresh_task: None,
            shutdown_notify: Arc::new(Notify::new()),
            token_changed: Arc::new(AtomicBool::new(true)), // Initially true to trigger first AUTH
            // Starts at 1 (not 0) so a fresh consumer with a default "last seen
            // generation" of 0 immediately observes a mismatch and picks up the
            // initial token, mirroring token_changed's "initially true" behavior.
            token_generation: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Start the background token refresh task
    pub fn start_refresh_task(&mut self) {
        if self.refresh_task.is_some() {
            return; // Task already running
        }

        let iam_token_state = self.iam_token_state.clone();
        let cached_token = Arc::clone(&self.cached_token);
        let token_created_at = Arc::clone(&self.token_created_at);
        let shutdown_notify = Arc::clone(&self.shutdown_notify);
        let token_changed = Arc::clone(&self.token_changed);
        let token_generation = Arc::clone(&self.token_generation);

        let task = tokio::spawn(Self::token_refresh_task(
            iam_token_state,
            cached_token,
            token_created_at,
            shutdown_notify,
            token_changed,
            token_generation,
        ));

        self.refresh_task = Some(task);
    }

    /// Background token refresh task implementation
    async fn token_refresh_task(
        iam_token_state: IamTokenState,
        cached_token: Arc<RwLock<String>>,
        token_created_at: Arc<RwLock<tokio::time::Instant>>,
        shutdown_notify: Arc<Notify>,
        token_changed: Arc<AtomicBool>,
        token_generation: Arc<AtomicU64>,
    ) {
        let refresh_interval = Duration::from_secs(iam_token_state.refresh_interval_seconds as u64);

        let mut interval_timer = interval(refresh_interval);
        interval_timer.set_missed_tick_behavior(MissedTickBehavior::Skip);

        // Skip the first tick since we already have an initial token
        interval_timer.tick().await;

        loop {
            tokio::select! {
                _ = interval_timer.tick() => {
                    Self::handle_token_refresh(&iam_token_state, &cached_token, &token_created_at, &token_changed, &token_generation).await;
                }
                _ = shutdown_notify.notified() => {
                    log_info("IAM token refresh task shutting down", "");
                    break;
                }
            }
        }
    }

    /// Generate and publish a fresh cached token.
    ///
    /// The cache and generation are changed only after token generation succeeds,
    /// so callers can choose how to report failure without invalidating the token
    /// that existing connections are still using.
    async fn refresh_cached_token(
        iam_token_state: &IamTokenState,
        cached_token: &Arc<RwLock<String>>,
        token_created_at: &Arc<RwLock<tokio::time::Instant>>,
        token_changed: &Arc<AtomicBool>,
        token_generation: &Arc<AtomicU64>,
        sharing: ProviderCallSharing,
    ) -> Result<(), GlideIAMError> {
        let new_token = Self::generate_token_with_backoff(iam_token_state, sharing).await?;
        Self::set_cached_token_static(cached_token, new_token).await;
        {
            let mut ts = token_created_at.write().await;
            *ts = tokio::time::Instant::now();
        }
        token_changed.store(true, Ordering::Release);
        token_generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Automatic refresh keeps the cached token usable when its provider fails.
    async fn handle_token_refresh(
        iam_token_state: &IamTokenState,
        cached_token: &Arc<RwLock<String>>,
        token_created_at: &Arc<RwLock<tokio::time::Instant>>,
        token_changed: &Arc<AtomicBool>,
        token_generation: &Arc<AtomicU64>,
    ) {
        if Self::refresh_cached_token(
            iam_token_state,
            cached_token,
            token_created_at,
            token_changed,
            token_generation,
            ProviderCallSharing::Shared,
        )
        .await
        .is_err()
        {
            // Backoff routine has already logged the failure details.
            // Do not re-log credentials to avoid exposing provider data.
            log_error(
                "IAM token refresh failed",
                "Could not refresh token after backoff. Check your GlideCredentialProvider implementation.",
            );
        }
    }

    /// Generate a token with exponential backoff + ±20% jitter.
    /// Retries up to `TOKEN_GEN_MAX_ATTEMPTS`, doubling backoff each time (capped).
    /// Returns token on success, last error on failure.
    pub(crate) async fn generate_token_with_backoff(
        state: &IamTokenState,
        sharing: ProviderCallSharing,
    ) -> Result<String, GlideIAMError> {
        let mut attempt: u32 = 0;
        let mut backoff_ms = TOKEN_GEN_INITIAL_BACKOFF_MS;

        loop {
            match Self::generate_token_static(state, sharing).await {
                Ok(token) => {
                    return Ok(token);
                }
                Err(e) => {
                    // CredentialsError means the custom provider threw an exception or
                    // returned invalid credentials. This is a programming/configuration
                    // error, not a transient failure — retrying will not help.
                    if matches!(e, GlideIAMError::CredentialsError(_)) {
                        log_error(
                            "IAM token generation failed",
                            "Custom credentials provider returned an error. \
                             Check your GlideCredentialProvider implementation.",
                        );
                        return Err(e);
                    }

                    attempt += 1;

                    if attempt >= TOKEN_GEN_MAX_ATTEMPTS {
                        log_error(
                            "IAM token generation failed",
                            format!(
                                "Exhausted {} attempts with exponential backoff. \
                                 Check your GlideCredentialProvider implementation for details.",
                                TOKEN_GEN_MAX_ATTEMPTS
                            ),
                        );
                        return Err(e);
                    }

                    log_warn(
                        "IAM token generation failed",
                        format!(
                            "Attempt {}/{}: credentials provider returned an error. \
                             Retrying in {}ms.",
                            attempt, TOKEN_GEN_MAX_ATTEMPTS, backoff_ms
                        ),
                    );

                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;

                    // Exponential increase with cap
                    // Add random jitter of ±20% to backoff_ms
                    let jitter = (backoff_ms as f64 * 0.2) as u64;
                    let min = backoff_ms.saturating_sub(jitter);
                    let max = backoff_ms.saturating_add(jitter);
                    let mut rng = rand::thread_rng();
                    backoff_ms = rng.gen_range(min..=max);

                    // Exponential increase with cap
                    backoff_ms = (backoff_ms.saturating_mul(2)).min(TOKEN_GEN_MAX_BACKOFF_MS);
                }
            }
        }
    }

    /// Force refresh the token immediately.
    ///
    /// Unlike the background refresh loop, explicit refresh reports provider or
    /// signing failures to its caller. A failure leaves the cached token and its
    /// generation unchanged.
    ///
    /// If a provider call is already running, it waits for that call and then calls
    /// the provider again, so a refresh made after a credential rotation never signs
    /// with credentials fetched before it.
    pub async fn refresh_token(&self) -> Result<(), GlideIAMError> {
        Self::refresh_cached_token(
            &self.iam_token_state,
            &self.cached_token,
            &self.token_created_at,
            &self.token_changed,
            &self.token_generation,
            ProviderCallSharing::OwnCall,
        )
        .await
    }

    /// Stop the background refresh task gracefully
    pub async fn stop_refresh_task(&mut self) {
        if let Some(task) = self.refresh_task.take() {
            self.shutdown_notify.notify_one();
            // Give the task a moment to shut down gracefully
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
    }

    /// Set a new cached token (static version for use in background tasks)
    async fn set_cached_token_static(cached_token: &Arc<RwLock<String>>, new_token: String) {
        let mut token_guard = cached_token.write().await;
        *token_guard = new_token;
    }

    /// Get the current cached token
    pub async fn get_token(&self) -> String {
        let token_guard = self.cached_token.read().await;
        token_guard.clone()
    }

    /// Returns the IAM username configured for this manager.
    pub(crate) fn username(&self) -> &str {
        &self.iam_token_state.username
    }

    /// Check if token has changed since last check
    pub fn token_changed(&self) -> bool {
        self.token_changed.load(Ordering::Acquire)
    }

    /// Clear the token changed flag after handling the change
    pub fn clear_token_changed(&self) {
        self.token_changed.store(false, Ordering::Release)
    }

    /// Returns the current token generation number (see the `token_generation` field).
    pub(crate) fn token_generation(&self) -> u64 {
        self.token_generation.load(Ordering::Acquire)
    }

    /// Create a lightweight handle to the token cache for use by the reconnection path.
    ///
    /// The returned handle shares the same `Arc`s as this manager, so any token
    /// refresh performed by the background task is immediately visible through
    /// the handle without requiring a reference back to the full `IAMTokenManager`.
    pub fn get_token_handle(&self) -> crate::client::IAMTokenHandle {
        crate::client::IAMTokenHandle {
            cached_token: Arc::clone(&self.cached_token),
            token_created_at: Arc::clone(&self.token_created_at),
            iam_token_state: self.iam_token_state.clone(),
        }
    }

    /// Generate IAM authentication token using SigV4 signing (valid for 15 minutes)
    async fn generate_token_static(
        state: &IamTokenState,
        sharing: ProviderCallSharing,
    ) -> Result<String, GlideIAMError> {
        let service_name: &'static str = state.service_type.into();
        let signing_time = SystemTime::now();
        let hostname = state.cluster_name.clone();
        let base_url = build_base_url(&hostname, &state.username);

        // Fetch fresh credentials on every token generation to handle credential rotation
        // (e.g., EC2 instance profile credentials rotate every ~6 hours).
        // When a custom credentials callback is configured, use it; otherwise fall back to
        // the default AWS credential chain.
        let creds = if let Some(provider) = &state.credentials_provider {
            // Bound the callback with a timeout so a slow or hung credentials
            // provider (e.g. an unreachable Vault endpoint) cannot block token
            // refresh indefinitely.  10 seconds is generous for a network round
            // trip while still being short enough to surface the problem quickly.
            const CREDENTIALS_CALLBACK_TIMEOUT: Duration = Duration::from_secs(10);
            let credentials = state
                .provider_call
                .run(provider, CREDENTIALS_CALLBACK_TIMEOUT, sharing)
                .await?;
            let (access_key_id, secret_access_key, session_token, expires_at) =
                validate_custom_credentials(credentials)?;
            aws_credential_types::Credentials::new(
                access_key_id,
                secret_access_key,
                session_token,
                expires_at,
                "glide-custom-credentials",
            )
        } else {
            get_signing_identity(&state.region, state.service_type).await?
        };
        let identity_value = creds.into();

        let mut signing_settings = SigningSettings::default();
        signing_settings.signature_location = SignatureLocation::QueryParams;
        signing_settings.expires_in = Some(Duration::from_secs(TOKEN_TTL_SECONDS));

        let signing_params = v4::SigningParams::builder()
            .identity(&identity_value)
            .region(&state.region)
            .name(service_name)
            .time(signing_time)
            .settings(signing_settings)
            .build()
            .map_err(|e| {
                GlideIAMError::TokenGenerationError(format!("Failed to build signing params: {e}"))
            })?
            .into();

        // Create signable request with the simple hostname
        let signable_request = SignableRequest::new(
            "GET",
            &base_url,
            std::iter::empty(),
            SignableBody::Bytes(b""),
        )
        .map_err(|e| {
            GlideIAMError::TokenGenerationError(format!("Failed to create signable request: {e}"))
        })?;

        // Sign the request (with presigning settings, this will generate query parameters)
        let (instructions, _sig) = sign(signable_request, &signing_params)
            .map_err(|e| GlideIAMError::TokenGenerationError(format!("Failed to sign: {e}")))?
            .into_parts();

        // Build a temporary HTTP request to apply the signing instructions
        let mut req = http::Request::builder()
            .method("GET")
            .uri(&base_url)
            .header("host", &hostname)
            .body(())
            .map_err(|e| {
                GlideIAMError::TokenGenerationError(format!("Build HTTP request failed: {e}"))
            })?;

        instructions.apply_to_request_http1x(&mut req);

        // Extract the token from the signed request URI
        let token = strip_scheme(req.uri().to_string());
        log_debug("Generated new IAM token", "");
        Ok(token)
    }
}

impl Drop for IAMTokenManager {
    fn drop(&mut self) {
        // Signal shutdown to the background task
        self.shutdown_notify.notify_one();

        // Note: We can't await in Drop, so the task cleanup happens in stop_refresh_task()
        // or will be handled by the tokio runtime when the JoinHandle is dropped
    }
}

/// Build the presign base URL for the target host and user.
fn build_base_url(hostname: &str, username: &str) -> String {
    format!(
        "https://{}/?Action=connect&User={}",
        hostname,
        urlencoding::encode(username)
    )
}

/// Remove `http://` or `https://` scheme from a URL string.
fn strip_scheme(full: String) -> String {
    full.strip_prefix("https://")
        .or_else(|| full.strip_prefix("http://"))
        .unwrap_or(&full)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::ProviderCallSharing::Shared;
    use super::*;
    use serde_json;
    use serial_test::serial;
    use std::env;
    use std::fs;
    use std::sync::Once;
    use tokio::time::{Duration, sleep};

    const IAM_TOKENS_JSON: &str = "/tmp/iam_tokens.json";

    #[test]
    fn custom_credentials_reject_blank_required_keys() {
        let blank_access =
            validate_custom_credentials((" \t ".to_string(), "secret".to_string(), None, None))
                .expect_err("blank access key must fail");
        assert!(blank_access.to_string().contains("access_key_id"));

        let blank_secret =
            validate_custom_credentials(("access".to_string(), "\n ".to_string(), None, None))
                .expect_err("blank secret key must fail");
        assert!(blank_secret.to_string().contains("secret_access_key"));
    }

    #[test]
    fn custom_credentials_preserve_original_strings() {
        let credentials = (
            " access ".to_string(),
            " secret ".to_string(),
            Some(" token ".to_string()),
            None,
        );

        let validated =
            validate_custom_credentials(credentials.clone()).expect("credentials should be valid");

        assert_eq!(validated, credentials);
    }

    // This ensures the file is deleted once before all tests
    static INIT: Once = Once::new();

    fn initialize_test_environment() {
        INIT.call_once(|| {
            let _ = std::fs::remove_file(IAM_TOKENS_JSON);
            log_info("Test setup", "Cleaned up old IAM token log file");
        });
    }

    /// Helper function to set up mock AWS credentials for testing
    fn setup_test_credentials() {
        unsafe {
            env::set_var("AWS_ACCESS_KEY_ID", "test_access_key");
            env::set_var("AWS_SECRET_ACCESS_KEY", "test_secret_key");
            env::set_var("AWS_SESSION_TOKEN", "test_session_token");
        }
    }

    /// Helper function to save token to JSON file for inspection
    fn save_token_to_file(test_name: &str, token: &str, state: &IamTokenState) {
        let token_data = serde_json::json!({
            "test_name": test_name,
            "token": token,
            "region": state.region,
            "cluster_name": state.cluster_name,
            "username": state.username,
            "service_type": format!("{:?}", state.service_type),
            "refresh_interval_seconds": state.refresh_interval_seconds,
            "timestamp": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        });

        // Read existing content or create new array
        let mut tokens = if let Ok(content) = fs::read_to_string(IAM_TOKENS_JSON) {
            serde_json::from_str::<Vec<serde_json::Value>>(&content).unwrap_or_else(|_| Vec::new())
        } else {
            Vec::new()
        };

        tokens.push(token_data);

        // Write back to file
        if let Ok(json_string) = serde_json::to_string_pretty(&tokens) {
            let _ = fs::write(IAM_TOKENS_JSON, json_string);
        }
    }

    /// Helper function to create IAMTokenState for testing
    fn create_test_state(
        region: &str,
        cluster_name: &str,
        username: &str,
        service_type: ServiceType,
    ) -> IamTokenState {
        IamTokenState {
            region: region.to_string(),
            cluster_name: cluster_name.to_string(),
            username: username.to_string(),
            service_type,
            refresh_interval_seconds: DEFAULT_REFRESH_INTERVAL_SECONDS,
            credentials_provider: None,
            provider_call: ProviderCall::default(),
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_with_atomic_flag() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        // Create IAM token manager
        let mut manager = IAMTokenManager::new(
            cluster_name,
            username,
            region,
            ServiceType::ElastiCache,
            Some(2), // 2 second refresh interval for fast testing
            None,    // credentials_provider
        )
        .await
        .unwrap();

        // Initially, token_changed should be true (to trigger first AUTH)
        assert!(
            manager.token_changed(),
            "Initial token_changed should be true"
        );

        // Clear the flag
        manager.clear_token_changed();
        assert!(
            !manager.token_changed(),
            "After clear, token_changed should be false"
        );

        // Start the refresh task
        manager.start_refresh_task();

        // Wait for a refresh cycle
        sleep(Duration::from_secs(3)).await;

        // After refresh, flag should be true again
        assert!(
            manager.token_changed(),
            "After refresh, token_changed should be true"
        );

        // Stop the refresh task
        manager.stop_refresh_task().await;

        log_info(
            "Test completed successfully!",
            "Atomic flag working as expected",
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_manual_refresh_sets_flag() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        // Create IAM token manager
        let manager = IAMTokenManager::new(
            cluster_name,
            username,
            region,
            ServiceType::ElastiCache,
            None,
            None, // credentials_provider
        )
        .await
        .unwrap();

        // Clear the initial flag
        manager.clear_token_changed();
        assert!(!manager.token_changed(), "Flag should be false after clear");

        // Manually refresh the token
        manager.refresh_token().await.unwrap();

        // Verify that the flag was set
        assert!(
            manager.token_changed(),
            "Flag should be true after manual refresh"
        );

        log_info("Manual refresh test completed successfully!", "");
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_new_creates_initial_token() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        let result = IAMTokenManager::new(
            cluster_name.clone(),
            username.clone(),
            region.clone(),
            ServiceType::ElastiCache,
            None,
            None, // credentials_provider
        )
        .await;

        assert!(result.is_ok(), "IAMTokenManager creation should succeed");

        let manager = result.unwrap();
        let token = manager.get_token().await;

        // Save token to JSON file for inspection
        let state = create_test_state(&region, &cluster_name, &username, ServiceType::ElastiCache);
        save_token_to_file(
            "test_iam_token_manager_new_creates_initial_token",
            &token,
            &state,
        );

        assert!(!token.is_empty(), "Initial token should not be empty");
        assert!(
            token.starts_with(&format!("{}/", cluster_name)),
            "Token should start with cluster name"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_get_token_returns_cached_token() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        let manager = IAMTokenManager::new(
            cluster_name,
            username,
            region,
            ServiceType::ElastiCache,
            None,
            None, // credentials_provider
        )
        .await
        .unwrap();

        let token1 = manager.get_token().await;
        let token2 = manager.get_token().await;

        assert_eq!(
            token1, token2,
            "get_token should return the same cached token"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_refresh_token_updates_cached_token() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        let manager = IAMTokenManager::new(
            cluster_name.clone(),
            username.clone(),
            region.clone(),
            ServiceType::ElastiCache,
            None,
            None, // credentials_provider
        )
        .await
        .unwrap();

        let initial_token = manager.get_token().await;

        // Save initial token to JSON file for inspection
        let state = create_test_state(&region, &cluster_name, &username, ServiceType::ElastiCache);
        save_token_to_file(
            "test_iam_token_manager_refresh_token_updates_cached_token_initial",
            &initial_token,
            &state,
        );

        // Wait at least 1 second to ensure timestamp difference in AWS SigV4 signing
        sleep(Duration::from_secs(1)).await;

        manager.refresh_token().await.unwrap();

        let new_token = manager.get_token().await;

        // Save refreshed token to JSON file for inspection
        let state = create_test_state(&region, &cluster_name, &username, ServiceType::ElastiCache);
        save_token_to_file(
            "test_iam_token_manager_refresh_token_updates_cached_token_refreshed",
            &new_token,
            &state,
        );

        // Tokens should be different due to different timestamps in signing
        assert_ne!(
            initial_token, new_token,
            "Refreshed token should be different from initial token"
        );
        assert!(
            new_token.starts_with(&format!("{}/", cluster_name)),
            "New token should still start with cluster name"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_start_and_stop_refresh_task() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        let mut manager = IAMTokenManager::new(
            cluster_name,
            username,
            region,
            ServiceType::ElastiCache,
            Some(1), // 1 minute refresh interval for faster testing
            None,    // credentials_provider
        )
        .await
        .unwrap();

        // Start the refresh task
        manager.start_refresh_task();
        assert!(
            manager.refresh_task.is_some(),
            "Refresh task should be started"
        );

        // Starting again should not create a new task
        manager.start_refresh_task();
        assert!(
            manager.refresh_task.is_some(),
            "Refresh task should still exist"
        );

        // Stop the refresh task
        manager.stop_refresh_task().await;
        assert!(
            manager.refresh_task.is_none(),
            "Refresh task should be stopped"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_refresh_interval_validation() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        // Test valid refresh intervals in seconds
        let valid_intervals = [60, 900, 21600, 43199]; // 1 minute, 15 minutes, 6 hours, 12 hours - 1 sec
        for interval in valid_intervals {
            let result = IAMTokenManager::new(
                cluster_name.clone(),
                username.clone(),
                region.clone(),
                ServiceType::ElastiCache,
                Some(interval),
                None, // credentials_provider
            )
            .await;

            assert!(
                result.is_ok(),
                "IAMTokenManager creation should succeed with valid interval: {interval} seconds"
            );
        }

        // Test invalid refresh intervals (greater than 43200 seconds / 12 hours)
        let invalid_intervals = [0, 43200, 86400, 172800]; // 0, 12 hours, 24 hours, 48 hours
        for interval in invalid_intervals {
            let result = IAMTokenManager::new(
                cluster_name.clone(),
                username.clone(),
                region.clone(),
                ServiceType::ElastiCache,
                Some(interval),
                None, // credentials_provider
            )
            .await;

            assert!(
                result.is_err(),
                "IAMTokenManager creation should fail with invalid interval: {interval} seconds"
            );

            let error = result.unwrap_err();
            match error {
                GlideIAMError::InvalidRefreshInterval { max, actual } => {
                    assert_eq!(
                        max, MAX_REFRESH_INTERVAL_SECONDS,
                        "Max value should be 43200 seconds"
                    );
                    assert_eq!(actual, interval, "Actual value should match input interval");
                }
                _ => panic!("Expected InvalidRefreshInterval error, got: {error:?}"),
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_generates_new_token_every_x_seconds() {
        initialize_test_environment();
        setup_test_credentials();

        // Configurable refresh time constant (can be changed)
        const REFRESH_TIME_SECONDS: u32 = 2;

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-east-1".to_string();

        // Create IAMTokenManager with 2-second refresh interval
        let mut manager = IAMTokenManager::new(
            cluster_name.clone(),
            username.clone(),
            region.clone(),
            ServiceType::ElastiCache,
            Some(REFRESH_TIME_SECONDS),
            None, // credentials_provider
        )
        .await
        .unwrap();

        // Get initial token
        let initial_token = manager.get_token().await;
        assert!(
            !initial_token.is_empty(),
            "Initial token should not be empty"
        );

        // Save initial token to JSON file for inspection
        let state = create_test_state(&region, &cluster_name, &username, ServiceType::ElastiCache);
        save_token_to_file(
            "test_iam_token_manager_generates_new_token_every_5_seconds_initial",
            &initial_token,
            &state,
        );

        // Start the refresh task
        manager.start_refresh_task();

        // Wait for first refresh (5 seconds + small buffer)
        sleep(Duration::from_secs(REFRESH_TIME_SECONDS as u64 + 1)).await;

        let first_refresh_token = manager.get_token().await;
        assert_ne!(
            initial_token, first_refresh_token,
            "Token should be different after first refresh interval"
        );

        // Save first refreshed token to JSON file for inspection
        save_token_to_file(
            "test_iam_token_manager_generates_new_token_every_5_seconds_first_refresh",
            &first_refresh_token,
            &state,
        );

        // Wait for second refresh (another 5 seconds + small buffer)
        sleep(Duration::from_secs(REFRESH_TIME_SECONDS as u64 + 1)).await;

        let second_refresh_token = manager.get_token().await;
        assert_ne!(
            first_refresh_token, second_refresh_token,
            "Token should be different after second refresh interval"
        );
        assert_ne!(
            initial_token, second_refresh_token,
            "Second refresh token should be different from initial token"
        );

        // Save second refreshed token to JSON file for inspection
        save_token_to_file(
            "test_iam_token_manager_generates_new_token_every_5_seconds_second_refresh",
            &second_refresh_token,
            &state,
        );

        // Verify all tokens have the correct format
        for (name, token) in [
            ("initial", &initial_token),
            ("first_refresh", &first_refresh_token),
            ("second_refresh", &second_refresh_token),
        ] {
            assert!(
                token.starts_with(&format!("{}/", cluster_name)),
                "{name} token should start with cluster name"
            );
            assert!(
                token.contains("Action=connect"),
                "{name} token should contain Action=connect"
            );
            assert!(
                token.contains("X-Amz-Expires=900"),
                "{name} token should contain 15-minute expiration"
            );
            assert!(
                token.contains("X-Amz-Signature="),
                "{name} token should contain X-Amz-Signature parameter"
            );
        }

        // Stop the refresh task
    }

    #[tokio::test]
    #[serial]
    async fn test_get_signing_identity_honors_aws_endpoint_url_sts() {
        initialize_test_environment();
        setup_test_credentials();

        let cluster_name = "test-cluster".to_string();
        let username = "test-user".to_string();
        let region = "us-gov-west-1".to_string();

        // A populated AWS_ENDPOINT_URL_STS override must not break credential
        // acquisition when static credentials are available.
        unsafe {
            env::set_var(
                "AWS_ENDPOINT_URL_STS",
                "https://sts.us-gov-west-1.amazonaws.com",
            );
        }

        let with_override = IAMTokenManager::new(
            cluster_name.clone(),
            username.clone(),
            region.clone(),
            ServiceType::ElastiCache,
            None,
            None, // credentials_provider
        )
        .await;
        assert!(
            with_override.is_ok(),
            "IAMTokenManager creation should succeed when AWS_ENDPOINT_URL_STS is set: {:?}",
            with_override.err(),
        );
        let token = with_override.unwrap().get_token().await;
        assert!(
            token.starts_with(&format!("{}/", cluster_name)),
            "token should be generated with override set"
        );

        // Empty and whitespace-only values are treated as unset.
        for blank in ["", "   \t  "] {
            unsafe {
                env::set_var("AWS_ENDPOINT_URL_STS", blank);
            }
            let result = IAMTokenManager::new(
                cluster_name.clone(),
                username.clone(),
                region.clone(),
                ServiceType::ElastiCache,
                None,
                None, // credentials_provider
            )
            .await;
            assert!(
                result.is_ok(),
                "IAMTokenManager creation should succeed when AWS_ENDPOINT_URL_STS is {:?}: {:?}",
                blank,
                result.err(),
            );
        }

        // Non-https overrides are rejected to prevent leaking credentials.
        unsafe {
            env::set_var("AWS_ENDPOINT_URL_STS", "http://sts.example.com");
        }
        let with_http = IAMTokenManager::new(
            cluster_name.clone(),
            username.clone(),
            region.clone(),
            ServiceType::ElastiCache,
            None,
            None, // credentials_provider
        )
        .await;
        assert!(
            matches!(
                with_http,
                Err(GlideIAMError::CredentialsError(ref msg)) if msg.contains("https")
            ),
            "IAMTokenManager creation should fail with CredentialsError mentioning https when AWS_ENDPOINT_URL_STS uses http://, got: {:?}",
            with_http.err(),
        );

        unsafe {
            env::remove_var("AWS_ENDPOINT_URL_STS");
        }
    }

    /// Test that a custom credentials callback is used when provided.
    ///
    /// The callback returns hard-coded mock credentials.  No real AWS account
    /// is needed – the SigV4 signing step accepts any non-empty key material.
    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_with_custom_callback() {
        initialize_test_environment();

        let callback: CredentialsProvider = Arc::new(|| {
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                Some("test_session_token".to_string()),
                None, // no expiry
            ))
        });

        let result = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(callback),
        )
        .await;

        assert!(
            result.is_ok(),
            "IAMTokenManager creation with custom callback should succeed: {:?}",
            result.err()
        );

        let manager = result.unwrap();
        let token = manager.get_token().await;
        assert!(
            !token.is_empty(),
            "Token generated via callback should not be empty"
        );
        assert!(
            token.starts_with("test-cluster/"),
            "Token should start with cluster name, got: {token}"
        );
        assert!(
            token.contains("Action=connect"),
            "Token should contain Action=connect"
        );
        assert!(
            token.contains("X-Amz-Signature="),
            "Token should contain X-Amz-Signature"
        );
    }

    /// Test that an error returned by the custom callback propagates correctly.
    ///
    /// The callback always returns a `CredentialsError`; we verify that
    /// `IAMTokenManager::new` surfaces that error rather than silently swallowing it.
    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_callback_error_propagates() {
        initialize_test_environment();

        let callback: CredentialsProvider = Arc::new(|| {
            Err(GlideIAMError::CredentialsError(
                "injected credential failure".to_string(),
            ))
        });

        let result = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(callback),
        )
        .await;

        assert!(
            result.is_err(),
            "IAMTokenManager creation should fail when callback returns an error"
        );

        match result.unwrap_err() {
            GlideIAMError::CredentialsError(msg) => {
                assert!(
                    msg.contains("injected credential failure"),
                    "Error message should propagate the callback's message, got: {msg}"
                );
            }
            other => panic!("Expected CredentialsError, got: {other:?}"),
        }
    }

    /// Verify that the default credential-chain path (no callback) still works.
    ///
    /// This is a regression guard: the existing test
    /// `test_iam_token_manager_new_creates_initial_token` already covers this,
    /// but we add an explicit assertion here to document the expectation.
    #[tokio::test]
    #[serial]
    async fn test_iam_token_manager_default_path_when_no_callback() {
        initialize_test_environment();
        // Set standard env-var credentials so the default chain resolves.
        setup_test_credentials();

        let result = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            None, // <-- no callback: default AWS credential chain
        )
        .await;

        assert!(
            result.is_ok(),
            "Default credential chain path should succeed when env-var creds are set: {:?}",
            result.err()
        );
        let token = result.unwrap().get_token().await;
        assert!(
            !token.is_empty(),
            "Token from default chain should not be empty"
        );
        assert!(
            token.starts_with("test-cluster/"),
            "Token should start with cluster name"
        );
    }

    /// Test that the custom callback is invoked again after `refresh_token()`.
    ///
    /// Uses an `AtomicUsize` counter shared between the callback closure and
    /// the test body.  After the initial token is generated (counter ≥ 1) we
    /// call `refresh_token()` and assert the counter increases.
    #[tokio::test]
    #[serial]
    async fn test_custom_callback_invoked_on_manual_refresh() {
        initialize_test_environment();

        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let callback: CredentialsProvider = Arc::new(move || {
            call_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                Some("test_session_token".to_string()),
                None,
            ))
        });

        let manager = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(callback),
        )
        .await
        .expect("IAMTokenManager creation should succeed");

        let after_new = call_count.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after_new >= 1, "Callback should be invoked during new()");

        manager.refresh_token().await.unwrap();

        let after_refresh = call_count.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            after_refresh > after_new,
            "Callback should be invoked again after refresh_token() (before={after_new}, after={after_refresh})"
        );
    }

    /// Test that the custom callback is invoked by the background refresh task.
    ///
    /// Starts the background refresh task with a 1-second interval, waits up to
    /// 5 seconds for a second invocation, then shuts down.
    #[tokio::test]
    #[serial]
    async fn test_custom_callback_invoked_on_scheduled_refresh() {
        initialize_test_environment();

        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let callback: CredentialsProvider = Arc::new(move || {
            call_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                Some("test_session_token".to_string()),
                None,
            ))
        });

        let mut manager = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            Some(1), // 1-second refresh interval
            Some(callback),
        )
        .await
        .expect("IAMTokenManager creation should succeed");

        let after_new = call_count.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after_new >= 1, "Callback should be invoked during new()");

        manager.start_refresh_task();

        // Poll for up to 5 seconds for the background task to invoke the callback.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let current = call_count.load(std::sync::atomic::Ordering::SeqCst);
            if current > after_new {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "Background refresh task did not invoke the callback within 5 seconds \
                     (after_new={after_new}, current={current})"
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Stop the background task to prevent it from racing with subsequent
        // serial tests that mutate environment variables via env::set_var.
        manager.stop_refresh_task().await;
    }

    #[tokio::test]
    async fn manual_refresh_returns_provider_failure_without_mutating_cache() {
        let fail = Arc::new(AtomicBool::new(false));
        let fail_provider = Arc::clone(&fail);
        let provider: CredentialsProvider = Arc::new(move || {
            if fail_provider.load(Ordering::Acquire) {
                return Err(GlideIAMError::CredentialsError(
                    "manual refresh provider failure".to_string(),
                ));
            }
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                Some("test_session_token".to_string()),
                None,
            ))
        });
        let manager = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(provider),
        )
        .await
        .expect("initial credentials should create the manager");
        let cached_token = manager.get_token().await;
        let generation = manager.token_generation();
        manager.clear_token_changed();

        fail.store(true, Ordering::Release);
        let error = manager
            .refresh_token()
            .await
            .expect_err("manual refresh must surface a provider failure");

        assert!(
            error
                .to_string()
                .contains("manual refresh provider failure")
        );
        assert_eq!(manager.get_token().await, cached_token);
        assert_eq!(manager.token_generation(), generation);
        assert!(!manager.token_changed());
    }

    #[tokio::test]
    async fn automatic_refresh_failure_retains_cached_token() {
        let fail = Arc::new(AtomicBool::new(false));
        let fail_provider = Arc::clone(&fail);
        let provider: CredentialsProvider = Arc::new(move || {
            if fail_provider.load(Ordering::Acquire) {
                return Err(GlideIAMError::CredentialsError(
                    "automatic refresh provider failure".to_string(),
                ));
            }
            Ok((
                "test_access_key".to_string(),
                "test_secret_key".to_string(),
                None,
                None,
            ))
        });
        let manager = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(provider),
        )
        .await
        .expect("initial credentials should create the manager");
        let cached_token = manager.get_token().await;
        let generation = manager.token_generation();
        manager.clear_token_changed();

        fail.store(true, Ordering::Release);
        IAMTokenManager::handle_token_refresh(
            &manager.iam_token_state,
            &manager.cached_token,
            &manager.token_created_at,
            &manager.token_changed,
            &manager.token_generation,
        )
        .await;

        assert_eq!(manager.get_token().await, cached_token);
        assert_eq!(manager.token_generation(), generation);
        assert!(!manager.token_changed());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_token_refresh_does_not_call_a_hung_provider_again() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let counter = calls.clone();
        let provider: CredentialsProvider = Arc::new(move || {
            // The first call creates the manager, every later one hangs.
            if counter.fetch_add(1, Ordering::SeqCst) > 0 {
                let _ = released.lock().unwrap().recv();
            }
            Ok(("key".to_string(), "secret".to_string(), None, None))
        });
        let manager = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(provider),
        )
        .await
        .unwrap();
        // Each refresh gives up on the hung call, as one does after its timeout.
        for _ in 0..3 {
            let _ = tokio::time::timeout(Duration::from_millis(50), manager.refresh_token()).await;
        }
        let calls_made = calls.load(Ordering::SeqCst);
        drop(release);
        assert_eq!(calls_made, 2, "a refresh called the hung provider again");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_hung_providers_hold_a_bounded_number_of_threads() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Every provider call blocks until the test opens the gate.
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        // Each creation gives up on its hung call, as client creation does after
        // its timeout, and a new manager never reuses an old manager's call.
        let creations = (0..MAX_RUNNING_PROVIDER_CALLS + 4).map(|_| {
            let (counter, gate) = (calls.clone(), gate.clone());
            let provider: CredentialsProvider = Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let (open, opened) = &*gate;
                let _open = opened.wait_while(open.lock().unwrap(), |open| !*open);
                Ok(("key".to_string(), "secret".to_string(), None, None))
            });
            let creation = IAMTokenManager::new(
                "test-cluster".to_string(),
                "test-user".to_string(),
                "us-east-1".to_string(),
                ServiceType::ElastiCache,
                None,
                Some(provider),
            );
            tokio::time::timeout(Duration::from_millis(200), creation)
        });
        futures::future::join_all(creations).await;
        let calls_made = calls.load(Ordering::SeqCst);
        // With every slot held, a new caller is told why it got none.
        let healthy: CredentialsProvider =
            Arc::new(|| Ok(("key".to_string(), "secret".to_string(), None, None)));
        let full = ProviderCall::default()
            .run(&healthy, Duration::from_millis(100), Shared)
            .await;
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert!(
            calls_made <= MAX_RUNNING_PROVIDER_CALLS,
            "{calls_made} provider calls are blocked"
        );
        assert!(
            full.as_ref()
                .is_err_and(|e| e.to_string().contains("provider slots")),
            "{full:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_a_call_behind_a_hung_provider_call_fails_at_once() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let provider: CredentialsProvider = Arc::new(move || {
            let _ = released.lock().unwrap().recv();
            Ok(("key".to_string(), "secret".to_string(), None, None))
        });
        let call = ProviderCall::default();
        let timeout = Duration::from_millis(200);
        assert!(call.run(&provider, timeout, Shared).await.is_err());
        let started = std::time::Instant::now();
        let error = call.run(&provider, timeout, Shared).await.unwrap_err();
        let waited = started.elapsed();
        drop(release);
        assert!(waited < Duration::from_millis(100), "waited {waited:?}");
        assert!(error.to_string().contains("still running"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_a_provider_call_that_panicked_while_nobody_waited_is_cleared() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let first_call = std::sync::atomic::AtomicBool::new(true);
        let provider: CredentialsProvider = Arc::new(move || {
            // Only the first call panics, after the test releases it.
            if first_call.swap(false, Ordering::SeqCst) {
                let _ = released.lock().unwrap().recv();
                panic!("provider bug");
            }
            Ok(("key".to_string(), "secret".to_string(), None, None))
        });
        let call = ProviderCall::default();
        let timeout = Duration::from_millis(100);
        assert!(call.run(&provider, timeout, Shared).await.is_err());
        drop(release);
        wait_until_finished(&call).await;
        let error = call.run(&provider, timeout, Shared).await.unwrap_err();
        assert!(error.to_string().contains("panicked"), "{error}");
        // The next caller starts a new call instead of polling the finished one.
        call.run(&provider, timeout, Shared).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_a_caller_queued_behind_a_provider_call_gets_its_result() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let counter = calls.clone();
        let provider: CredentialsProvider = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = released.lock().unwrap().recv();
            Ok(("key".to_string(), "secret".to_string(), None, None))
        });
        let call = ProviderCall::default();
        let timeout = Duration::from_secs(5);
        let first = call.run(&provider, timeout, Shared);
        let queued = call.run(&provider, timeout, Shared);
        tokio::pin!(first, queued);
        // One poll each starts the call and queues the second caller behind it.
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut queued).is_pending());
        drop(release);
        let (first, queued) = tokio::join!(first, queued);
        first.unwrap();
        queued.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the queued caller called the provider again"
        );
    }

    /// An explicit refresh signs with credentials from a provider call made after it
    /// arrived, whether the earlier call's first caller still waits, gave up while
    /// the call runs, or gave up and left its result.
    #[rstest::rstest]
    #[case::first_caller_waits(true, false)]
    #[case::call_still_running(false, false)]
    #[case::call_finished(false, true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_an_explicit_refresh_does_not_use_an_earlier_provider_call(
        #[case] first_caller_waits: bool,
        #[case] call_finishes_first: bool,
    ) {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let provider: CredentialsProvider = Arc::new(move || {
            // Each call returns a new key, as after a rotation. The call after the
            // manager's creation waits for the test.
            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 2 {
                let _ = released.lock().unwrap().recv();
            }
            Ok((format!("key{call}"), "secret".to_string(), None, None))
        });
        let manager = IAMTokenManager::new(
            "test-cluster".to_string(),
            "test-user".to_string(),
            "us-east-1".to_string(),
            ServiceType::ElastiCache,
            None,
            Some(provider),
        )
        .await
        .unwrap();
        let state = &manager.iam_token_state;
        let mut first = Box::pin(IAMTokenManager::generate_token_with_backoff(state, Shared));
        let mut explicit = Box::pin(manager.refresh_token());
        assert!(futures::poll!(&mut first).is_pending());
        if first_caller_waits {
            // The explicit refresh queues behind the first caller.
            assert!(futures::poll!(&mut explicit).is_pending());
            drop(release);
            first.await.unwrap();
        } else {
            drop(first);
            if call_finishes_first {
                drop(release);
                wait_until_finished(&state.provider_call).await;
            } else {
                // The explicit refresh waits on the running call.
                assert!(futures::poll!(&mut explicit).is_pending());
                drop(release);
            }
        }
        explicit.await.unwrap();
        let token = manager.get_token().await;
        assert!(token.contains("Credential=key3"), "{token}");
    }

    /// A result that finished while nobody waited is reused only while it is
    /// younger than the caller's timeout and its credentials have not expired.
    #[rstest::rstest]
    #[case::young(false, Duration::ZERO, Duration::from_secs(10), 1)]
    #[case::old(false, Duration::from_millis(200), Duration::from_millis(100), 2)]
    #[case::expired(true, Duration::ZERO, Duration::from_secs(10), 2)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_a_provider_result_nobody_waited_for_expires(
        #[case] credentials_expire: bool,
        #[case] age: Duration,
        #[case] timeout: Duration,
        #[case] calls_made: usize,
    ) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let counter = calls.clone();
        let provider: CredentialsProvider = Arc::new(move || {
            // Only the first call waits for the test, and its credentials can expire as it returns.
            let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
            if first {
                let _ = released.lock().unwrap().recv();
            }
            let expires_at = (first && credentials_expire).then(SystemTime::now);
            Ok(("key".to_string(), "secret".to_string(), None, expires_at))
        });
        let call = ProviderCall::default();
        let gave_up = call
            .run(&provider, Duration::from_millis(100), Shared)
            .await;
        assert!(gave_up.is_err());
        drop(release);
        wait_until_finished(&call).await;
        tokio::time::sleep(age).await;
        call.run(&provider, timeout, Shared).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), calls_made);
    }

    /// Polls until the call kept in the slot has finished.
    async fn wait_until_finished(call: &ProviderCall) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !call
            .0
            .lock()
            .await
            .running
            .as_ref()
            .unwrap()
            .call
            .is_finished()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the call never finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
